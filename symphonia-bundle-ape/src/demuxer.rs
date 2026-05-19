// Symphonia APE demuxer — ported to Symphonia 0.6.
// Copyright (c) 2024 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use std::io::{Seek, SeekFrom};

use symphonia_core::audio::Channels;
use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::AudioCodecParameters;
use symphonia_core::common::FourCc;
use symphonia_core::errors::{Error, Result, SeekErrorKind, seek_error};
use symphonia_core::formats::prelude::*;
use symphonia_core::formats::probe::{
    ProbeFormatData, ProbeableFormat, Score, Scoreable,
};
use symphonia_core::formats::{FormatId, FormatInfo};
use symphonia_core::io::{MediaSourceStream, ScopedStream};
use symphonia_core::meta::{Metadata, MetadataLog};
use symphonia_core::support_format;
use symphonia_core::units::{Duration as SymDuration, Timestamp};

use ape_decoder::format::ApeFileInfo;

use crate::CODEC_ID_APE;

const APE_FORMAT_INFO: FormatInfo = FormatInfo {
    format: FormatId::new(FourCc::new(*b"APE ")),
    short_name: "ape",
    long_name: "Monkey's Audio",
};

/// Build the decoder extra-data blob (LE): version(u16), compression_level
/// (u16), bits_per_sample(u16), channels(u16), format_flags(u16), pad(u16).
fn build_extra_data(info: &ApeFileInfo) -> Box<[u8]> {
    let mut buf = vec![0u8; 12];
    buf[0..2].copy_from_slice(&info.descriptor.version.to_le_bytes());
    buf[2..4].copy_from_slice(&info.header.compression_level.to_le_bytes());
    buf[4..6].copy_from_slice(&info.header.bits_per_sample.to_le_bytes());
    buf[6..8].copy_from_slice(&info.header.channels.to_le_bytes());
    buf[8..10].copy_from_slice(&info.header.format_flags.to_le_bytes());
    buf.into_boxed_slice()
}

/// Monkey's Audio (APE) format reader (demuxer).
pub struct ApeReader<'s> {
    reader: MediaSourceStream<'s>,
    media_info: MediaInfo,
    tracks: Vec<Track>,
    attachments: Vec<Attachment>,
    chapters: Option<ChapterGroup>,
    metadata: MetadataLog,
    file_info: ApeFileInfo,
    current_frame: u32,
}

impl<'s> ApeReader<'s> {
    pub fn try_new(mss: MediaSourceStream<'s>, opts: FormatOptions) -> Result<Self> {
        let mut reader = mss;

        let file_info = ape_decoder::format::parse(&mut reader).map_err(|e| match e {
            ape_decoder::ApeError::InvalidFormat(msg) => Error::DecodeError(msg),
            ape_decoder::ApeError::UnsupportedVersion(_) => {
                Error::DecodeError("ape: unsupported version")
            }
            ape_decoder::ApeError::InvalidChecksum => Error::DecodeError("ape: invalid checksum"),
            ape_decoder::ApeError::DecodingError(msg) => Error::DecodeError(msg),
            ape_decoder::ApeError::Io(_) => Error::DecodeError("ape: I/O error during header parse"),
            _ => Error::DecodeError("ape: unknown error during header parse"),
        })?;

        let header = &file_info.header;

        if header.channels == 0 || header.channels > 8 {
            return Err(Error::Unsupported("ape: unsupported channel count (must be 1-8)"));
        }

        let mut codec_params = AudioCodecParameters::new();
        codec_params
            .for_codec(CODEC_ID_APE)
            .with_sample_rate(header.sample_rate)
            .with_bits_per_sample(header.bits_per_sample as u32)
            .with_channels(Channels::Discrete(header.channels))
            .with_max_frames_per_packet(header.blocks_per_frame as u64)
            .with_extra_data(build_extra_data(&file_info));

        let mut track = Track::new(0);
        track.with_codec_params(CodecParameters::Audio(codec_params));
        let total = file_info.total_blocks as u64;
        track.with_num_frames(total);
        track.with_duration(SymDuration::new(total));

        Ok(ApeReader {
            reader,
            media_info: MediaInfo::new(),
            tracks: vec![track],
            attachments: Vec::new(),
            chapters: None,
            // Symphonia 0.6's native id3v2/ape metadata readers are run by the
            // probe and queued into `opts.external_data.metadata`; consume it
            // here (identical to FLAC/MP3) so APEv2 + ID3v2 tags reach the
            // caller. The old 0.5.5 hand-rolled `read_metadata`/`APE_TAG_MAP`
            // is replaced by this delegation. Empty when opened without a
            // probe (e.g. direct `try_new`).
            metadata: opts.external_data.metadata.unwrap_or_default(),
            file_info,
            current_frame: 0,
        })
    }

    fn seek_remainder(&self, frame_idx: u32) -> u32 {
        let seek_byte = self.file_info.seek_byte(frame_idx);
        let seek_byte_0 = self.file_info.seek_byte(0);
        ((seek_byte - seek_byte_0) % 4) as u32
    }
}

impl Scoreable for ApeReader<'_> {
    fn score(_src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score> {
        Ok(Score::Supported(255))
    }
}

impl ProbeableFormat<'_> for ApeReader<'_> {
    fn try_probe_new(
        mss: MediaSourceStream<'_>,
        opts: FormatOptions,
    ) -> Result<Box<dyn FormatReader + '_>> {
        Ok(Box::new(ApeReader::try_new(mss, opts)?))
    }

    fn probe_data() -> &'static [ProbeFormatData] {
        &[support_format!(
            APE_FORMAT_INFO,
            &["ape"],
            &["audio/x-ape", "audio/ape"],
            &[b"MAC "]
        )]
    }
}

impl FormatReader for ApeReader<'_> {
    fn format_info(&self) -> &FormatInfo {
        &APE_FORMAT_INFO
    }

    fn media_info(&self) -> &MediaInfo {
        &self.media_info
    }

    fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    fn chapters(&self) -> Option<&ChapterGroup> {
        self.chapters.as_ref()
    }

    fn metadata(&mut self) -> Metadata<'_> {
        self.metadata.metadata()
    }

    fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    fn seek(&mut self, _mode: SeekMode, to: SeekTo) -> Result<SeekedTo> {
        let Some(track) = self.tracks.first() else {
            return seek_error(SeekErrorKind::Unseekable);
        };

        let ts: i64 = match to {
            SeekTo::Timestamp { ts, .. } => ts.get(),
            SeekTo::Time { time, .. } => {
                let tb = track
                    .time_base
                    .ok_or(Error::SeekError(SeekErrorKind::Unseekable))?;
                tb.calc_timestamp(time)
                    .ok_or(Error::SeekError(SeekErrorKind::OutOfRange))?
                    .get()
            }
        };

        let total = self.file_info.total_blocks as i64;
        if ts < 0 || ts >= total {
            return seek_error(SeekErrorKind::OutOfRange);
        }
        let ts = ts as u64;

        let bpf = self.file_info.header.blocks_per_frame as u64;
        let frame_idx = (ts / bpf) as u32;
        let actual_ts = frame_idx as u64 * bpf;
        self.current_frame = frame_idx;

        Ok(SeekedTo {
            track_id: 0,
            required_ts: Timestamp::new(ts as i64),
            actual_ts: Timestamp::new(actual_ts as i64),
        })
    }

    fn next_packet(&mut self) -> Result<Option<Packet>> {
        let frame_idx = self.current_frame;

        if frame_idx >= self.file_info.header.total_frames {
            return Ok(None);
        }

        let seek_byte = self.file_info.seek_byte(frame_idx);
        let seek_remainder = self.seek_remainder(frame_idx);
        let frame_bytes = self.file_info.frame_byte_count(frame_idx);
        let frame_blocks = self.file_info.frame_block_count(frame_idx) as u64;

        if frame_bytes > 64 * 1024 * 1024 {
            return Err(Error::DecodeError("ape: frame data exceeds 64 MB"));
        }

        let read_bytes = (frame_bytes as u32 + seek_remainder + 4) as usize;

        self.reader
            .seek(SeekFrom::Start(seek_byte - seek_remainder as u64))?;

        let mut frame_data = vec![0u8; read_bytes];
        let mut total_read = 0;
        while total_read < read_bytes {
            let n = std::io::Read::read(&mut self.reader, &mut frame_data[total_read..])?;
            if n == 0 {
                break;
            }
            total_read += n;
        }
        frame_data.truncate(total_read);

        let mut packet_data = Vec::with_capacity(4 + frame_data.len());
        packet_data.extend_from_slice(&seek_remainder.to_le_bytes());
        packet_data.extend_from_slice(&frame_data);

        let ts = frame_idx as u64 * self.file_info.header.blocks_per_frame as u64;
        self.current_frame += 1;

        Ok(Some(Packet::new(
            0,
            Timestamp::new(ts as i64),
            SymDuration::new(frame_blocks),
            packet_data,
        )))
    }

    fn into_inner<'a>(self: Box<Self>) -> MediaSourceStream<'a>
    where
        Self: 'a,
    {
        self.reader
    }
}
