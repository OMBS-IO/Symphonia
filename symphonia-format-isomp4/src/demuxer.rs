// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::well_known::CODEC_ID_AAC;
use symphonia_core::support_format;

use symphonia_core::errors::{
    Error, Result, SeekErrorKind, decode_error, seek_error, unsupported_error,
};
use symphonia_core::formats::prelude::*;
use symphonia_core::formats::probe::{ProbeFormatData, ProbeableFormat, Score, Scoreable};
use symphonia_core::formats::well_known::FORMAT_ID_ISOMP4;
use symphonia_core::io::*;
use symphonia_core::meta::{Metadata, MetadataLog, RawValue};
use symphonia_core::units::Time;

use std::collections::HashMap;
use std::io::{Seek, SeekFrom};
use std::num::NonZero;
use std::sync::Arc;

use crate::atoms::elst::ElstEntry;
use crate::atoms::stts::SampleDurationEntry;
use crate::atoms::{AtomError, AtomIterator, AtomType, ReadAtom};
use crate::atoms::{FtypAtom, MetaAtom, MoofAtom, MoovAtom, SidxAtom, TrakAtom};
use crate::stream::*;

use log::{debug, info, trace, warn};

const ISOMP4_FORMAT_INFO: FormatInfo = FormatInfo {
    format: FORMAT_ID_ISOMP4,
    short_name: "isomp4",
    long_name: "ISO Base Media File Format",
};

pub struct TrackState {
    /// The track number.
    track_num: usize,
    /// The track ID.
    track_id: u32,
    /// The current segment.
    cur_seg: usize,
    /// The current sample index relative to the track.
    next_sample: u32,
    /// The current sample byte position relative to the start of the track.
    next_sample_pos: u64,
    /// The part of the track that is presented, if that isn't all of it.
    edit: Option<Edit>,
}

/// What remains of an AAC track without the encoder's delay and padding. In the track's timebase,
/// which is the sample rate.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct Edit {
    start: u64,
    end: u64,
}

/// How many frames the decoder makes of each packet, also of a last one that says less.
const AAC_FRAMES: u32 = 1024;

impl Edit {
    /// What to cut off of `trak`. `None`, and nothing is, if it isn't plain AAC, or if anything
    /// about it is unusual.
    fn of(trak: &TrakAtom, moov: &MoovAtom, track: &Track) -> Option<Self> {
        let Some(CodecParameters::Audio(audio)) = &track.codec_params
        else {
            return None;
        };
        let rate = trak.mdia.mdhd.timescale;
        if audio.codec != CODEC_ID_AAC
            || audio.sample_rate != Some(rate.get())
            || moov.is_fragmented()
        {
            return None;
        }

        let stts = &trak.mdia.minf.stbl.stts;
        // With HE-AAC a packet can count for twice as many frames as the decoder makes of it.
        let (last, others) = stts.entries.split_last()?;
        let is_whole = |entry: &SampleDurationEntry| entry.sample_delta == AAC_FRAMES;
        let is_short = last.sample_count == 1 && last.sample_delta < AAC_FRAMES;
        if !others.iter().all(is_whole) || !(is_whole(last) || is_short) {
            return None;
        }

        let elst = trak.edts.as_ref().and_then(|edts| edts.elst.as_ref());
        let entries = elst.map_or(&[][..], |elst| &elst.entries);
        Self::find(rate, stts.total_duration, moov.mvhd.timescale, entries, itunes_gapless(moov))
    }

    /// From the edit list, or from iTunes' own tag `itunes`, if that list says nothing or less
    /// exactly the same. `total` is the length with everything, at `rate`; a duration in the edit
    /// list is in the timescale of the movie, and often rounded to 1 ms.
    fn find(
        rate: NonZero<u32>,
        total: u64,
        movie: NonZero<u32>,
        entries: &[ElstEntry],
        itunes: Option<&str>,
    ) -> Option<Self> {
        let itunes = itunes.and_then(|tag| Self::of_itunes(tag, total));
        let listed = match entries {
            [] => Self { start: 0, end: total },
            [entry] if entry.media_rate_int == 1 && entry.media_rate_frac == 0 => {
                let in_track = |ticks: u64| {
                    let ticks = u128::from(ticks) * u128::from(rate.get());
                    u64::try_from(ticks.div_ceil(u128::from(movie.get()))).ok()
                };
                let start = u64::try_from(entry.media_time).ok()?;
                let end = start.checked_add(in_track(entry.segment_duration)?)?;
                let tick = in_track(1)?;
                if let Some(itunes) = itunes {
                    if itunes.start == start && itunes.end.abs_diff(end) <= tick {
                        return itunes.is_gap(rate, total).then_some(itunes);
                    }
                }
                let is_all = entry.segment_duration == 0 || end.saturating_add(tick) >= total;
                Self { start, end: if is_all { total } else { end } }
            }
            _ => return None,
        };
        let edit = match itunes {
            Some(itunes) if listed == (Self { start: 0, end: total }) => itunes,
            _ => listed,
        };
        edit.is_gap(rate, total).then_some(edit)
    }

    /// Whether it cuts off what an encoder adds, and not a part of the music.
    fn is_gap(&self, rate: NonZero<u32>, total: u64) -> bool {
        let most = u64::from(rate.get());
        self.start < self.end
            && self.end <= total
            && (self.start > 0 || self.end < total)
            && self.start <= most
            && total - self.end <= most
    }

    /// From an `iTunSMPB` tag: hexadecimal numbers, of which the first says nothing, then the
    /// delay, the padding, and the length. If they don't add up to the track, it is a tag from
    /// another file.
    fn of_itunes(tag: &str, total: u64) -> Option<Self> {
        let mut numbers = tag.split_whitespace().map(|n| u64::from_str_radix(n, 16).ok());
        let _ = numbers.next()?;
        let (delay, padding, frames) = (numbers.next()??, numbers.next()??, numbers.next()??);
        let end = delay.checked_add(frames)?;
        let fits = end.checked_add(padding)?.abs_diff(total) <= u64::from(AAC_FRAMES);
        (fits && frames > 0).then_some(Self { start: delay, end: end.min(total) })
    }

    /// The timestamp, duration, and the trims of the packet at `ts`.
    fn apply(&self, ts: u64, dur: u32) -> Option<(Timestamp, u64, u64, u64)> {
        let block = u64::from(dur.max(AAC_FRAMES));
        let trim_start = self.start.saturating_sub(ts).min(block);
        let trim_end = (ts + block).saturating_sub(self.end).min(block - trim_start);
        let pts = i64::try_from(ts).ok()?.checked_sub(i64::try_from(self.start).ok()?)?;
        Some((Timestamp::from(pts), block - trim_start - trim_end, trim_start, trim_end))
    }
}

/// The text of the `iTunSMPB` tag.
fn itunes_gapless(moov: &MoovAtom) -> Option<&str> {
    let metadata = moov.udta.as_ref()?.meta.as_ref()?.metadata.as_ref()?;
    let tag = metadata.media.tags.iter().find(|tag| tag.raw.key.ends_with(":iTunSMPB"))?;
    match &tag.raw.value {
        RawValue::String(value) => Some(value),
        _ => None,
    }
}

impl TrackState {
    pub fn make(
        track_num: usize,
        trak: &TrakAtom,
        moov: &MoovAtom,
        timespan: &TimeSpan,
    ) -> (Self, Track) {
        let mut track = Track::new(trak.tkhd.id);

        // Create the codec parameters using the sample description atom.
        if let Some(codec_params) = trak.mdia.minf.stbl.stsd.make_codec_params() {
            track.with_codec_params(codec_params);
        }

        // Populate timing information.
        track
            .with_time_base(TimeBase::from_recip(timespan.timescale))
            .with_duration(timespan.duration);

        // If the track is an audio track, and the timescale is equal to the sample rate, then the
        // number of frames is equal to the duration. This is the case for almost all audio tracks.
        // If not, there is no generic, low overhead, & precise way to determine the number of
        // frames.
        if let Some(CodecParameters::Audio(audio)) = &track.codec_params {
            if let Some(sample_rate) = audio.sample_rate {
                if sample_rate == timespan.timescale.get() {
                    track.with_num_frames(timespan.duration.get());
                }
            }
        }

        let edit = Edit::of(trak, moov, &track);
        if let Some(edit) = &edit {
            let frames = edit.end - edit.start;
            track.with_duration(Duration::from(frames)).with_num_frames(frames);
        }

        let state = Self {
            track_num,
            track_id: trak.tkhd.id,
            cur_seg: 0,
            next_sample: 0,
            next_sample_pos: 0,
            edit,
        };

        (state, track)
    }
}

/// Information regarding the next sample.
#[derive(Debug)]
struct NextSampleInfo {
    /// The track number of the next sample.
    track_num: usize,
    /// The track id.
    track_id: u32,
    /// The timestamp of the next sample.
    ts: Timestamp,
    /// The timestamp expressed in seconds.
    time: Time,
    /// The duration of the next sample.
    dur: Duration,
    /// What is to be cut off at its start and end.
    trim: (Duration, Duration),
    /// The segment containing the next sample.
    seg_idx: usize,
}

/// Information regarding a sample.
#[derive(Debug)]
struct SampleDataInfo {
    /// The position of the sample in the track.
    pos: u64,
    /// The length of the sample.
    len: u32,
}

/// A representation of time, defining a duration relative to a specific frequency
#[derive(Debug)]
pub struct TimeSpan {
    pub timescale: NonZero<u32>,
    pub duration: Duration,
}

impl Default for TimeSpan {
    fn default() -> Self {
        Self { timescale: NonZero::new(1).unwrap(), duration: Duration::ZERO }
    }
}

impl TimeSpan {
    pub fn new(timescale: NonZero<u32>, duration: Duration) -> Self {
        TimeSpan { timescale, duration }
    }
}

/// ISO Base Media File Format (MP4, M4A, MOV, etc.) demultiplexer.
///
/// `IsoMp4Reader` implements a demuxer for the ISO Base Media File Format.
pub struct IsoMp4Reader<'s> {
    iter: AtomIterator<MediaSourceStream<'s>>,
    media_info: MediaInfo,
    tracks: Vec<Track>,
    metadata: MetadataLog,
    /// Segments of the movie. Sorted in ascending order by sequence number.
    segs: Vec<Box<dyn StreamSegment>>,
    /// State tracker for each track.
    track_states: Vec<TrackState>,
    /// Optional, movie extends atom used for fragmented streams.
    moov: Arc<MoovAtom>,
}

impl<'s> IsoMp4Reader<'s> {
    pub fn try_new(mut mss: MediaSourceStream<'s>, opts: FormatOptions) -> Result<Self> {
        // To get to beginning of the atom.
        mss.seek_buffered_rel(-4);

        let is_seekable = mss.is_seekable();

        let mut ftyp = None;
        let mut moov = None;

        // Get the total length of the stream, if possible.
        let total_len = if is_seekable {
            let pos = mss.pos();
            let len = mss.seek(SeekFrom::End(0))?;
            mss.seek(SeekFrom::Start(pos))?;
            info!("stream is seekable with len={len} bytes.");
            Some(len)
        }
        else {
            None
        };

        let mut metadata = opts.external_data.metadata.unwrap_or_default();

        // Parse all atoms if the stream is seekable, otherwise parse all atoms up-to the mdat atom.
        let mut it = AtomIterator::new(mss, total_len);
        // Maps each track id to its cumulative duration (TimeSpan) as parsed from the segment
        // index.
        let mut sidx_timespans: HashMap<u32, TimeSpan> = HashMap::new();

        while let Some(header) = it.next_header()? {
            // Top-level atoms.
            match header.atom_type() {
                AtomType::FileType => {
                    ftyp = Some(it.read_atom::<FtypAtom>()?);
                }
                AtomType::Movie => {
                    moov = Some(it.read_atom::<MoovAtom>()?);
                }
                AtomType::SegmentIndex => {
                    let sidx = it.read_atom::<SidxAtom>()?;

                    // Calculate the total duration, per track, from the segment index atoms.
                    let sidx_timespan = sidx_timespans
                        .entry(sidx.reference_id)
                        .or_insert(TimeSpan::new(sidx.timescale, Duration::ZERO));

                    if sidx_timespan.timescale != sidx.timescale {
                        return unsupported_error(
                            "isomp4: different sidx timescale for the same track",
                        );
                    }

                    // Don't overflow.
                    // TODO: Duration should maybe be None since SIDX is non-authoritative.
                    sidx_timespan.duration = sidx_timespan
                        .duration
                        .checked_add(Duration::new(sidx.total_duration))
                        .ok_or(Error::DecodeError("isomp4: sidx total duration overflow"))?
                }
                AtomType::MediaData | AtomType::MovieFragment => {
                    // The mdat atom contains the codec bitstream data. For fragmented streams, a
                    // moof + mdat pair is required. If the ftyp and moov atoms have been read, then
                    // the top-level atom scan can exit here and begin playback immediately as an
                    // optimization. If not, then the scan must continue.
                    //
                    // The scan must also exit if the source is unseekable because in that case
                    // the format reader cannot skip past these atoms without dropping packets.
                    let is_playable = moov.is_some() && ftyp.is_some();

                    if is_playable || !is_seekable {
                        if !is_playable {
                            warn!("mp4 is not streamable.");
                        }
                        break;
                    }
                }
                AtomType::Meta => {
                    // Read the metadata atom and append it to the log.
                    let mut meta = it.read_atom::<MetaAtom>()?;

                    if let Some(rev) = meta.take_metadata() {
                        metadata.push(rev);
                    }
                }
                AtomType::Free => (),
                AtomType::Skip => (),
                _ => {
                    info!("skipping top-level atom: {:?}.", header.atom_type());
                }
            }
        }

        if ftyp.is_none() {
            return unsupported_error("isomp4: missing ftyp atom");
        }

        if moov.is_none() {
            return unsupported_error("isomp4: missing moov atom");
        }

        // If the top-level atom scan iterated across the entire source (e.g., if moov was the last
        // atom), then the iterator must return to the first moof or mdat atom. This is only
        // possible if the source is seekable. If it's not, then the media will be effectively
        // unplayable.
        if is_seekable && it.pending().is_none() {
            let mut mss = it.into_inner();
            mss.seek(SeekFrom::Start(0))?;

            it = AtomIterator::new(mss, total_len);

            while let Some(header) = it.next_header()? {
                if let AtomType::MovieFragment | AtomType::MediaData = header.atom_type() {
                    break;
                }
            }
        }

        // Fragments (moof + mdat pairs) are streamed. So if the pending atom is a moof, seek the
        // iterator to the start of the moof atom.
        if let Some(atom) = it.pending() {
            if atom.atom_type() == AtomType::MovieFragment {
                it.seek_atom_start()?;
            }
        }

        let mut moov = moov.unwrap();

        if moov.is_fragmented() {
            if !sidx_timespans.is_empty() {
                info!("stream is segmented with a segment index.");
            }
            else {
                info!("stream is segmented without a segment index.");
            }
        }

        // Create a track and track state for each Track (trak) atom.
        let mut tracks = Vec::with_capacity(moov.traks.len());
        let mut track_states = Vec::with_capacity(moov.traks.len());

        for (t, trak) in moov.traks.iter().enumerate() {
            // Determine the timespan of the track.
            let timespan = if moov.is_fragmented() {
                // If fragmented, prefer the duration from the sidx, if it is provided. Otherwise,
                // fallback to the mdhd.
                sidx_timespans
                    .get(&trak.tkhd.id)
                    .map(|sidx_tspan| TimeSpan::new(sidx_tspan.timescale, sidx_tspan.duration))
                    .unwrap_or_else(|| {
                        TimeSpan::new(trak.mdia.mdhd.timescale, trak.mdia.mdhd.duration.into())
                    })
            }
            else {
                // If non-fragmented, use the total duration (media timescale) from the track's
                // stts atom. Since edits are not currently supported, this is the duration of all
                // samples that will be yielded.
                //
                // TODO: Support edits. Once supported, prefer the tkhd duration.
                let duration = Duration::from(trak.mdia.minf.stbl.stts.total_duration);

                TimeSpan::new(trak.mdia.mdhd.timescale, duration)
            };

            let (track_state, track) = TrackState::make(t, trak, &moov, &timespan);

            tracks.push(track);
            track_states.push(track_state);
        }

        if let Some(rev) = moov.take_metadata() {
            metadata.push(rev);
        }

        // The number of tracks specified in the moov atom must match the number in the mvex atom.
        if let Some(mvex) = &moov.mvex {
            if mvex.trexs.len() != moov.traks.len() {
                return decode_error("isomp4: mvex and moov track number mismatch");
            }
        }

        // The moov atom will be shared among all segments and the demuxer using an Arc.
        let moov = Arc::new(moov);

        let segs: Vec<Box<dyn StreamSegment>> = vec![Box::new(MoovSegment::new(moov.clone()))];

        // Populate media information.
        let mut media_info = MediaInfo::new();
        media_info.with_time_base(TimeBase::from_recip(moov.mvhd.timescale));
        media_info.with_duration(Duration::new(moov.mvhd.duration));

        Ok(IsoMp4Reader { iter: it, media_info, tracks, metadata, track_states, segs, moov })
    }

    /// Idempotently gets information regarding the next sample of the media stream. This function
    /// selects the next sample with the lowest timestamp of all tracks.
    fn next_sample_info(&self) -> Result<Option<NextSampleInfo>> {
        let mut earliest = None;

        // TODO: Consider returning samples based on lowest byte position in the track instead of
        // timestamp. This may be important if video tracks are ever decoded (i.e., DTS vs. PTS).

        for (state, track) in self.track_states.iter().zip(&self.tracks) {
            // Get the timebase of the track used to calculate the presentation time.
            let tb = track.time_base.unwrap();

            // Get the next timestamp for the next sample of the current track. The next sample may
            // be in a future segment.
            for (seg_idx_delta, seg) in self.segs[state.cur_seg..].iter().enumerate() {
                // Try to get the timestamp for the next sample of the track from the segment.
                if let Some(timing) = seg.sample_timing(state.track_num, state.next_sample)? {
                    // Calculate the presentation time using the timestamp.
                    let edited = match &state.edit {
                        Some(edit) => edit.apply(timing.ts, timing.dur),
                        None => {
                            timing.ts.try_into().ok().map(|ts| (ts, u64::from(timing.dur), 0, 0))
                        }
                    };
                    let Some((ts, dur, trim_start, trim_end)) = edited
                    else {
                        return Ok(None);
                    };

                    let Some(sample_time) = tb.calc_time(ts)
                    else {
                        return Ok(None);
                    };

                    // Compare the presentation time of the sample from this track to other tracks,
                    // and select the track with the earliest presentation time.
                    match earliest {
                        Some(NextSampleInfo { time, .. }) if time <= sample_time => {
                            // Earliest is less than or equal to the track's next sample
                            // presentation time. No need to update earliest.
                        }
                        _ => {
                            // Earliest was either None, or greater than the track's next sample
                            // presentation time. Update earliest.
                            earliest = Some(NextSampleInfo {
                                track_num: state.track_num,
                                track_id: state.track_id,
                                ts,
                                time: sample_time,
                                dur: Duration::from(dur),
                                trim: (Duration::from(trim_start), Duration::from(trim_end)),
                                seg_idx: seg_idx_delta + state.cur_seg,
                            });
                        }
                    }

                    // Either the next sample of the track had the earliest presentation time seen
                    // thus far, or it was greater than those from other tracks, but there is no
                    // reason to check samples in future segments.
                    break;
                }
            }
        }

        Ok(earliest)
    }

    fn consume_next_sample(&mut self, info: &NextSampleInfo) -> Result<Option<SampleDataInfo>> {
        // Get the track state.
        let track = &mut self.track_states[info.track_num];

        // Get the segment associated with the sample.
        let seg = &self.segs[info.seg_idx];

        // Get the sample data descriptor.
        let sample_data_desc = seg.sample_data(track.track_num, track.next_sample, false)?;

        // The sample base position in the sample data descriptor remains constant if the sample
        // followed immediately after the previous sample. In this case, the track state's
        // next_sample_pos is the position of the current sample. If the base position has jumped,
        // then the base position is the position of current the sample.
        let pos = if sample_data_desc.base_pos > track.next_sample_pos {
            sample_data_desc.base_pos
        }
        else {
            track.next_sample_pos
        };

        // Advance the track's current segment to the next sample's segment.
        track.cur_seg = info.seg_idx;

        // Advance the track's next sample number and position.
        track.next_sample += 1;
        track.next_sample_pos = pos + u64::from(sample_data_desc.size);

        Ok(Some(SampleDataInfo { pos, len: sample_data_desc.size }))
    }

    fn try_read_more_segments(&mut self) -> Result<bool> {
        // If all tracks ended in the last segment, then do not try to read anymore segments.
        //
        // Note, there will always be one segment because the moov atom was converted into a segment
        // when the reader was instantiated.
        if self.segs.last().unwrap().all_tracks_ended() {
            return Ok(false);
        }

        // Continue iterating over atoms until a segment (a moof + mdat atom pair) is found. All
        // other atoms will be ignored.
        loop {
            let header = match self.iter.next_header() {
                Ok(Some(header)) => header,
                Ok(None) => break,
                // If fragmented, an EOF is the only way to truly detect the end of stream.
                Err(AtomError::Other(Error::IoError(err)))
                    if self.moov.is_fragmented()
                        && err.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    break;
                }
                // Passthrough other errors.
                Err(err) => return Err(err.into()),
            };

            match header.atom_type() {
                AtomType::MediaData => {
                    return Ok(true);
                }
                AtomType::MovieFragment => {
                    let moof = self.iter.read_atom::<MoofAtom>()?;

                    // A moof segment can only be created if the media is fragmented.
                    if self.moov.is_fragmented() {
                        // Get the last segment.
                        let last_seg = self.segs.last().unwrap();

                        // Create a new segment for the moof atom.
                        let seg = MoofSegment::new(moof, self.moov.clone(), last_seg.as_ref());

                        // Segments should have a monotonic sequence number.
                        if seg.sequence_num() <= last_seg.sequence_num() {
                            warn!("moof fragment has a non-monotonic sequence number.");
                        }

                        // Push the segment.
                        self.segs.push(Box::new(seg));
                    }
                    else {
                        return decode_error("isomp4: moof atom present without mvex atom");
                    }
                }
                _ => {
                    trace!("skipping atom: {:?}.", header.atom_type());
                }
            }
        }

        // If no atoms were returned above, then the end-of-stream has been reached.
        Ok(false)
    }

    fn seek_track_by_time(&mut self, track_num: usize, time: Time) -> Result<SeekedTo> {
        // Convert time to timestamp for the track.
        if let Some(track) = self.tracks.get(track_num) {
            let tb = track.time_base.unwrap();
            let ts = tb.calc_timestamp(time).ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?;
            self.seek_track_by_ts(track_num, ts)
        }
        else {
            seek_error(SeekErrorKind::Unseekable)
        }
    }

    fn seek_track_by_ts(&mut self, track_num: usize, ts: Timestamp) -> Result<SeekedTo> {
        debug!("seeking track_num={track_num} to frame_ts={ts}");

        struct SeekLocation {
            seg_idx: usize,
            sample_num: u32,
        }

        // Can only seek to 0 or positive timestamps.
        if ts.is_negative() {
            return seek_error(SeekErrorKind::OutOfRange);
        }

        let mut seg_skip = 0;

        // The timestamp in the track, with the encoder's delay.
        let edit = self.track_states[track_num].edit;
        let start = edit.map_or(0, |edit| edit.start);
        let media_ts = (ts.get() as u64).saturating_add(start);

        let seek_loc = 'locate: loop {
            // Iterate over all segments and attempt to find the segment and sample number that
            // contains the desired timestamp. Skip segments already examined.
            for (seg_idx, seg) in self.segs.iter().enumerate().skip(seg_skip) {
                if let Some(sample_num) = seg.ts_sample(track_num, media_ts)? {
                    break 'locate SeekLocation { seg_idx, sample_num };
                }

                // Mark the segment as examined.
                seg_skip = seg_idx + 1;
            }

            // Otherwise, try to read more segments from the stream.
            if !self.try_read_more_segments()? {
                return seek_error(SeekErrorKind::OutOfRange);
            }
        };

        let seg = &self.segs[seek_loc.seg_idx];

        // The first packet after a reset fades in, so with a delay the one before is decoded, too.
        let mut seek_loc = seek_loc;
        if edit.is_some() && seg.track_sample_range(track_num).start < seek_loc.sample_num {
            seek_loc.sample_num -= 1;
        }

        // Get the sample timing.
        let timing = seg.sample_timing(track_num, seek_loc.sample_num)?.unwrap();

        // Try to convert the sample timing to a timestamp.
        let actual_ts = match edit {
            Some(edit) => edit.apply(timing.ts, timing.dur).map(|edited| edited.0),
            None => Timestamp::try_from(timing.ts).ok(),
        };
        let Some(actual_ts) = actual_ts
        else {
            return seek_error(SeekErrorKind::OutOfRange);
        };

        // Get the sample information.
        let data_desc = seg.sample_data(track_num, seek_loc.sample_num, true)?;

        // Update the track's next sample information to point to the seeked sample.
        let track = &mut self.track_states[track_num];

        track.cur_seg = seek_loc.seg_idx;
        track.next_sample = seek_loc.sample_num;
        track.next_sample_pos = data_desc.base_pos + data_desc.offset.unwrap();

        debug!(
            "seeked track_num={} (track_id={}) to packet_ts={} (delta={})",
            track_num,
            track.track_id,
            actual_ts,
            actual_ts.saturating_delta(ts),
        );

        Ok(SeekedTo { track_id: track.track_id, required_ts: ts, actual_ts })
    }
}

impl Scoreable for IsoMp4Reader<'_> {
    fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Supported(255))
    }
}

impl ProbeableFormat<'_> for IsoMp4Reader<'_> {
    fn try_probe_new(
        mss: MediaSourceStream<'_>,
        opts: FormatOptions,
    ) -> Result<Box<dyn FormatReader + '_>> {
        Ok(Box::new(IsoMp4Reader::try_new(mss, opts)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[support_format!(
            ISOMP4_FORMAT_INFO,
            &["mp4", "m4a", "m4p", "m4b", "m4r", "m4v", "mov"],
            &["video/mp4", "audio/m4a"],
            &[b"ftyp"] // Top-level atoms
        )]
    }
}

impl FormatReader for IsoMp4Reader<'_> {
    fn format_info(&self) -> &FormatInfo {
        &ISOMP4_FORMAT_INFO
    }

    fn media_info(&self) -> &MediaInfo {
        &self.media_info
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        // Get the index of the track with the next-nearest (minimum) timestamp.
        let next_sample_info = loop {
            // Using the current set of segments, try to get the next sample info.
            if let Some(info) = self.next_sample_info()? {
                break info;
            }
            else {
                // The inner reader of the atom iterator has been used/seeked around to read
                // packets, so resync the reader and iterator by seeking to the end of the current
                // pending atom. Under regular circumstances, no actual expensive seek operation is
                // performed since the reader should be at the end of the last iterated atom if we
                // are trying to read another.
                match self.iter.seek_atom_end() {
                    Ok(_) | Err(AtomError::NoPendingAtom) => (),
                    Err(_) => return decode_error("sync lost"),
                };

                // No more segments. If the stream is unseekable, it may be the case that there are
                // more segments coming. If the stream is seekable it might be fragmented and no
                // segments are found in the moov atom. Iterate atoms until a new segment is found
                // or the end-of-stream is reached
                if !self.try_read_more_segments()? {
                    return Ok(None);
                }
            }
        };

        // Get the position and length information of the next sample.
        let sample_info = self.consume_next_sample(&next_sample_info)?.unwrap();

        let data =
            self.iter.read_raw_boxed_slice_exact(sample_info.pos, sample_info.len as usize)?;

        let mut packet = Packet::new(
            next_sample_info.track_id,
            next_sample_info.ts,
            next_sample_info.dur,
            data,
        );
        (packet.trim_start, packet.trim_end) = next_sample_info.trim;

        Ok(Some(packet))
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.metadata.metadata()
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn seek(&mut self, _mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        if self.tracks.is_empty() {
            return seek_error(SeekErrorKind::Unseekable);
        }

        match to {
            SeekTo::Timestamp { ts, track_id } => {
                // The seek timestamp is in timebase units specific to the selected track. Get the
                // selected track and use the timebase to convert the timestamp into time units so
                // that the other tracks can be seeked.
                if let Some((track_num, track)) =
                    self.tracks.iter().enumerate().find(|(_, track)| track.id == track_id)
                {
                    // Convert to time units.
                    let time = track
                        .time_base
                        .unwrap()
                        .calc_time(ts)
                        .ok_or(Error::SeekError(SeekErrorKind::Unseekable))?;

                    // Seek all tracks excluding the primary track to the desired time.
                    for t in 0..self.track_states.len() {
                        if t != track_num {
                            self.seek_track_by_time(t, time)?;
                        }
                    }

                    // Seek the primary track and return the result.
                    self.seek_track_by_ts(track_num, ts)
                }
                else {
                    seek_error(SeekErrorKind::InvalidTrack)
                }
            }
            SeekTo::Time { time, track_id } => {
                // If provided, find the track number of the track with the desired track_id, or
                // default to the first track.
                let track_num = match track_id {
                    Some(id) => self
                        .tracks
                        .iter()
                        .position(|track| track.id == id)
                        .ok_or(Error::SeekError(SeekErrorKind::InvalidTrack))?,
                    None => 0,
                };

                // Seek all tracks excluding the selected track and discard the result.
                for t in 0..self.track_states.len() {
                    if t != track_num {
                        self.seek_track_by_time(t, time)?;
                    }
                }

                // Seek the primary track and return the result.
                self.seek_track_by_time(track_num, time)
            }
        }
    }

    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.iter.into_inner()
    }
}

impl ReadAtom for MediaSourceStream<'_> {}

impl From<AtomError> for Error {
    fn from(value: AtomError) -> Self {
        // Map all atom iteration errors to decode errors.
        let msg = match value {
            AtomError::InvalidAtomSize => "isomp4: invalid atom size",
            AtomError::InvalidUtf8 => "isomp4: invalid utf-8 string",
            AtomError::MaximumDepthReached => "isomp4: maximum recursion depth reached",
            AtomError::NoParentAtom => "isomp4: no parent atom",
            AtomError::NoPendingAtom => "isomp4: no atom pending read",
            AtomError::Overrun => "isomp4: overrun while reading atom",
            AtomError::SeekOutOfRange => "isomp4: out-of-bounds seek for a non-seekable stream",
            AtomError::UnexpectedEndOfAtom => "isomp4: unexpected end of atom",
            AtomError::UnexpectedPosition => "isomp4: unexpected position",
            AtomError::UnexpectedUnknownSizeAtom => "isomp4: unknown size atom has sized parent",
            AtomError::UnexpectedReadOperation => "isomp4: unexpected read operation",
            AtomError::UnknownAtomSize => "isomp4: unknown atom size",
            AtomError::Other(err) => return err,
        };
        Error::DecodeError(msg)
    }
}

// fn convert_timescale(
//     duration: u64,
//     src_timescale: NonZero<u32>,
//     dst_timescale: NonZero<u32>,
// ) -> Duration {
//     if src_timescale == dst_timescale {
//         return Duration::from(duration);
//     }
//     Duration::from(
//         ((duration as u128 * dst_timescale.get() as u128) / src_timescale.get() as u128) as u64,
//     )
// }

#[cfg(test)]
mod tests {
    use super::*;

    const TOTAL: u64 = 100 * 1024;

    fn entry(segment_duration: u64, media_time: i64) -> ElstEntry {
        ElstEntry { segment_duration, media_time, media_rate_int: 1, media_rate_frac: 0 }
    }

    /// At 44.1 kHz, in a movie that counts in 1 ms.
    fn find(entries: &[ElstEntry], itunes: Option<&str>) -> Option<(u64, u64)> {
        find_in(1_000, entries, itunes)
    }

    fn find_in(movie: u32, entries: &[ElstEntry], itunes: Option<&str>) -> Option<(u64, u64)> {
        let (rate, movie) = (NonZero::new(44_100).unwrap(), NonZero::new(movie).unwrap());
        Edit::find(rate, TOTAL, movie, entries, itunes).map(|edit| (edit.start, edit.end))
    }

    fn tag(delay: u64, padding: u64, frames: u64) -> String {
        format!(" 00000000 {delay:08X} {padding:08X} {frames:016X} 00000000 00000000")
    }

    #[test]
    fn edit_from_the_edit_list() {
        assert_eq!(find(&[], None), None);
        // 98,000 frames are 2222.2 ms.
        assert_eq!(find(&[entry(2_223, 1024)], None), Some((1024, 99_059)));
        // Up to the end, which is 2298.8 ms after the delay: rounded down, up, or not told.
        for ms in [2_298, 2_299, 9_000, 0] {
            assert_eq!(find(&[entry(ms, 1024)], None), Some((1024, TOTAL)), "{ms}");
        }
        assert_eq!(find(&[entry(2_297, 1024)], None), Some((1024, 102_322)));
        // All of it.
        assert_eq!(find(&[entry(2_322, 0)], None), None);
    }

    #[test]
    fn unusual_edit_lists_are_ignored() {
        assert_eq!(find(&[entry(100, -1), entry(2_000, 1024)], None), None);
        assert_eq!(find(&[entry(2_000, -1)], None), None);
        assert_eq!(find(&[entry(2_000, i64::MIN)], None), None);
        // Behind the end.
        assert_eq!(find(&[entry(0, TOTAL as i64)], None), None);
        assert_eq!(find(&[entry(10, TOTAL as i64 + 1)], None), None);
        assert_eq!(find(&[entry(u64::MAX, i64::MAX)], None), None);
        // Another speed.
        let twice = ElstEntry { media_rate_int: 2, ..entry(2_000, 1024) };
        assert_eq!(find(&[twice], None), None);
        let slower = ElstEntry { media_rate_int: 0, media_rate_frac: 0x4000, ..entry(2_000, 0) };
        assert_eq!(find(&[slower], None), None);
        // A part of the music: more than a second at the start, or at the end.
        assert_eq!(find(&[entry(0, 44_100)], None), Some((44_100, TOTAL)));
        assert_eq!(find(&[entry(0, 44_101)], None), None);
        assert_eq!(find(&[entry(1_000, 1024)], None), None);
    }

    #[test]
    fn edit_from_the_tag_of_itunes() {
        let ours = tag(2112, 288, 100_000);
        let ours = Some(ours.as_str());
        let cut = Some((2112, 102_112));
        assert_eq!(find(&[], ours), cut);
        // The edit list says that it's all of it, or the same less exactly.
        assert_eq!(find(&[entry(2_322, 0)], ours), cut);
        assert_eq!(find(&[entry(2_268, 2112)], ours), cut);
        assert_eq!(find_in(600, &[entry(1_361, 2112)], ours), cut);
        // It says something else.
        assert_eq!(find(&[entry(2_223, 1024)], ours), Some((1024, 99_059)));
        assert_eq!(find(&[entry(100, -1), entry(2_000, 1024)], ours), None);
        // The last packet says less than a whole one.
        assert_eq!(find(&[], Some(&tag(1024, 1000, TOTAL - 1024))), Some((1024, TOTAL)));
        // Nothing to cut off.
        assert_eq!(find(&[], Some(&tag(0, 0, TOTAL))), None);
    }

    #[test]
    fn a_tag_that_does_not_fit_is_ignored() {
        for (delay, padding, frames) in [
            (2112, 288, 98_900),
            (2112, 288, 101_100),
            (2112, 288, 0),
            (TOTAL, 0, 1),
            (44_101, 0, TOTAL - 44_101),
            (0, 44_101, TOTAL - 44_101),
            (u64::MAX, 1, 1),
            (1, u64::MAX, 1),
        ] {
            let tag = tag(delay, padding, frames);
            assert_eq!(find(&[], Some(&tag)), None, "{tag}");
        }
        for damaged in ["", " ", "0", " 0 840", "0 840 120", "0 x 120 186A0", "0 -840 120 186A0"] {
            assert_eq!(find(&[], Some(damaged)), None, "{damaged:?}");
        }
        // The edit list counts then.
        assert_eq!(find(&[entry(0, 1024)], Some("0 840")), Some((1024, TOTAL)));
    }

    #[test]
    fn packets_are_cut() {
        let edit = Edit { start: 2112, end: 10_300 };
        let cut = |ts, dur| {
            let (pts, dur, start, end) = edit.apply(ts, dur).unwrap();
            (pts.get(), dur, start, end)
        };
        // The first two are only delay.
        assert_eq!(cut(0, 1024), (-2112, 0, 1024, 0));
        assert_eq!(cut(1024, 1024), (-1088, 0, 1024, 0));
        assert_eq!(cut(2048, 1024), (-64, 960, 64, 0));
        assert_eq!(cut(3072, 1024), (960, 1024, 0, 0));
        assert_eq!(cut(9216, 1024), (7104, 1024, 0, 0));
        assert_eq!(cut(10_240, 1024), (8128, 60, 0, 964));
        // The last one says how much of it counts, but the decoder makes a whole one.
        assert_eq!(cut(10_240, 60), (8128, 60, 0, 964));
        // Only padding.
        assert_eq!(cut(11_264, 1024), (9152, 0, 0, 1024));
        // Delay and padding in one.
        let edit = Edit { start: 100, end: 500 };
        assert_eq!(edit.apply(0, 1024), Some((Timestamp::from(-100), 400, 100, 524)));
    }
}
