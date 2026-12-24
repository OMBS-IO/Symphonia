// Symphonia
// Copyright (c) 2019-2026 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_core::support_format;

use symphonia_core::checksum::Crc16AnsiLe;
use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::AudioCodecParameters;
use symphonia_core::codecs::audio::well_known::{CODEC_ID_MP1, CODEC_ID_MP2, CODEC_ID_MP3};
use symphonia_core::errors::{Error, Result, SeekErrorKind, seek_error};
use symphonia_core::formats::prelude::*;
use symphonia_core::formats::probe::{ProbeFormatData, ProbeableFormat, Score, Scoreable};
use symphonia_core::formats::well_known::{FORMAT_ID_MP1, FORMAT_ID_MP2, FORMAT_ID_MP3};
use symphonia_core::io::*;
use symphonia_core::meta::{Metadata, MetadataLog};
use symphonia_core::util::text;

use crate::common::{FrameHeader, MpegLayer};
use crate::header::{self, MAX_MPEG_FRAME_SIZE, MPEG_HEADER_LEN};

use std::io::{Seek, SeekFrom};

use log::{debug, info, warn};

const MP1_FORMAT_INFO: FormatInfo =
    FormatInfo { format: FORMAT_ID_MP1, short_name: "mp1", long_name: "MPEG Audio Layer 1 Native" };

const MP2_FORMAT_INFO: FormatInfo =
    FormatInfo { format: FORMAT_ID_MP2, short_name: "mp2", long_name: "MPEG Audio Layer 2 Native" };

const MP3_FORMAT_INFO: FormatInfo =
    FormatInfo { format: FORMAT_ID_MP3, short_name: "mp3", long_name: "MPEG Audio Layer 3 Native" };

/// MPEG1 and MPEG2 audio elementary stream reader.
///
/// `MpaReader` implements a demuxer for the MPEG1 and MPEG2 audio elementary stream.
pub struct MpaReader<'s> {
    reader: MediaSourceStream<'s>,
    media_info: MediaInfo,
    tracks: Vec<Track>,
    chapters: Option<ChapterGroup>,
    metadata: MetadataLog,
    first_packet_pos: u64,
    next_packet_ts: Timestamp,
    /// How far the number of frames of the track can be trusted.
    length: Length,
    /// Of an estimated length: which place in the file is which time.
    places: Option<Places>,
}

/// Which place in a file is which time, as far as it is known: points with a constant bitrate
/// between them. At first it is measured, and where the file is read, it gets right.
///
/// The place that is read now is always at the time that this says, so that jumps agree with
/// each other, with what plays, and with the length.
struct Places {
    /// Bytes and audio frames from the first packet on, both rising. The last one is the end.
    points: Vec<(u64, f64)>,
}

impl Places {
    /// How far apart the points are where the file has been read.
    const STEP: u64 = 256 * 1024;

    /// `densities` are audio frames per byte, for parts of the same size.
    fn new(byte_len: u64, densities: &[f64]) -> Self {
        let mut points = vec![(0, 0.0)];
        let mut frames = 0.0;

        for (n, density) in (1..).zip(densities) {
            let pos = byte_len * n / densities.len() as u64;
            frames += (pos - points[points.len() - 1].0) as f64 * density;
            points.push((pos, frames));
        }

        Places { points }
    }

    fn end(&self) -> f64 {
        self.points[self.points.len() - 1].1
    }

    fn time_of(&self, pos: u64) -> f64 {
        let next = self.points.partition_point(|point| point.0 <= pos);

        match (self.points.get(next.wrapping_sub(1)), self.points.get(next)) {
            (Some(a), Some(b)) => a.1 + (pos - a.0) as f64 * (b.1 - a.1) / (b.0 - a.0) as f64,
            _ => self.end(),
        }
    }

    fn place_of(&self, time: f64) -> u64 {
        let next = self.points.partition_point(|point| point.1 <= time);

        match (self.points.get(next.wrapping_sub(1)), self.points.get(next)) {
            (Some(a), Some(b)) => a.0 + ((time - a.1) * (b.0 - a.0) as f64 / (b.1 - a.1)) as u64,
            _ => self.points[self.points.len() - 1].0,
        }
    }

    /// The file has been read from `from`, which is a point, up to `pos`, and that is `time`.
    /// What comes later is as far away from there as it was.
    fn learn(&mut self, from: u64, pos: u64, time: f64) {
        let shift = time - self.time_of(pos);
        let first = self.points.partition_point(|point| point.0 <= from);
        let after = self.points.partition_point(|point| point.0 <= pos);

        for point in &mut self.points[after..] {
            point.1 += shift;
        }

        self.points.splice(first..after, [(pos, time)]);
    }

    /// Makes `pos` a point, and returns its time.
    fn begin_at(&mut self, pos: u64) -> f64 {
        let time = self.time_of(pos);
        let at = self.points.partition_point(|point| point.0 < pos);

        if self.points.get(at).is_none_or(|point| point.0 != pos) {
            self.points.insert(at, (pos, time));
        }

        time
    }
}

/// How far the number of frames of a track can be trusted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Length {
    /// A tag states it, and the file is as long as the tag says. What comes after it is no audio.
    Stated,
    /// A tag states it, but doesn't say for how many bytes. There can be more after it.
    Unchecked,
    /// Estimated. The file is read up to its end, and only then is the length known.
    /// `learned` is up to where [`Places`] knows what has been read now.
    Estimated { learned: u64 },
}

impl Scoreable for MpaReader<'_> {
    fn score(mut src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        // Read the sync word for the first (assumed) MPEG frame and try to parse it into a header.
        let sync1 = header::read_frame_header_word_no_sync(&mut src)?;
        let hdr1 = header::parse_frame_header(sync1)?;

        // Since the first header was parsed successfully, this may be a MPEG audio format. However,
        // if there is enough data left to read the frame body and another frame header, then a
        // higher confidence may be gained. If there is not enough data left, return a partially
        // confident score.
        if src.bytes_available() < (hdr1.frame_size + header::MPEG_HEADER_LEN) as u64 {
            return Ok(Score::Supported(127));
        }

        // Skip the frame body.
        src.ignore_bytes(hdr1.frame_size as u64)?;

        // Read another sync word for the second (assumed) MPEG frame.
        let sync2 = header::read_frame_header_word_no_sync(&mut src)?;

        // The second sync word should look like a sync word.
        if !header::is_frame_header_word_synced(sync2) {
            return Ok(Score::Unsupported);
        }

        // Try to parse the second sync word into a header.
        let _ = header::parse_frame_header(sync2)?;

        Ok(Score::Supported(255))
    }
}

impl ProbeableFormat<'_> for MpaReader<'_> {
    fn try_probe_new(
        mss: MediaSourceStream<'_>,
        opts: FormatOptions,
    ) -> Result<Box<dyn FormatReader + '_>> {
        Ok(Box::new(MpaReader::try_new(mss, opts)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[
            // Layer 1
            support_format!(
                MP1_FORMAT_INFO,
                &["mp1"],
                &["audio/mpeg", "audio/mp1"],
                &[
                    &[0xff, 0xfe], // MPEG 1 with CRC
                    &[0xff, 0xff], // MPEG 1
                    &[0xff, 0xf6], // MPEG 2 with CRC
                    &[0xff, 0xf7], // MPEG 2
                    &[0xff, 0xe6], // MPEG 2.5 with CRC
                    &[0xff, 0xe7], // MPEG 2.5
                ]
            ),
            // Layer 2
            support_format!(
                MP2_FORMAT_INFO,
                &["mp2"],
                &["audio/mpeg", "audio/mp2"],
                &[
                    &[0xff, 0xfc], // MPEG 1 with CRC
                    &[0xff, 0xfd], // MPEG 1
                    &[0xff, 0xf4], // MPEG 2 with CRC
                    &[0xff, 0xf5], // MPEG 2
                    &[0xff, 0xe4], // MPEG 2.5 with CRC
                    &[0xff, 0xe5], // MPEG 2.5
                ]
            ),
            // Layer 3
            support_format!(
                MP3_FORMAT_INFO,
                &["mp3"],
                &["audio/mpeg", "audio/mp3"],
                &[
                    &[0xff, 0xfa], // MPEG 1 with CRC
                    &[0xff, 0xfb], // MPEG 1
                    &[0xff, 0xf2], // MPEG 2 with CRC
                    &[0xff, 0xf3], // MPEG 2
                    &[0xff, 0xe2], // MPEG 2.5 with CRC
                    &[0xff, 0xe3], // MPEG 2.5
                ]
            ),
        ]
    }
}

impl FormatReader for MpaReader<'_> {
    fn format_info(&self) -> &FormatInfo {
        // Safety: MpaReader only supports/has audio tracks.
        match self.tracks[0].codec_params.as_ref().unwrap().audio().unwrap().codec {
            CODEC_ID_MP1 => &MP1_FORMAT_INFO,
            CODEC_ID_MP2 => &MP2_FORMAT_INFO,
            CODEC_ID_MP3 => &MP3_FORMAT_INFO,
            _ => unreachable!(),
        }
    }

    fn media_info(&self) -> &MediaInfo {
        &self.media_info
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        let (header, data) = loop {
            // Between two parts, or at the end.
            if matches!(self.length, Length::Estimated { .. }) {
                skip_tags(&mut self.reader);
            }

            // Read the next MPEG frame.
            let (header, data) = match read_mpeg_frame(&mut self.reader) {
                Ok(frame) => frame,
                Err(Error::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    // MPEG streams have no well-defined end, so when no more frames can be read,
                    // consider the stream ended.
                    return Ok(None);
                }
                Err(err) => return Err(err),
            };

            // Check if the packet contains a Xing, Info, or VBRI tag.
            if is_maybe_info_tag(&data, &header) {
                if try_read_info_tag(&data, &header).is_some() {
                    // Discard the packet and tag since it was not at the start of the stream.
                    warn!("found an unexpected xing tag, discarding");
                    continue;
                }
            }
            else if is_maybe_vbri_tag(&data, &header)
                && try_read_vbri_tag(&data, &header).is_some()
            {
                // Discard the packet and tag since it was not at the start of the stream.
                warn!("found an unexpected vbri tag, discarding");
                continue;
            }

            break (header, data);
        };

        // The timestamp and duration for this packet.
        let pts = self.next_packet_ts;
        let dur = header.duration();

        // Advance the next packet timestamp based on this packet's duration. If it saturates, then
        // it is not possible to read further.
        self.next_packet_ts = match self.next_packet_ts.checked_add(dur) {
            Some(ts) => ts,
            None => return Ok(None),
        };

        let end_ts = self.tracks[0]
            .num_frames
            .map(Duration::from)
            .and_then(|dur| dur.timestamp_from(Timestamp::ZERO));

        let end_ts = match self.length {
            Length::Stated => end_ts,
            // Only the padding is cut off. A packet after that is audio the tag doesn't know of.
            Length::Unchecked => end_ts.filter(|end| {
                let padding = Duration::from(self.tracks[0].padding.unwrap_or(0));
                end.checked_add(padding).is_some_and(|end| pts < end)
            }),
            Length::Estimated { .. } => {
                self.improve_estimate();
                None
            }
        };

        // Build the packet.
        let packet = PacketBuilder::new()
            .track_id(0)
            .pts(pts)
            .trimmed_dur(dur, end_ts)
            .data(data)
            .build();

        Ok(Some(packet))
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.metadata.metadata()
    }

    fn chapters(&self) -> Option<&ChapterGroup> {
        self.chapters.as_ref()
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn seek(&mut self, mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        const MAX_REF_FRAMES: usize = 4;
        const REF_FRAMES_MASK: usize = MAX_REF_FRAMES - 1;

        // Get the timestamp of the desired audio frame.
        let required_ts = match to {
            // Frame timestamp given.
            SeekTo::Timestamp { ts, .. } => ts,
            // Time value given, calculate frame timestamp using the timebase.
            SeekTo::Time { time, .. } => {
                // The timebase is required to calculate the timestamp.
                let tb =
                    self.tracks[0].time_base.ok_or(Error::SeekError(SeekErrorKind::Unseekable))?;

                // If the timestamp overflows, the seek if out-of-range.
                tb.calc_timestamp(time).ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?
            }
        };

        self.learn();

        // Get the total duration of the track (excludes delay and padding).
        let dur_ts = self.tracks[0].num_frames.map(Duration::from);

        // Get the delay and padding values (or 0 if unknown).
        let delay = self.tracks[0].delay.unwrap_or(0);
        let padding = self.tracks[0].padding.unwrap_or(0);

        // Calculate the valid timestamp bounds of the track.
        let min_ts = Timestamp::from(-i64::from(delay));
        let max_ts = dur_ts
            .and_then(|dur| min_ts.checked_add(dur))
            .and_then(|dur| dur.checked_add(Duration::from(delay + padding)));

        // Ensure the seek position is within the bounds of the track.
        if required_ts < min_ts {
            return seek_error(SeekErrorKind::OutOfRange);
        }
        else if let Some(max_ts) = max_ts {
            if required_ts > max_ts && self.length == Length::Stated {
                return seek_error(SeekErrorKind::OutOfRange);
            }
        }

        let is_seekable = self.reader.is_seekable();

        // If the stream is unseekable and the required timestamp in the past, then return an
        // error, it is not possible to seek to it.
        if !is_seekable && required_ts < self.next_packet_ts {
            return seek_error(SeekErrorKind::ForwardOnly);
        }

        debug!("seeking to ts={required_ts}");

        // Step 1
        //
        // In coarse seek mode, the underlying media source stream will be roughly seeked based on
        // the required timestamp and the total duration of the media. Coarse seek mode requires a
        // seekable stream because the total length in bytes of the stream is required.
        //
        // In accurate seek mode, the underlying media source stream will not be seeked unless the
        // required timestamp is in the past, in which case the stream is seeked back to the start.
        match mode {
            SeekMode::Coarse if is_seekable => {
                // Without a sure length, a place after it is looked for from the end on.
                let place = max_ts.map_or(required_ts, |max_ts| required_ts.min(max_ts));
                self.preseek_coarse(place, min_ts, max_ts)?
            }
            SeekMode::Accurate => self.preseek_accurate(required_ts, min_ts)?,
            _ => (),
        };

        if let (Length::Estimated { learned }, Some(places)) = (&mut self.length, &mut self.places)
        {
            *learned = self.reader.pos().saturating_sub(self.first_packet_pos);
            places.begin_at(*learned);
        }

        // Step 2
        //
        // Following the pre-seek operation above, parse MPEG frames (packets) one-by-one from the
        // current position in the stream until the frame containing the desired timestamp is
        // reached. For coarse seeks, this should only parse a few packets. For accurate seeks, the
        // entire stream could potentially be parsed.
        let mut frames: [FramePos; MAX_REF_FRAMES] = Default::default();
        let mut n_parsed = 0;
        let mut body = Vec::new();

        loop {
            if matches!(self.length, Length::Estimated { .. }) {
                skip_tags(&mut self.reader);
            }

            // Sync to the next frame.
            let sync = match header::sync_frame(&mut self.reader) {
                Ok(sync) => sync,
                Err(Error::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
                    // MPEG streams have no well-defined end, so if no more frames can be read then
                    // assume the seek position is out-of-range. This would normally only happen if
                    // the duration of the track is unknown, or it is was longer than the track
                    // actually is.
                    return seek_error(SeekErrorKind::OutOfRange);
                }
                Err(err) => return Err(err),
            };

            // Parse the synced frame header.
            let header = header::parse_frame_header(sync)?;

            // Position of the frame header.
            let pos = self.reader.pos() - header::MPEG_HEADER_LEN as u64;

            // Calculate the duration of the frame.
            let frame_dur = header.duration();

            // Add the frame to the frame ring.
            frames[n_parsed & REF_FRAMES_MASK] = FramePos { pos, ts: self.next_packet_ts };
            n_parsed += 1;

            let next_packet_ts = match self.next_packet_ts.checked_add(frame_dur) {
                Some(ts) if ts <= required_ts => ts,
                // The timestamp of the next MPEG frame exceeds the desired timestamp, or it
                // exceeds the representable range. Rewind back to the start of the current frame
                // and end the search.
                _ => {
                    // The main_data_begin offset is a negative offset from the frame's header to
                    // where its main data begins. Therefore, for a decoder to properly decode this
                    // frame, the reader must provide previous (reference) frames up-to and
                    // including the frame that contains the first byte this frame's main_data.
                    let main_data_begin = read_main_data_begin(&mut self.reader, &header)? as u64;

                    debug!(
                        "found frame with ts={} @ pos={} with main_data_begin={}",
                        self.next_packet_ts, pos, main_data_begin
                    );

                    // The number of reference frames is 0 if main_data_begin is also 0. Otherwise,
                    // attempt to find the first (oldest) reference frame, then select 1 frame
                    // before that one to actually seek to.
                    let mut n_ref_frames = 0;
                    let mut ref_frame = &frames[(n_parsed - 1) & REF_FRAMES_MASK];

                    if main_data_begin > 0 {
                        // The maximum number of reference frames is limited to the number of frames
                        // read and the number of previous frames recorded.
                        let max_ref_frames = std::cmp::min(n_parsed, frames.len());

                        while n_ref_frames < max_ref_frames {
                            ref_frame = &frames[(n_parsed - n_ref_frames - 1) & REF_FRAMES_MASK];

                            if pos - ref_frame.pos >= main_data_begin {
                                break;
                            }

                            n_ref_frames += 1;
                        }

                        debug!(
                            "will seek -{} frame(s) to ts={} @ pos={} (-{} bytes)",
                            n_ref_frames,
                            ref_frame.ts,
                            ref_frame.pos,
                            pos - ref_frame.pos
                        );
                    }

                    // Do the actual seek to the reference frame.
                    self.reader.seek_buffered(ref_frame.pos);

                    self.next_packet_ts = ref_frame.ts;
                    break;
                }
            };

            // Otherwise, ignore the frame body.
            body.clear();
            body.extend_from_slice(&sync.to_be_bytes());
            body.resize(MPEG_HEADER_LEN + header.frame_size, 0);
            self.reader.read_buf_exact(&mut body[MPEG_HEADER_LEN..])?;

            // The tag of another part is no audio, and reading packets leaves it out as well.
            if try_read_info_tag(&body, &header).is_some()
                || try_read_vbri_tag(&body, &header).is_some()
            {
                n_parsed -= 1;
                continue;
            }

            // Increment the timestamp for the next packet.
            self.next_packet_ts = next_packet_ts;
        }

        self.improve_estimate();

        debug!(
            "seeked to ts={} (delta={})",
            self.next_packet_ts,
            self.next_packet_ts.saturating_delta(required_ts),
        );

        Ok(SeekedTo { track_id: 0, required_ts, actual_ts: self.next_packet_ts })
    }

    fn into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s>
    where
        Self: 's,
    {
        self.reader
    }
}

impl<'s> MpaReader<'s> {
    pub fn try_new(mut mss: MediaSourceStream<'s>, opts: FormatOptions) -> Result<Self> {
        // Try to read the first MPEG frame.
        let (header, packet) = read_mpeg_frame_strict(&mut mss)?;
        let audio_pos = mss.pos() - packet.len() as u64;
        let mut length = Length::Unchecked;

        // Use the header to populate the codec parameters.
        let mut codec_params = AudioCodecParameters::new();

        codec_params
            .for_codec(header.codec())
            .with_sample_rate(header.sample_rate)
            .with_channels(header.channel_mode.channels());

        // Create the track.
        let mut track = Track::new(0);

        track.with_codec_params(CodecParameters::Audio(codec_params));

        // Check if there is a Xing/Info tag contained in the first frame.
        if let Some(info_tag) = try_read_info_tag(&packet, &header) {
            // The LAME tag contains ReplayGain and padding information.
            if let Some(lame_tag) = info_tag.lame {
                track.with_delay(lame_tag.enc_delay).with_padding(lame_tag.enc_padding);
            }

            // The base Xing/Info tag may contain the number of MPEG frames.
            if let Some(num_mpeg_frames) = info_tag.num_frames {
                info!("using xing header for duration");

                // The total number of audio frames including delay and padding frames.
                let num_frames = u64::from(num_mpeg_frames) * u64::from(header.num_frames());

                // Remove delay and padding frames.
                let discard = track.delay.unwrap_or(0) + track.padding.unwrap_or(0);

                let num_frames = num_frames.saturating_sub(u64::from(discard));

                if let Some(num_bytes) = info_tag.num_bytes.filter(|n| *n > 0) {
                    length = check_length(&mut mss, audio_pos, num_bytes.into(), &header);
                }

                track.with_num_frames(num_frames);
            }
        }
        else if let Some(vbri_tag) = try_read_vbri_tag(&packet, &header) {
            info!("using vbri header for duration");

            let num_frames =
                u64::from(vbri_tag.num_mpeg_frames) * u64::from(header.num_frames());
            let num_bytes = u64::from(vbri_tag.num_bytes);

            if num_bytes > 0 {
                length = check_length(&mut mss, audio_pos, num_bytes, &header);
            }

            // Check if there is a VBRI tag.
            track.with_num_frames(num_frames);
        }
        else {
            // The first frame was not a Xing/Info header, rewind back to the start of the frame so
            // that it may be decoded.
            mss.seek_buffered_rev(MPEG_HEADER_LEN + header.frame_size);
            length = Length::Estimated { learned: 0 };
        }

        let mut places = None;

        if length != Length::Stated && mss.is_seekable() {
            info!("estimating duration from bitrate, may be inaccurate for vbr files");
            places = measure_places(&mut mss, &header);
        }

        if length == Length::Unchecked {
            // The tag is wrong if it is far from what is in the file.
            let is_near = |places: &Places| {
                let stated = track.num_frames.unwrap_or(0) as f64;
                (places.end() - stated).abs() <= stated * 0.15
            };

            if places.as_ref().is_some_and(|places| !is_near(places)) {
                length = Length::Estimated { learned: 0 };
            }
            else {
                places = None;
            }
        }

        // Without a duration, the number of frames is not sure.
        if let Some(num_frames) = track.num_frames.filter(|_| length == Length::Stated) {
            // Duration equals the number of frames because the timebase is always 1 / sample rate.
            track.with_duration(Duration::from(num_frames));
        }

        let first_packet_pos = mss.pos();
        let next_packet_ts = Timestamp::from(-i64::from(track.delay.unwrap_or(0)));

        let mut reader = MpaReader {
            reader: mss,
            media_info: MediaInfo::from_track(&track),
            tracks: vec![track],
            chapters: opts.external_data.chapters,
            metadata: opts.external_data.metadata.unwrap_or_default(),
            first_packet_pos,
            next_packet_ts,
            length,
            places,
        };

        reader.improve_estimate();

        Ok(reader)
    }

    /// Only what is still to be read is an estimate. So this gets better, and at the end it is
    /// right.
    fn improve_estimate(&mut self) {
        let (Length::Estimated { learned }, Some(places)) = (self.length, &self.places)
        else {
            return;
        };

        let pos = self.reader.pos().saturating_sub(self.first_packet_pos);

        if pos >= learned + Places::STEP {
            self.learn();
            return;
        }

        let left = places.end() - places.time_of(pos);
        let read = Timestamp::ZERO.duration_to(self.next_packet_ts).map_or(0, |dur| dur.get());
        self.tracks[0].num_frames = Some(read + left.max(0.0) as u64);
    }

    /// What has been read is known now. For an estimated length.
    fn learn(&mut self) {
        let (Length::Estimated { learned }, Some(places)) = (&mut self.length, &mut self.places)
        else {
            return;
        };

        let pos = self.reader.pos().saturating_sub(self.first_packet_pos);

        if pos > *learned {
            let start = Timestamp::from(-i64::from(self.tracks[0].delay.unwrap_or(0)));
            let time = self.next_packet_ts.abs_delta(start).get();
            places.learn(*learned, pos, time as f64);
            *learned = pos;
        }

        self.improve_estimate();
    }

    /// The reader has moved to another place of an estimated length: from now on this is its time,
    /// and what is learned begins here.
    fn begin_here(&mut self, min_ts: Timestamp) {
        let (Length::Estimated { learned }, Some(places)) = (&mut self.length, &mut self.places)
        else {
            return;
        };

        *learned = self.reader.pos().saturating_sub(self.first_packet_pos);

        let dur = Duration::from(places.begin_at(*learned) as u64);
        self.next_packet_ts = min_ts.saturating_add(dur);
    }

    /// Seeks the media source stream to a byte position roughly where the packet with the required
    /// timestamp should be located.
    fn preseek_coarse(
        &mut self,
        required_ts: Timestamp,
        min_ts: Timestamp,
        max_ts: Option<Timestamp>,
    ) -> Result<()> {
        // Get the length in bytes of the stream's audio data. It is not possible to coarsely seek
        // without knowing this.
        let audio_byte_len = match self.reader.byte_len() {
            Some(byte_len) => u128::from(byte_len - self.first_packet_pos),
            None => return seek_error(SeekErrorKind::Unseekable),
        };

        // It is not possible to coarse seek without knowing both the upper and lower timestamp
        // bounds, and the lower timestamp bound must be <= the upper timestamp bound.
        let max_ts = match max_ts {
            Some(max_ts) if max_ts >= min_ts => max_ts,
            _ => return seek_error(SeekErrorKind::Unseekable),
        };

        // Call invariants.
        debug_assert!(min_ts <= required_ts);
        debug_assert!(required_ts <= max_ts);

        if let (Length::Estimated { .. }, Some(places)) = (self.length, &self.places) {
            // A little before it, so that the packet found is not after the place.
            let place = places.place_of(required_ts.abs_delta(min_ts).get() as f64);
            let place = place.saturating_sub(MAX_MPEG_FRAME_SIZE as u64);

            self.reader.seek(SeekFrom::Start(self.first_packet_pos + place))?;
            // Now, because the next read can fail.
            self.begin_here(min_ts);

            // To the start of the next MPEG frame.
            let (_, packet) = read_mpeg_frame_strict(&mut self.reader)?;
            self.reader.seek_buffered_rev(packet.len());
            self.begin_here(min_ts);

            return Ok(());
        }

        // The total duration of the track.
        let total_dur = u128::from(max_ts.abs_delta(min_ts).get());

        // Calculate, roughly, the byte position of where the MPEG frame containing the required
        // timestamp should be in the media source stream relative to the start of the audio data.
        let seek_pos_rel =
            (u128::from(required_ts.abs_delta(min_ts).get()) * audio_byte_len) / total_dur;

        // It is preferable to return a packet with a timestamp before the requested timestamp.
        // Therefore, subtract the maximum packet size from the position found above to ensure this.
        let seek_pos = (seek_pos_rel + u128::from(self.first_packet_pos))
            .saturating_sub(MAX_MPEG_FRAME_SIZE as u128);

        // Seek the media source stream.
        self.reader.seek(SeekFrom::Start(
            seek_pos.try_into().map_err(|_| Error::SeekError(SeekErrorKind::OutOfRange))?,
        ))?;

        // The time belongs to this place from now on, also if the next read fails.
        let seek_pos_rel = seek_pos.saturating_sub(u128::from(self.first_packet_pos));
        let dur_to_pos = Duration::from(((seek_pos_rel * total_dur) / audio_byte_len) as u64);
        self.next_packet_ts = min_ts.checked_add(dur_to_pos).unwrap_or(max_ts);

        // Resync to the start of the next MPEG frame.
        let (header, _) = read_mpeg_frame_strict(&mut self.reader)?;

        // The byte position of the next MPEG frame relative to the start of the audio data.
        let audio_byte_pos = u128::from(self.reader.pos() - self.first_packet_pos);

        // Calculate, roughly, the duration from the start of the audio of the packet based on the
        // byte position after resync.
        let dur_to_pkt = Duration::from(((audio_byte_pos * total_dur) / audio_byte_len) as u64);

        // Assume the duration of a packet remains constant throughout the stream (not a
        // guarantee, but usually the case).
        let pkt_dur = header.duration();

        // Compute the timestamp of the next packet. First align the estimated duration from the
        // start of the audio to a packet boundary. Then add to the lower-bound timestamp. In
        // theory, this should never exceed the upper-bound timestamp.
        //
        // UNWRAP: The packet duration is always non-zero, and no larger than 1152.
        self.next_packet_ts =
            min_ts.checked_add(dur_to_pkt.align_down(pkt_dur).unwrap()).unwrap_or(max_ts);

        Ok(())
    }

    /// Seeks the media source stream back to the start of the first packet if the required
    /// timestamp is in the past.
    fn preseek_accurate(&mut self, required_ts: Timestamp, min_ts: Timestamp) -> Result<()> {
        if required_ts < self.next_packet_ts {
            let seeked_pos = self.reader.seek(SeekFrom::Start(self.first_packet_pos))?;

            // Successfuly seeked to the start of the stream, reset the next packet timestamp.
            self.next_packet_ts = min_ts;

            // Since the elementary stream has no timestamp information, the position seeked
            // to must be exactly as requested.
            if seeked_pos != self.first_packet_pos {
                return seek_error(SeekErrorKind::Unseekable);
            }
        }

        Ok(())
    }
}

/// Reads a MPEG frame and returns the header and buffer.
fn read_mpeg_frame(reader: &mut MediaSourceStream<'_>) -> Result<(FrameHeader, Vec<u8>)> {
    let (header, header_word) = loop {
        // Sync to the next frame header.
        let sync = header::sync_frame(reader)?;

        // Parse the frame header fully.
        if let Ok(header) = header::parse_frame_header(sync) {
            break (header, sync);
        }

        warn!("invalid mpeg audio header");
    };

    // Allocate frame buffer.
    let mut packet = vec![0u8; MPEG_HEADER_LEN + header.frame_size];
    packet[0..MPEG_HEADER_LEN].copy_from_slice(&header_word.to_be_bytes());

    // Read the frame body.
    reader.read_buf_exact(&mut packet[MPEG_HEADER_LEN..])?;

    // Return the parsed header and packet body.
    Ok((header, packet))
}

/// Reads a MPEG frame and checks if the next frame begins after the packet.
fn read_mpeg_frame_strict(reader: &mut MediaSourceStream<'_>) -> Result<(FrameHeader, Vec<u8>)> {
    loop {
        // Read the next MPEG frame.
        let (header, packet) = read_mpeg_frame(reader)?;

        // Get the position before trying to read the next header.
        let pos = reader.pos();

        // Read a sync word from the stream. If this read fails then the file may have ended and
        // this check cannot be performed.
        if let Ok(sync) = header::read_frame_header_word_no_sync(reader) {
            // If the stream is not synced to the next frame's sync word, or the next frame header
            // is not parseable or similar to the current frame header, then reject the current
            // packet since the stream likely synced to random data.
            if !header::is_frame_header_word_synced(sync) || !is_frame_header_similar(&header, sync)
            {
                warn!("skipping junk at {} bytes", pos - packet.len() as u64);

                // Seek back to the second byte of the rejected packet to prevent syncing to the
                // same spot again.
                reader.seek_buffered_rev(packet.len() + MPEG_HEADER_LEN - 1);
                continue;
            }
        }

        // Jump back to the position before the next header was read.
        reader.seek_buffered(pos);

        break Ok((header, packet));
    }
}

/// Check if a sync word parses to a frame header that is similar to the one provided.
fn is_frame_header_similar(header: &FrameHeader, sync: u32) -> bool {
    if let Ok(candidate) = header::parse_frame_header(sync) {
        if header.version == candidate.version
            && header.layer == candidate.layer
            && header.sample_rate == candidate.sample_rate
            && header.n_channels() == candidate.n_channels()
        {
            return true;
        }
    }

    false
}

#[derive(Default)]
struct FramePos {
    ts: Timestamp,
    pos: u64,
}

/// Reads the main_data_begin field from the side information of a MPEG audio frame.
fn read_main_data_begin<B: ReadBytes>(reader: &mut B, header: &FrameHeader) -> Result<u16> {
    // After the head the optional CRC is present.
    if header.has_crc {
        let _crc = reader.read_be_u16()?;
    }

    // For MPEG version 1 the first 9 bits is main_data_begin.
    let main_data_begin = if header.is_mpeg1() {
        reader.read_be_u16()? >> 7
    }
    // For MPEG version 2 the first 8 bits is main_data_begin.
    else {
        u16::from(reader.read_u8()?)
    };

    Ok(main_data_begin)
}

/// Checks if the audio, which begins at `audio_pos`, ends where a tag says. The reader stays
/// where it is.
fn check_length(
    reader: &mut MediaSourceStream<'_>,
    audio_pos: u64,
    num_bytes: u64,
    header: &FrameHeader,
) -> Length {
    /// Some encoders don't count the frame with the tag, so one can follow.
    const MIN_FRAMES: usize = 4;

    let Some(byte_len) = reader.byte_len().filter(|_| reader.is_seekable()) else {
        return Length::Unchecked;
    };

    let pos = reader.pos();
    let mut goes_on =
        |at| is_followed_by_audio(reader, at, header, MIN_FRAMES).unwrap_or(false);

    // Some count from the start of the file. Not if that is inside of the tags before the audio.
    let ends_at = |end_pos: u64, goes_on: &mut dyn FnMut(u64) -> bool| {
        end_pos <= byte_len + MAX_MPEG_FRAME_SIZE as u64 && !goes_on(end_pos)
    };
    let is_right = ends_at(audio_pos + num_bytes, &mut goes_on) 
        || (num_bytes > audio_pos && ends_at(num_bytes, &mut goes_on));

    match reader.seek(SeekFrom::Start(pos)) {
        Ok(_) if is_right => Length::Stated,
        _ => {
            info!("the audio does not end where its xing or vbri tag says");
            Length::Estimated { learned: 0 }
        }
    }
}

/// Checks if the audio goes on at `pos`, as in joined files, maybe after the tags of the parts,
/// or after a little of something else.
fn is_followed_by_audio(
    reader: &mut MediaSourceStream<'_>,
    pos: u64,
    header: &FrameHeader,
    min_frames: usize,
) -> Result<bool> {
    const MAX_JUNK: usize = 64 * 1024;

    reader.seek(SeekFrom::Start(pos))?;
    skip_tags(reader);

    let mut bytes = vec![0; MAX_JUNK];
    let mut len = 0;

    while len < bytes.len() {
        match reader.read_buf(&mut bytes[len..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => len += n,
        }
    }

    let bytes = &bytes[..len];

    Ok((0..len).any(|mut at| {
        (0..min_frames).all(|_| {
            let Some(sync) = bytes.get(at..at + MPEG_HEADER_LEN) else {
                return false;
            };

            let sync = u32::from_be_bytes([sync[0], sync[1], sync[2], sync[3]]);

            if !header::is_frame_header_word_synced(sync) {
                return false;
            }

            // The parts can be of a different kind.
            header::parse_frame_header(sync).is_ok_and(|next| {
                at += MPEG_HEADER_LEN + next.frame_size;
                next.layer == header.layer
            })
        })
    }))
}

/// Goes past the tags that begin where the reader is, if any. They can look like audio in places.
fn skip_tags(reader: &mut MediaSourceStream<'_>) {
    /// The end of one part and the start of the next can both have tags.
    const MAX_TAGS: usize = 4;

    for _ in 0..MAX_TAGS {
        let pos = reader.pos();
        let mut start = [0; 16];
        let mut len = 0;

        while len < start.len() {
            match reader.read_buf(&mut start[len..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => len += n,
            }
        }

        let tag_len = if start.starts_with(b"TAG") {
            128
        }
        else if start.starts_with(b"ID3") {
            10 + start[6..10].iter().fold(0, |size, b| size << 7 | u64::from(b & 0x7f))
        }
        else if start.starts_with(b"APETAGEX") {
            // The size is without the header, which is where this is.
            32 + u64::from(u32::from_le_bytes([start[12], start[13], start[14], start[15]]))
        }
        else {
            0
        };

        reader.seek_buffered(pos);

        // At the end of the file there can be less, and then the next read says so.
        if tag_len == 0 || reader.ignore_bytes(tag_len).is_err() {
            break;
        }
    }
}

/// Measures how many audio frames a byte is, at a few places all over the file: a song can start
/// with silence, for which a variable bitrate is low. The reader stays where it is.
fn measure_places(reader: &mut MediaSourceStream<'_>, header: &FrameHeader) -> Option<Places> {
    const MAX_PARTS: u64 = 8;
    /// A jump in a long file goes by these places, so there are more of them, and longer ones.
    const LONG_FILE: u64 = 32 * 1024 * 1024;
    const MAX_PARTS_LONG: u64 = 32;
    /// Shorter parts are not worth it.
    const MIN_PART_LEN: u64 = 16 * 1024;

    let start_pos = reader.pos();
    let total_len = reader.byte_len()?.checked_sub(start_pos)?;
    let is_long = total_len > LONG_FILE;
    let max_parts = if is_long { MAX_PARTS_LONG } else { MAX_PARTS };
    let parts = (total_len / MIN_PART_LEN).clamp(1, max_parts);
    let (max_frames, max_len) = if is_long { (256, 32 * 1024) } else { (16, 16 * 1024) };

    let mut densities = Vec::new();

    for part in 0..parts {
        // In the middle of the part. A short file is measured from its start.
        let pos = if parts == 1 { 0 } else { total_len * (2 * part + 1) / (2 * parts) };

        if reader.seek(SeekFrom::Start(start_pos + pos)).is_err() {
            break;
        }

        // A part without music, such as a picture in a tag at the end, has none. What is found
        // then belongs to a later part. In one that begins without, there is less.
        let part_end = start_pos + total_len * (part + 1) / parts;
        let measured = measure_avg_mpeg_frame_len(reader, max_frames, max_len)
            .filter(|m| m.0 < part_end);
        densities.push(measured.map_or(0.0, |(found, len)| {
            // The next frame can be up to a frame away.
            let found = found.saturating_sub(MAX_MPEG_FRAME_SIZE as u64);
            let share = (part_end - found) as f64 / (part_end - start_pos - pos) as f64;
            f64::from(header.num_frames()) / len * share.min(1.0)
        }));
    }

    // Rewind back to the first frame seen upon entering this function.
    reader.seek(SeekFrom::Start(start_pos)).ok()?;

    Some(Places::new(total_len, &densities)).filter(|places| places.end() > 0.0)
}

/// Measures the average length of up-to about `max_frames` MPEG frames from the next one on, or
/// `max_len` bytes. Where that one begins, and the length.
fn measure_avg_mpeg_frame_len(
    reader: &mut MediaSourceStream<'_>,
    max_frames: u32,
    max_len: usize,
) -> Option<(u64, f64)> {
    let (_, packet) = read_mpeg_frame_strict(reader).ok()?;
    let start_pos = reader.pos() - packet.len() as u64;

    let mut total_frame_len = packet.len();
    let mut total_frames = 1;

    while total_frames <= max_frames && total_frame_len <= max_len {
        // The file ends, or there is something else between the frames.
        let Ok(header) = reader.read_be_u32().map_err(Error::from).and_then(header::parse_frame_header)
        else {
            break;
        };

        if reader.ignore_bytes(header.frame_size as u64).is_err() {
            break;
        }

        total_frame_len += MPEG_HEADER_LEN + header.frame_size;
        total_frames += 1;
    }

    Some((start_pos, total_frame_len as f64 / f64::from(total_frames)))
}

const XING_TAG_ID: [u8; 4] = *b"Xing";
const INFO_TAG_ID: [u8; 4] = *b"Info";

/// The LAME tag is an extension to the Xing/Info tag.
#[allow(dead_code)]
struct LameTag {
    encoder: String,
    replaygain_peak: Option<f32>,
    replaygain_radio: Option<f32>,
    replaygain_audiophile: Option<f32>,
    enc_delay: u32,
    enc_padding: u32,
}

/// The Xing/Info time additional information for regarding a MP3 file.
#[allow(dead_code)]
struct XingInfoTag {
    num_frames: Option<u32>,
    num_bytes: Option<u32>,
    toc: Option<[u8; 100]>,
    quality: Option<u32>,
    is_cbr: bool,
    lame: Option<LameTag>,
}

/// Try to read a Xing/Info tag from the provided MPEG frame.
fn try_read_info_tag(buf: &[u8], header: &FrameHeader) -> Option<XingInfoTag> {
    // The Info header is a completely optional piece of information. Therefore, flatten an error
    // reading the tag into a None.
    try_read_info_tag_inner(buf, header).ok().flatten()
}

fn try_read_info_tag_inner(buf: &[u8], header: &FrameHeader) -> Result<Option<XingInfoTag>> {
    // Do a quick check that this is a Xing/Info tag.
    if !is_maybe_info_tag(buf, header) {
        return Ok(None);
    }

    // The position of the Xing/Info tag relative to the end of the header. This is equal to the
    // side information length for the frame.
    let offset = header.side_info_len();

    // Start the CRC with the header and side information.
    let mut crc16 = Crc16AnsiLe::new(0);
    crc16.process_buf_bytes(&buf[..offset + MPEG_HEADER_LEN]);

    // Start reading the Xing/Info tag after the side information.
    let mut reader = MonitorStream::new(BufReader::new(&buf[offset + MPEG_HEADER_LEN..]), crc16);

    // Check for Xing/Info header.
    let id = reader.read_quad_bytes()?;

    if id != XING_TAG_ID && id != INFO_TAG_ID {
        return Ok(None);
    }

    // The "Info" id is used for CBR files.
    let is_cbr = id == INFO_TAG_ID;

    // Flags indicates what information is provided in this Xing/Info tag.
    let flags = reader.read_be_u32()?;

    let num_frames = if flags & 0x1 != 0 { Some(reader.read_be_u32()?) } else { None };

    let num_bytes = if flags & 0x2 != 0 { Some(reader.read_be_u32()?) } else { None };

    let toc = if flags & 0x4 != 0 {
        let mut toc = [0; 100];
        reader.read_buf_exact(&mut toc)?;
        Some(toc)
    }
    else {
        None
    };

    let quality = if flags & 0x8 != 0 { Some(reader.read_be_u32()?) } else { None };

    /// The full LAME extension size.
    const LAME_EXT_LEN: u64 = 36;
    /// The minimal LAME extension size up-to the encode delay & padding fields.
    const MIN_LAME_EXT_LEN: u64 = 24;

    // The LAME extension may not always be present, or complete. The important fields in the
    // extension are within the first 24 bytes. Therefore, try to read those if they're available.
    let lame = if reader.inner().bytes_available() >= MIN_LAME_EXT_LEN {
        // Encoder string.
        let mut encoder = [0; 9];
        reader.read_buf_exact(&mut encoder)?;

        // Revision.
        let _revision = reader.read_u8()?;

        // Lowpass filter value.
        let _lowpass = reader.read_u8()?;

        // Replay gain peak in 9.23 (bit) fixed-point format.
        let replaygain_peak = match reader.read_be_u32()? {
            0 => None,
            peak => Some(32767.0 * (peak as f32 / 2.0f32.powi(23))),
        };

        // Radio replay gain.
        let replaygain_radio = parse_lame_tag_replaygain(reader.read_be_u16()?, 1);

        // Audiophile replay gain.
        let replaygain_audiophile = parse_lame_tag_replaygain(reader.read_be_u16()?, 2);

        // Encoding flags & ATH type.
        let _encoding_flags = reader.read_u8()?;

        // Arbitrary bitrate.
        let _abr = reader.read_u8()?;

        let (enc_delay, enc_padding) = {
            let trim = reader.read_be_u24()?;

            if encoder[..4] == *b"LAME" || encoder[..4] == *b"Lavf" || encoder[..4] == *b"Lavc" {
                let delay = 528 + 1 + (trim >> 12);
                let padding = trim & ((1 << 12) - 1);

                (delay, padding.saturating_sub(528 + 1))
            }
            else {
                (0, 0)
            }
        };

        // If possible, attempt to read the extra fields of the extension if they weren't
        // truncated.
        let crc = if reader.inner().bytes_available() >= LAME_EXT_LEN - MIN_LAME_EXT_LEN {
            // Flags.
            let _misc = reader.read_u8()?;

            // MP3 gain.
            let _mp3_gain = reader.read_u8()?;

            // Preset and surround info.
            let _surround_info = reader.read_be_u16()?;

            // Music length.
            let _music_len = reader.read_be_u32()?;

            // Music (audio) CRC.
            let _music_crc = reader.read_be_u16()?;

            // The tag CRC. LAME always includes this CRC regardless of the protection bit, but
            // other encoders may only do so if the protection bit is set.
            if header.has_crc || encoder[..4] == *b"LAME" {
                // Read the CRC using the inner reader to not change the computed CRC.
                Some(reader.inner_mut().read_be_u16()?)
            }
            else {
                // No CRC is present.
                None
            }
        }
        else {
            // The tag is truncated. No CRC will be present.
            info!("xing tag lame extension is truncated");
            None
        };

        // If there was no CRC written, then assume the tag is correct. Otherwise, use the CRC.
        // Accept a written CRC of 0 which defacto means to ignore the CRC.
        let is_tag_ok = crc.is_none_or(|crc| crc == 0 || crc == reader.monitor().crc());

        if is_tag_ok {
            // The CRC matched or is not present.
            Some(LameTag {
                // F6: LAME encoder string is ASCII by convention ("LAME3.100") but
                // route through the cp1252 fallback for consistency with the other
                // Symphonia text-decode sites. Net-no-change for spec-conformant taggers.
                encoder: text::decode_utf8_or_cp1252_lossy(&encoder),
                replaygain_peak,
                replaygain_radio,
                replaygain_audiophile,
                enc_delay,
                enc_padding,
            })
        }
        else {
            // The CRC did not match, this is probably not a LAME tag.
            warn!("xing tag lame extension crc mismatch");
            None
        }
    }
    else {
        // Frame not large enough for a LAME tag.
        info!("xing tag too small for lame extension");
        None
    };

    Ok(Some(XingInfoTag { num_frames, num_bytes, toc, quality, is_cbr, lame }))
}

fn parse_lame_tag_replaygain(value: u16, expected_name: u8) -> Option<f32> {
    // The 3 most-significant bits are the name code.
    let name = ((value & 0xe000) >> 13) as u8;

    if name == expected_name {
        let gain = (value & 0x01ff) as f32 / 10.0;
        Some(if value & 0x200 != 0 { -gain } else { gain })
    }
    else {
        None
    }
}

/// Perform a fast check to see if the packet contains a Xing/Info tag. If this returns true, the
/// packet should be parsed fully to ensure it is in fact a tag.
fn is_maybe_info_tag(buf: &[u8], header: &FrameHeader) -> bool {
    const MIN_XING_TAG_LEN: usize = 8;

    // Only supported with layer 3 packets.
    if header.layer != MpegLayer::Layer3 {
        return false;
    }

    // The position of the Xing/Info tag relative to the start of the packet. This is equal to the
    // side information length for the frame.
    let offset = header.side_info_len() + MPEG_HEADER_LEN;

    // The packet must be big enough to contain a tag.
    if buf.len() < offset + MIN_XING_TAG_LEN {
        return false;
    }

    // The tag ID must be present and correct.
    let id = &buf[offset..offset + 4];

    if id != XING_TAG_ID && id != INFO_TAG_ID {
        return false;
    }

    // The side information should be zeroed.
    !buf[MPEG_HEADER_LEN..offset].iter().any(|&b| b != 0)
}

const VBRI_TAG_ID: [u8; 4] = *b"VBRI";

/// The contents of a VBRI tag.
#[allow(dead_code)]
struct VbriTag {
    num_bytes: u32,
    num_mpeg_frames: u32,
}

/// Try to read a VBRI tag from the provided MPEG frame.
fn try_read_vbri_tag(buf: &[u8], header: &FrameHeader) -> Option<VbriTag> {
    // The VBRI header is a completely optional piece of information. Therefore, flatten an error
    // reading the tag into a None.
    try_read_vbri_tag_inner(buf, header).ok().flatten()
}

fn try_read_vbri_tag_inner(buf: &[u8], header: &FrameHeader) -> Result<Option<VbriTag>> {
    // Do a quick check that this is a VBRI tag.
    if !is_maybe_vbri_tag(buf, header) {
        return Ok(None);
    }

    let mut reader = BufReader::new(buf);

    // The VBRI tag is always 32 bytes after the header.
    reader.ignore_bytes(MPEG_HEADER_LEN as u64 + 32)?;

    // Check for the VBRI signature.
    let id = reader.read_quad_bytes()?;

    if id != VBRI_TAG_ID {
        return Ok(None);
    }

    // The version is always 1.
    let version = reader.read_be_u16()?;

    if version != 1 {
        return Ok(None);
    }

    // Delay is a 2-byte big-endiann floating point value?
    let _delay = reader.read_be_u16()?;
    let _quality = reader.read_be_u16()?;

    let num_bytes = reader.read_be_u32()?;
    let num_mpeg_frames = reader.read_be_u32()?;

    Ok(Some(VbriTag { num_bytes, num_mpeg_frames }))
}

/// Perform a fast check to see if the packet contains a VBRI tag. If this returns true, the
/// packet should be parsed fully to ensure it is in fact a tag.
fn is_maybe_vbri_tag(buf: &[u8], header: &FrameHeader) -> bool {
    const MIN_VBRI_TAG_LEN: usize = 26;
    const VBRI_TAG_OFFSET: usize = 36;

    // Only supported with layer 3 packets.
    if header.layer != MpegLayer::Layer3 {
        return false;
    }

    // The packet must be big enough to contain a tag.
    if buf.len() < VBRI_TAG_OFFSET + MIN_VBRI_TAG_LEN {
        return false;
    }

    // The tag ID must be present and correct.
    let id = &buf[VBRI_TAG_OFFSET..VBRI_TAG_OFFSET + 4];

    if id != VBRI_TAG_ID {
        return false;
    }

    // The bytes preceeding the VBRI tag (mostly the side information) should be all 0.
    !buf[MPEG_HEADER_LEN..VBRI_TAG_OFFSET].iter().any(|&b| b != 0)
}
