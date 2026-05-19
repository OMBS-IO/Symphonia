// Integration tests for symphonia-bundle-ape (ported to Symphonia 0.6).
//
// Full pipeline: open → ApeReader (FormatReader) → ApeDecoder → buffer,
// compared against the standalone ape-decoder's reference WAVs. Fixtures are
// shared with the ape-decoder crate (`../../decoder/tests/fixtures`).

use std::fs::File;
use std::path::PathBuf;

use symphonia_core::codecs::CodecParameters;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::formats::prelude::*;
use symphonia_core::formats::{SeekMode, SeekTo};
use symphonia_core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia_core::units::Timestamp;

use symphonia_bundle_ape::{ApeDecoder, ApeReader, CODEC_ID_APE};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../decoder/tests/fixtures/ape")
        .join(name)
}
fn ref_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../decoder/tests/fixtures/ref")
        .join(name)
}

fn audio_params(reader: &ApeReader<'_>) -> AudioCodecParameters {
    match reader.tracks()[0].codec_params.as_ref() {
        Some(CodecParameters::Audio(a)) => a.clone(),
        _ => panic!("expected audio codec params"),
    }
}

fn open_ape(filename: &str) -> (ApeReader<'static>, ApeDecoder) {
    let path = fixture_path(filename);
    let file = File::open(&path).unwrap_or_else(|e| panic!("open {}: {}", path.display(), e));
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());

    let reader = ApeReader::try_new(mss, FormatOptions::default())
        .unwrap_or_else(|e| panic!("ApeReader::try_new for {filename}: {e}"));

    let acp = audio_params(&reader);
    assert_eq!(acp.codec, CODEC_ID_APE);

    let decoder = ApeDecoder::try_new(&acp, &AudioDecoderOptions::default())
        .unwrap_or_else(|e| panic!("ApeDecoder::try_new for {filename}: {e}"));

    (reader, decoder)
}

/// Decode an entire APE file, returning interleaved i32 + (channels, bps, sr).
fn decode_all(filename: &str) -> (Vec<i32>, u16, u16, u32) {
    let (mut reader, mut decoder) = open_ape(filename);
    let acp = audio_params(&reader);
    let channels = acp.channels.as_ref().unwrap().count() as u16;
    let bps = acp.bits_per_sample.unwrap() as u16;
    let sr = acp.sample_rate.unwrap();

    let mut all: Vec<i32> = Vec::new();
    let mut tmp: Vec<i32> = Vec::new();
    while let Some(packet) = reader.next_packet().expect("next_packet") {
        let buf = decoder.decode(&packet).expect("decode");
        tmp.clear();
        buf.copy_to_vec_interleaved(&mut tmp);
        all.extend_from_slice(&tmp);
    }
    (all, channels, bps, sr)
}

/// Reference WAV → interleaved i32 (skips the 44-byte header).
fn load_reference_wav(name: &str, bps: u16) -> Vec<i32> {
    let data = std::fs::read(ref_path(name)).unwrap();
    let pcm = &data[44..];
    match bps {
        8 => pcm.iter().map(|&b| b as i32 - 128).collect(),
        16 => pcm
            .chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]) as i32)
            .collect(),
        24 => pcm
            .chunks_exact(3)
            .map(|c| {
                let raw = c[0] as u32 | (c[1] as u32) << 8 | (c[2] as u32) << 16;
                if raw & 0x80_0000 != 0 {
                    (raw | 0xFF00_0000) as i32
                } else {
                    raw as i32
                }
            })
            .collect(),
        32 => pcm
            .chunks_exact(4)
            .map(|c| i32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect(),
        _ => panic!("unsupported bps {bps}"),
    }
}

#[test]
fn test_format_detection() {
    let (reader, _d) = open_ape("sine_16s_c2000.ape");
    let acp = audio_params(&reader);
    assert_eq!(acp.codec, CODEC_ID_APE);
    assert_eq!(acp.sample_rate, Some(44100));
    assert_eq!(acp.bits_per_sample, Some(16));
    assert_eq!(acp.channels.as_ref().unwrap().count(), 2);
    assert_eq!(reader.format_info().short_name, "ape");
}

#[test]
fn test_mono_format_detection() {
    let (reader, _d) = open_ape("sine_16m_c2000.ape");
    let acp = audio_params(&reader);
    assert_eq!(acp.channels.as_ref().unwrap().count(), 1);
    assert_eq!(acp.bits_per_sample, Some(16));
}

/// Symphonia normalizes to 32-bit (left-shift); apply the same to the ref.
fn assert_decode_matches_reference(ape_file: &str, ref_file: &str, bps: u16) {
    let (samples, _ch, actual_bps, _sr) = decode_all(ape_file);
    assert_eq!(actual_bps, bps);

    let shift = 32 - bps as u32;
    let reference: Vec<i32> = load_reference_wav(ref_file, bps)
        .iter()
        .map(|&s| s << shift)
        .collect();

    assert_eq!(
        samples.len(),
        reference.len(),
        "sample count mismatch for {ape_file} (got {} vs ref {})",
        samples.len(),
        reference.len()
    );
    for (i, (&got, &exp)) in samples.iter().zip(reference.iter()).enumerate() {
        assert_eq!(got, exp, "sample mismatch at {i} for {ape_file}");
    }
}

#[test]
fn test_decode_sine_16s_c2000() {
    assert_decode_matches_reference("sine_16s_c2000.ape", "sine_16s_c2000.wav", 16);
}
#[test]
fn test_decode_sine_16m_c2000() {
    assert_decode_matches_reference("sine_16m_c2000.ape", "sine_16m_c2000.wav", 16);
}
#[test]
fn test_decode_silence_16s_c2000() {
    assert_decode_matches_reference("silence_16s_c2000.ape", "silence_16s_c2000.wav", 16);
}
#[test]
fn test_decode_noise_16s_c2000() {
    assert_decode_matches_reference("noise_16s_c2000.ape", "noise_16s_c2000.wav", 16);
}
#[test]
fn test_decode_multiframe_16s_c2000() {
    assert_decode_matches_reference("multiframe_16s_c2000.ape", "multiframe_16s_c2000.wav", 16);
}
#[test]
fn test_decode_short_16s_c2000() {
    assert_decode_matches_reference("short_16s_c2000.ape", "short_16s_c2000.wav", 16);
}

#[test]
fn test_decode_compression_levels() {
    for level in &[1000, 2000, 3000, 4000, 5000] {
        assert_decode_matches_reference(
            &format!("sine_16s_c{level}.ape"),
            &format!("sine_16s_c{level}.wav"),
            16,
        );
    }
}

#[test]
fn test_decode_8bit() {
    assert_decode_matches_reference("sine_8s_c2000.ape", "sine_8s_c2000.wav", 8);
}
#[test]
fn test_decode_24bit() {
    assert_decode_matches_reference("sine_24s_c2000.ape", "sine_24s_c2000.wav", 24);
}
#[test]
fn test_decode_32bit() {
    assert_decode_matches_reference("sine_32s_c2000.ape", "sine_32s_c2000.wav", 32);
}

#[test]
fn test_seek_to_start() {
    let (mut reader, mut decoder) = open_ape("multiframe_16s_c2000.ape");

    let packet = reader.next_packet().unwrap().expect("first packet");
    let _ = decoder.decode(&packet).unwrap();

    let seeked = reader
        .seek(
            SeekMode::Accurate,
            SeekTo::Timestamp { ts: Timestamp::new(0), track_id: 0 },
        )
        .unwrap();
    assert_eq!(seeked.actual_ts.get(), 0);

    let packet2 = reader.next_packet().unwrap().expect("packet after seek");
    assert_eq!(packet2.pts.get(), 0);
    let _ = decoder.decode(&packet2).unwrap();
}

// ---------------------------------------------------------------------------
// F1 regression: ApeReader must surface opts.external_data.metadata.
//
// Symphonia 0.6's probe runs the native id3v2/ape metadata readers and queues
// the result into `FormatOptions::external_data.metadata`; FLAC/MP3 consume
// it via `unwrap_or_default()`. The first 0.6 APE port dropped it
// (`MetadataLog::default()`), silently losing ALL .ape tags (title/artist/
// album/ReplayGain) — undetected by the decode-PCM tests, which call
// `try_new` with `FormatOptions::default()` (no external metadata). This test
// injects a known tag the way the probe would and asserts it reaches the
// caller through `ApeReader`.
// ---------------------------------------------------------------------------
#[test]
fn test_external_metadata_is_surfaced() {
    use std::sync::Arc;
    use symphonia_core::meta::{
        MetadataBuilder, MetadataInfo, MetadataLog, StandardTag, Tag, METADATA_ID_NULL,
    };

    let path = fixture_path("sine_16s_c2000.ape");
    let file = File::open(&path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());

    let info = MetadataInfo {
        metadata: METADATA_ID_NULL,
        short_name: "ape",
        long_name: "APEv2 (test-injected)",
    };
    let mut b = MetadataBuilder::new(info);
    b.add_tag(Tag::new_from_parts(
        "Title",
        "Probe Tag",
        Some(StandardTag::TrackTitle(Arc::new("Probe Tag".to_string()))),
    ));
    let mut log = MetadataLog::default();
    log.push(b.build());

    let mut opts = FormatOptions::default();
    opts.external_data.metadata = Some(log);

    let mut reader = ApeReader::try_new(mss, opts).expect("ApeReader::try_new");
    let md = reader.metadata();
    let rev = md
        .current()
        .expect("metadata revision present — F1 regression: external_data.metadata was dropped");
    let titles: Vec<&str> = rev
        .media
        .tags
        .iter()
        .filter_map(|t| match &t.std {
            Some(StandardTag::TrackTitle(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        titles.contains(&"Probe Tag"),
        "ApeReader dropped opts.external_data.metadata (F1 regression); got titles={titles:?}"
    );
}

// ---------------------------------------------------------------------------
// F1 end-to-end (probe path). `test_external_metadata_is_surfaced` proves
// `try_new` *consumes* `external_data.metadata`, but injects it by hand. This
// test exercises the REAL production chain: write an APEv2 tag onto a copy of
// a real .ape, open it via `symphonia::default::get_probe().probe()` (the
// path eb2's DecoderKind uses), and assert the native APEv2 reader's tags
// flow through the probe → ApeReader → caller. Guards the regression class
// the decode-PCM tests + the injection test cannot (probe registration /
// stream-position handoff / metadata-log delivery).
// ---------------------------------------------------------------------------
#[test]
fn test_probe_surfaces_real_ape_tags() {
    use std::io::Write;
    use symphonia::core::formats::probe::Hint;
    use symphonia_core::meta::StandardTag;

    // Copy an untagged fixture and append an APEv2 tag to it.
    let src = fixture_path("sine_16s_c2000.ape");
    let tmp = std::env::temp_dir().join("eb2_ape_tagged_probe_test.ape");
    std::fs::copy(&src, &tmp).unwrap_or_else(|e| panic!("copy fixture: {e}"));

    {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp)
            .unwrap();
        let mut tag = ape_decoder::ApeTag::new();
        tag.set("Title", "Probe Title");
        tag.set("Artist", "Probe Artist");
        tag.set("Album", "Probe Album");
        ape_decoder::write_tag(&mut f, &tag).expect("write APEv2 tag");
        f.flush().unwrap();
    }

    let file = File::open(&tmp).unwrap();
    let mss = MediaSourceStream::new(Box::new(file), MediaSourceStreamOptions::default());
    let mut hint = Hint::new();
    hint.with_extension("ape");

    let mut reader = symphonia::default::get_probe()
        .probe(
            &hint,
            mss,
            FormatOptions::default(),
            symphonia_core::meta::MetadataOptions::default(),
        )
        .expect("probe should construct an ApeReader for a MAC  stream");

    // The native APEv2 reader must have run and its tags reached the reader.
    let md = reader.metadata();
    let rev = md
        .current()
        .expect("F1 e2e regression: no metadata surfaced through the probe path");

    let mut title = None;
    let mut artist = None;
    let mut album = None;
    for tag in &rev.media.tags {
        match &tag.std {
            Some(StandardTag::TrackTitle(s)) => title = Some(s.as_str().to_string()),
            Some(StandardTag::Artist(s)) => artist = Some(s.as_str().to_string()),
            Some(StandardTag::Album(s)) => album = Some(s.as_str().to_string()),
            _ => {}
        }
    }

    assert_eq!(title.as_deref(), Some("Probe Title"), "title via probe path");
    assert_eq!(artist.as_deref(), Some("Probe Artist"), "artist via probe path");
    assert_eq!(album.as_deref(), Some("Probe Album"), "album via probe path");

    let _ = std::fs::remove_file(&tmp);
}
