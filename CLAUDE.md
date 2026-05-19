# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Local Patches (OMBS-IO fork — branch `ape-06`)

**This is the OMBS-IO fork of Symphonia, vendored by the eb2 / Echobox
audio player as a git submodule.** `ape-06` = upstream Symphonia
**v0.6.0** (`980bf58`) **plus one local patch set**: a re-created
`symphonia-bundle-ape` (Monkey's Audio).

### Why the patch exists

Upstream 0.6.0 (the audio-primitive rewrite: `ProbeableFormat` +
`Scoreable` registration, `AudioDecoder`/`GenericAudioBufferRef`,
`Track`-owned timing, typed `StandardTag`) does **not** carry the APE
bundle that existed under the 0.5.x API. eb2 needs lossless Monkey's
Audio, so the 0.5.5 `symphonia-bundle-ape` was **ported to the 0.6
API** on this branch (the `ape-decoder` DSP itself is unchanged —
only the Symphonia integration layer).

### What changed (vs upstream v0.6.0)

- **`symphonia-bundle-ape`** re-created against 0.6: `QueryDescriptor`
  → `ProbeableFormat` + `Scoreable` (FLAC-bundle pattern);
  `Decoder`→`AudioDecoder`, `AudioBufferRef`→`GenericAudioBufferRef`,
  `next_packet`→`Result<Option<Packet>>`, `CodecParameters`→
  `AudioCodecParameters`, timing→`Track`; `register_format::<ApeReader>`.
- **F1 (critical)** — `ApeReader::try_new` now consumes
  `opts.external_data.metadata` (identical to the FLAC/MP3 bundles) so
  probe-read **APEv2 + ID3v2 tags reach the caller**. The original
  0.6 port dropped it → *all* `.ape` tags were lost vs 0.5.5.
  Guarded by `test_probe_surfaces_real_ape_tags`.
- **F5** — `ApeDecoder` output-buffer capacity guard.
- Crate metadata bumped to 0.6.0 / edition 2024 / MSRV 1.85;
  registration wired into `symphonia/src/lib.rs`.

### Verification

`cargo test -p symphonia-bundle-ape` — **13/13 reference-vector tests
byte-exact**. eb2 additionally guards the full decode path with its
`decode_parity` harness (golden blessed on 0.5.5; APE byte-identical).

### Re-deriving on the next upstream Symphonia bump

1. Branch off the new upstream tag.
2. Re-apply the `symphonia-bundle-ape` port using
   **`PORT_NOTES_0p6.md`** (in this repo — the exact old→new API
   cheat-sheet) as the guide; keep the F1 `external_data.metadata`
   consumption and the F5 guard.
3. `cargo test -p symphonia-bundle-ape` (reference vectors) **and**
   the eb2 `rust_core` `cargo test --test decode_parity` must stay
   byte-exact.
4. Bump the eb2 `vendor/symphonia` gitlink **only after pushing** the
   new branch to `OMBS-IO/Symphonia` — a gitlink to an unpushed commit
   dangles on a fresh clone.

Full migration history + audit trail: eb2
`docs/phases/PHASE_65_SYMPHONIA_0_6_UPGRADE.md`.

## Build Commands

```bash
# Build (default features)
cargo build

# Build (all features, excluding symphonia-play which has system deps)
cargo build --all --all-features --exclude symphonia-play

# Build a specific crate
cargo build -p symphonia-codec-aac
```

## Test Commands

```bash
# Run all tests (default features)
cargo test --all --exclude symphonia-play

# Run all tests (all features)
cargo test --all --all-features --exclude symphonia-play

# Run tests for a specific crate
cargo test -p symphonia-core

# Run a specific test
cargo test -p symphonia-codec-aac -- invalid_channels_aac
```

## Formatting and Linting

```bash
# Format (requires nightly toolchain)
cargo +nightly fmt --all

# Check formatting
cargo +nightly fmt --all -- --check

# Clippy (default features)
cargo clippy --all -- -D warnings

# Clippy (all features)
cargo clippy --all --all-features --exclude symphonia-play -- -D warnings
```

## Architecture

Symphonia is a pure Rust audio decoding and media demuxing library. This
fork is on **v0.6.0** (MSRV **1.85**, edition **2024**). Note: 0.6 is the
audio-primitive rewrite — `ProbeableFormat`/`Scoreable` registration,
`AudioDecoder` + `GenericAudioBufferRef` (not the 0.5.x `Decoder`/
`AudioBufferRef`), `Probe::probe` (no `ProbeResult`), `Track`-owned timing
(`num_frames`/`time_base`/`duration`), and typed `StandardTag` (not
`StandardTagKey`). See `PORT_NOTES_0p6.md` for the full 0.5→0.6 API map.

### Core Data Flow

```
MediaSource (file/stream)
  → MediaSourceStream (buffered I/O)
  → Probe (auto-detect format)
  → FormatReader (demux container → Packets)
  → Decoder (decode Packet → AudioBuffer<S>)
```

### Crate Organization

- **symphonia-core**: Foundation. Defines all core traits (`FormatReader`, `Decoder`, `MediaSource`), types (`AudioBuffer`, `Packet`, `CodecParameters`), error handling, and registries (`CodecRegistry`, `Probe`).
- **symphonia**: Facade crate. Re-exports all codec/format implementations and provides `default::get_codecs()` / `default::get_probe()` via `lazy_static` singletons.
- **symphonia-format-\***: Format readers (demuxers) implementing `FormatReader` — WAV, OGG, MKV/WebM, ISO/MP4, RIFF, CAF.
- **symphonia-codec-\***: Decoders implementing `Decoder` — AAC, ADPCM, ALAC, Opus, PCM, Vorbis, WavPack.
- **symphonia-bundle-\***: Combined format reader + decoder for APE, FLAC, and MP3.
- **symphonia-metadata**: Metadata readers (ID3v1/v2, Vorbis comments, ISO/MP4, RIFF).
- **symphonia-utils-xiph**: Shared utilities for Xiph formats (OGG, FLAC, Vorbis, Opus).
- **symphonia-play / symphonia-check**: Binary utilities (player and cross-decoder validation tool).

### Feature Flags

Default features: `adpcm`, `flac`, `mkv`, `ogg`, `pcm`, `vorbis`, `wav`. Convenience groups: `all-codecs`, `all-formats`, `all`. SIMD: `opt-simd-sse`, `opt-simd-avx`, `opt-simd-neon`, `opt-simd` (all).

## Project Conventions

- **100% safe Rust**: All library crates use `#![forbid(unsafe_code)]`.
- **No panics on untrusted data**: All input must be validated. Never panic or consume unbounded resources.
- **Error handling**: Use `symphonia_core::errors::Result<T>` with convenience constructors `decode_error()`, `seek_error()`, `unsupported_error()`, `limit_error()`, `reset_error()`.
- **Nightly rustfmt required**: `rustfmt.toml` uses unstable features (`control_brace_style = "ClosingNextLine"`). Max line width is 100.
- **Clippy allowed lints** (see `clippy.toml`): `manual_range_contains` (spec clarity), `comparison_chain` (perf), `excessive_precision` (spec constants), `identity_op` (unrolled expressions).
- **Reference specifications**: Comment code with references to standards (RFC, ITU, ISO section numbers).
- **Commit style**: `component: Description of change.` (e.g., `isomp4: Fix duration calculation.`).
- **symphonia-play excluded from CI checks/tests** due to system audio dependencies.
