// Symphonia APE Bundle
// Copyright (c) 2024 The Project Symphonia Developers.
//
// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Monkey's Audio (APE) demuxer + decoder, ported to the Symphonia 0.6 API.
//!
//! Phase 65: the 0.5.5 hand-rolled APEv2/ID3 tag mapping was removed —
//! Symphonia 0.6 ships native `id3v2`/`ape` metadata readers which the probe
//! queues onto the reader automatically (idiomatic, lower-risk, parity via
//! upstream). DSP delegates to the unchanged external `ape-decoder` crate.

#![warn(rust_2018_idioms)]
#![forbid(unsafe_code)]

mod decoder;
mod demuxer;

pub use decoder::ApeDecoder;
pub use demuxer::ApeReader;

/// Custom Monkey's Audio codec id (no upstream id exists). `AudioCodecId::new`
/// ORs `0x8000_0000` with the FourCC, so this never collides with the
/// numeric well-known ids.
pub(crate) const CODEC_ID_APE: symphonia_core::codecs::audio::AudioCodecId =
    symphonia_core::codecs::audio::AudioCodecId::new(symphonia_core::common::FourCc::new(*b"APE "));
