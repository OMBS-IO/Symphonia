// Symphonia APE decoder — ported to Symphonia 0.6.
// Copyright (c) 2024 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

use symphonia_core::audio::{
    AsGenericAudioBufferRef, AudioBuffer, AudioMut, AudioSpec, GenericAudioBufferRef,
};
use symphonia_core::codecs::CodecInfo;
use symphonia_core::codecs::audio::{
    AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult,
};
use symphonia_core::codecs::registry::{RegisterableAudioDecoder, SupportedAudioCodec};
use symphonia_core::errors::{Error, Result, decode_error, unsupported_error};
use symphonia_core::packet::PacketRef;
use symphonia_core::support_audio_codec;

use ape_decoder::FrameDecoder;

use crate::CODEC_ID_APE;

/// Monkey's Audio (APE) decoder. DSP delegates to the external `ape-decoder`
/// crate; this is the Symphonia 0.6 trait glue.
pub struct ApeDecoder {
    params: AudioCodecParameters,
    /// Internal audio buffer (planar i32).
    buf: AudioBuffer<i32>,
    frame_decoder: FrameDecoder,
    channels: u16,
    bits_per_sample: u16,
}

impl ApeDecoder {
    pub fn try_new(params: &AudioCodecParameters, _opts: &AudioDecoderOptions) -> Result<Self> {
        if params.codec != CODEC_ID_APE {
            return unsupported_error("ape: unsupported codec type");
        }

        let sample_rate = params
            .sample_rate
            .ok_or(Error::DecodeError("ape: missing sample rate"))?;
        let channels = params
            .channels
            .clone()
            .ok_or(Error::DecodeError("ape: missing channels"))?;
        let bits_per_sample = params
            .bits_per_sample
            .ok_or(Error::DecodeError("ape: missing bits per sample"))? as u16;
        let max_frames = params.max_frames_per_packet.unwrap_or(73728 * 4) as usize;

        let extra = params
            .extra_data
            .as_ref()
            .ok_or(Error::DecodeError("ape: missing extra_data"))?;
        if extra.len() < 10 {
            return decode_error("ape: extra_data too short");
        }

        let version = u16::from_le_bytes([extra[0], extra[1]]);
        let compression_level = u16::from_le_bytes([extra[2], extra[3]]);
        let channels_count = u16::from_le_bytes([extra[6], extra[7]]);

        let frame_decoder =
            FrameDecoder::new(version, channels_count, bits_per_sample, compression_level)
                .map_err(|e| match e {
                    ape_decoder::ApeError::UnsupportedVersion(_) => {
                        Error::Unsupported("ape: unsupported version")
                    }
                    ape_decoder::ApeError::InvalidFormat(msg) => Error::DecodeError(msg),
                    _ => Error::DecodeError("ape: invalid decoder params"),
                })?;

        let buf_channels = channels.count() as u16;
        let spec = AudioSpec::new(sample_rate, channels);
        let buf = AudioBuffer::new(spec, max_frames);

        Ok(ApeDecoder {
            params: params.clone(),
            buf,
            frame_decoder,
            channels: buf_channels,
            bits_per_sample,
        })
    }

    fn decode_inner(&mut self, packet: &PacketRef<'_>) -> Result<()> {
        let data = packet.data;
        if data.len() < 5 {
            return decode_error("ape: packet too short");
        }

        let seek_remainder = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let frame_data = &data[4..];
        let frame_blocks = packet.dur.get() as usize;

        let pcm_bytes = self
            .frame_decoder
            .decode_frame(frame_data, seek_remainder, frame_blocks)
            .map_err(|e| match e {
                ape_decoder::ApeError::InvalidChecksum => {
                    Error::DecodeError("ape: frame CRC mismatch")
                }
                ape_decoder::ApeError::DecodingError(msg) => Error::DecodeError(msg),
                ape_decoder::ApeError::InvalidFormat(msg) => Error::DecodeError(msg),
                _ => Error::DecodeError("ape: decode error"),
            })?;

        // Defense-in-depth (mirrors the FLAC decoder): `render_uninit` panics
        // if `frame_blocks` exceeds capacity. ape-decoder's format parser
        // already bounds frame block counts, but guard against malformed
        // input / future drift rather than panic in the realtime path.
        if frame_blocks > self.buf.capacity() {
            return decode_error("ape: frame blocks exceed buffer capacity");
        }
        self.buf.clear();
        self.buf.render_uninit(Some(frame_blocks));

        let ch_count = self.channels as usize;

        match self.bits_per_sample {
            8 => {
                if pcm_bytes.len() < frame_blocks * ch_count {
                    return decode_error("ape: PCM data too short for 8-bit");
                }
                for ch in 0..ch_count {
                    let plane = self
                        .buf
                        .plane_mut(ch)
                        .ok_or(Error::DecodeError("ape: channel index out of range"))?;
                    for frame in 0..frame_blocks {
                        plane[frame] = pcm_bytes[frame * ch_count + ch] as i32 - 128;
                    }
                }
            }
            16 => {
                if pcm_bytes.len() < frame_blocks * ch_count * 2 {
                    return decode_error("ape: PCM data too short for 16-bit");
                }
                for ch in 0..ch_count {
                    let plane = self
                        .buf
                        .plane_mut(ch)
                        .ok_or(Error::DecodeError("ape: channel index out of range"))?;
                    for frame in 0..frame_blocks {
                        let o = (frame * ch_count + ch) * 2;
                        plane[frame] = i16::from_le_bytes([pcm_bytes[o], pcm_bytes[o + 1]]) as i32;
                    }
                }
            }
            24 => {
                if pcm_bytes.len() < frame_blocks * ch_count * 3 {
                    return decode_error("ape: PCM data too short for 24-bit");
                }
                for ch in 0..ch_count {
                    let plane = self
                        .buf
                        .plane_mut(ch)
                        .ok_or(Error::DecodeError("ape: channel index out of range"))?;
                    for frame in 0..frame_blocks {
                        let o = (frame * ch_count + ch) * 3;
                        let raw = pcm_bytes[o] as u32
                            | (pcm_bytes[o + 1] as u32) << 8
                            | (pcm_bytes[o + 2] as u32) << 16;
                        plane[frame] = if raw & 0x80_0000 != 0 {
                            (raw | 0xFF00_0000) as i32
                        } else {
                            raw as i32
                        };
                    }
                }
            }
            32 => {
                if pcm_bytes.len() < frame_blocks * ch_count * 4 {
                    return decode_error("ape: PCM data too short for 32-bit");
                }
                for ch in 0..ch_count {
                    let plane = self
                        .buf
                        .plane_mut(ch)
                        .ok_or(Error::DecodeError("ape: channel index out of range"))?;
                    for frame in 0..frame_blocks {
                        let o = (frame * ch_count + ch) * 4;
                        plane[frame] = i32::from_le_bytes([
                            pcm_bytes[o],
                            pcm_bytes[o + 1],
                            pcm_bytes[o + 2],
                            pcm_bytes[o + 3],
                        ]);
                    }
                }
            }
            _ => return unsupported_error("ape: unsupported bit depth"),
        }

        // Left-justify to 32-bit (FLAC convention) so downstream sample
        // conversion is bit-depth independent.
        if self.bits_per_sample < 32 {
            let shift = 32 - self.bits_per_sample as u32;
            self.buf.apply(|sample| sample << shift);
        }

        Ok(())
    }
}

impl AudioDecoder for ApeDecoder {
    fn codec_info(&self) -> &CodecInfo {
        &Self::supported_codecs().first().unwrap().info
    }

    fn reset(&mut self) {
        // APE frames are independently decodable — no persistent state.
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
        if let Err(e) = self.decode_inner(packet) {
            self.buf.clear();
            Err(e)
        } else {
            Ok(self.buf.as_generic_audio_buffer_ref())
        }
    }

    fn finalize(&mut self) -> FinalizeResult {
        Default::default()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.buf.as_generic_audio_buffer_ref()
    }
}

impl RegisterableAudioDecoder for ApeDecoder {
    fn try_registry_new(
        params: &AudioCodecParameters,
        opts: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>>
    where
        Self: Sized,
    {
        Ok(Box::new(ApeDecoder::try_new(params, opts)?))
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        &[support_audio_codec!(CODEC_ID_APE, "ape", "Monkey's Audio (APE)")]
    }
}
