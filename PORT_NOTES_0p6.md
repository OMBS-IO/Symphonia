# Symphonia 0.6.0 port notes — eb2 cheat-sheet (Phase 65 / Phase 1)

Concrete old→new mappings verified against the v0.6.0 source in this worktree
(`/home/johns/repos/ape/Symphonia-06`, tag v0.6.0 = 980bf583). No "TBD".

## Entry points (confirmed: `symphonia::default::{get_probe,get_codecs}` SURVIVE)

| 0.5.5 | 0.6.0 |
|---|---|
| `get_probe().format(&hint, mss, &FormatOptions, &MetadataOptions) -> Result<ProbeResult{format, metadata}>` | `get_probe().probe<'s>(hint:&Hint, mss:MediaSourceStream<'s>, fmt_opts:FormatOptions, meta_opts:MetadataOptions) -> Result<Box<dyn FormatReader+'s>>` — **by-value** opts; **no `ProbeResult`**; metadata via `reader.metadata()` |
| `get_codecs().make(&codec_params, &DecoderOptions) -> Box<dyn Decoder>` | `get_codecs().make_audio_decoder(params, &AudioDecoderOptions) -> Box<dyn AudioDecoder>` (`registry.rs:330`); register via `register_audio_decoder::<C>()` / `_at_tier` |
| `probed.metadata` / `format.metadata()` (`MetadataQueue`) | `format.metadata() -> Metadata<'_>`; revisions split into `per_track` + `media` (`MetadataContainer`) |

`MediaSourceStream`/`MediaSource` now carry `<'s>`. `Box<dyn FormatReader+'s>`.

## FormatReader trait (0.6, `formats/mod.rs:551`)

Required: `format_info(&self)->&FormatInfo`, `metadata(&mut self)->Metadata<'_>`,
`seek(&mut self,SeekMode,SeekTo)->Result<SeekedTo>`, `tracks(&self)->&[Track]`,
`next_packet(&mut self)->Result<Option<Packet>>` (**EOF = `Ok(None)`**).
Default-provided: `attachments()->&[Attachment]`, `chapters()->Option<&ChapterGroup>`,
`default_track(&self,TrackType)->Option<&Track>`. **No `try_new`/`cues()`/`into_inner()`.**

## Probe registration (replaces `QueryDescriptor`)

- `trait Scoreable { fn score(src: ScopedStream<&mut MediaSourceStream<'_>>) -> Result<Score>; }`
- `trait ProbeableFormat<'s>: FormatReader + Scoreable { fn try_probe_new(mss, fmt_opts, meta_opts) -> Result<Box<dyn FormatReader+'s>>; fn query_descriptor() -> ... }`
- Register: `probe.register_format::<ApeReader<'_>>()` (standard tier) — mirrors
  `register_enabled_formats` in `symphonia/src/lib.rs:262`.

## AudioDecoder trait (0.6, `codecs/audio.rs:251`)

`trait AudioDecoder: Send+Sync`: `reset(&mut self)`,
`codec_params(&self)->&AudioCodecParameters`,
`decode(&mut self,&Packet)->Result<GenericAudioBufferRef<'_>>` (default → calls
`decode_ref`), **must impl** `decode_ref(&mut self,&PacketRef<'_>)->Result<GenericAudioBufferRef<'_>>`,
`finalize()->FinalizeResult`, `last_decoded()->GenericAudioBufferRef<'_>`.
Construction via a `RegisterableAudioDecoder` `try_new`/registry, not a bare trait `try_new`.

## Audio buffer (the realtime rewrite — rust_core Phase 5)

- `Decoder`→`AudioDecoder`; `AudioBufferRef`→`GenericAudioBufferRef` (NOT COW);
  `Signal`/`SignalSpec`→`Audio`/`AudioMut`/`AudioSpec`; `Channels` enum;
  `Layout` removed (`audio::layouts`).
- `SampleBuffer`/`RawSampleBuffer`/`make_equivalent()`/`convert()` REMOVED.
  **The entire ~100-line `convert_to_interleaved_f32` match (S16/S32/F32/F64 +
  make_equivalent/convert fallback) collapses to ONE call:**
  ```rust
  // decoder.decode(&packet) -> Result<GenericAudioBufferRef<'_>>
  let decoded = decoder.decode(&packet)?;
  decoded.copy_to_vec_interleaved::<f32>(&mut out_vec);   // audio/mod.rs:285
  // (or copy_bytes_to_vec_interleaved_as::<f32> for a byte buffer)
  ```
  Decode loop (symphonia-play/src/main.rs:287):
  `while let Some(packet) = reader.next_packet()? { … decoder.decode(&packet) … }`.
  Sample-format conversion + channel interleave is handled internally → the
  output contract (interleaved f32 [-1,1]) is preserved by construction; the
  Phase-0 parity harness confirms byte-equality. Mono→stereo upmix + the
  multichannel downmix stay in eb2 (post-copy, unchanged).

## Track / codec params / packet

- `Track::codec_params: Option<AudioCodecParameters>` (was `CodecParameters`).
- Timing (`time_base`,`n_frames`,`start_ts`,`padding`,`delay`) moved
  CodecParameters→`Track`; new `Track::duration` (use for `duration_ms`).
- `Packet`: public fields, `ts`→`pts`/`dts` (`Timestamp`), `dur`→`Duration`
  newtypes; build via `Packet::new`/`PacketBuilder`. `PacketRef` zero-copy.
- `CODEC_TYPE_*` consts → typed `AudioCodecId` (`codecs::audio::well_known`).
- Metadata: `StandardTagKey` removed → `Tag` = `RawTag` + `Option<StandardTag>`
  (typed). `Visual.media_type: Option<String>`, `bits_per_pixel` removed.
- `errors::Error` likely `#[non_exhaustive]` → catch-all arm required.

## Phase 2 concrete skeleton (verified 0.6 signatures — write against these)

`symphonia-bundle-ape` recreated mirroring 0.6 `symphonia-bundle-flac`.
Imports: `symphonia_core::codecs::CodecParameters`,
`symphonia_core::codecs::audio::{AudioCodecParameters, well_known::*}`,
`symphonia_core::codecs::registry::{RegisterableAudioDecoder, SupportedAudioCodec}`,
`symphonia_core::formats::prelude::*`,
`symphonia_core::formats::probe::{ProbeFormatData, ProbeableFormat, Score, Scoreable}`,
`symphonia_core::audio::{AudioBuffer, AudioMut, AudioSpec, Channels,
GenericAudioBufferRef, AsGenericAudioBufferRef}`, `symphonia_core::support_format`,
`symphonia_core::support_audio_codec`, `symphonia_core::common::FourCc`.

**Custom IDs (no upstream APE):**
- `const CODEC_ID_APE: AudioCodecId = AudioCodecId::new(0x1001);` (0x100–0x1xx
  are PCM; pick a clearly-free high value; verify no collision in
  `codecs/audio.rs` well_known list).
- `const APE_FORMAT_INFO: FormatInfo = FormatInfo { format:
  FormatId::new(FourCc::new(*b"APE ")), short_name:"ape",
  long_name:"Monkey's Audio" };`

**Demuxer (`ApeReader<'s>`):** struct fields like FlacReader (reader:
`MediaSourceStream<'s>`, `media_info: MediaInfo`, `tracks: Vec<Track>`,
`attachments: Vec<Attachment>`, `chapters: Option<ChapterGroup>`, `metadata:
MetadataLog`, `file_info`, `current_frame`).
- `impl<'s> ApeReader<'s> { pub fn try_new(mss: MediaSourceStream<'s>, opts:
  FormatOptions) -> Result<Self> }` — port old `try_new` body; build params via
  `AudioCodecParameters::new(); cp.for_codec(CODEC_ID_APE)
  .with_sample_rate(..).with_bits_per_sample(..).with_channels(..)
  .with_max_frames_per_packet(..).with_extra_data(build_extra_data(..));`
  then `let mut track = Track::new(0);
  track.with_codec_params(CodecParameters::Audio(cp));
  track.with_num_frames(total).with_duration(Duration::from(total));`
  (timebase auto-set 1/sr). `with_time_base`/`with_n_frames`/
  `with_packet_data_integrity` are GONE from codec params (moved to Track).
- `impl Scoreable for ApeReader<'_> { fn score(_: ScopedStream<&mut
  MediaSourceStream<'_>>) -> Result<Score> { Ok(Score::Supported(255)) } }`
- `impl ProbeableFormat<'_> for ApeReader<'_> { fn try_probe_new(mss, opts)
  -> Result<Box<dyn FormatReader+'_>> { Ok(Box::new(ApeReader::try_new(mss,
  opts)?)) } fn probe_data() -> &'static [ProbeFormatData] {
  &[support_format!(APE_FORMAT_INFO, &["ape"], &["audio/x-ape","audio/ape"],
  &[b"MAC "])] } }`
- `impl FormatReader for ApeReader<'_>`: `format_info()->&APE_FORMAT_INFO`,
  `media_info()->&self.media_info`, `attachments()->&self.attachments`,
  `chapters()->self.chapters.as_ref()`, `metadata()->self.metadata.metadata()`,
  `tracks()->&self.tracks`, `seek(..)` (port; `SeekTo::Timestamp` — renamed
  from `TimeStamp`; use `track.time_base`), **`next_packet(&mut self) ->
  Result<Option<Packet>>`** (EOF → `Ok(None)` not `UnexpectedEof`; build
  packet via the 0.6 `Packet` ctor in `symphonia-core/src/packet.rs` — read it;
  `pts`/`dur` are `Timestamp::new`/`Duration::new` newtypes),
  `into_inner<'s>(self: Box<Self>) -> MediaSourceStream<'s> where Self:'s`.
  No `cues()`/`try_new`(trait).
- Metadata: keep the hand-rolled `APE_TAG_MAP` + `ape_decoder::read_tag/
  read_id3v2` for parity, but adapt `Tag` construction to the 0.6 meta API
  (read `symphonia-core/src/meta.rs` — `MetadataBuilder`/`Tag`/`RawTag`/
  `StandardTag`; `Tag::new(std_key, key, Value)` is gone → use the 0.6
  builder; map `APE_TAG_MAP` targets to `StandardTag` typed variants). Native
  `symphonia_metadata::ape` delegation = optional follow-up (parity-first).

**Decoder (`ApeDecoder`, split to `decoder.rs` like flac):**
- `pub fn try_new(params: &AudioCodecParameters, _opts: &AudioDecoderOptions)
  -> Result<Self>` — port old body; `params.codec` is `AudioCodecId` (cmp to
  `CODEC_ID_APE`); `AudioSpec::new(sample_rate, channels)` (was `SignalSpec`);
  `AudioBuffer::new(spec, max_frames)` (arg order swapped vs 0.5).
- `impl AudioDecoder for ApeDecoder`: `codec_info()->&Self::supported_codecs()
  [0].info`, `reset()` (no-op), `codec_params()->&self.params`,
  **`decode_ref(&mut self, packet: &PacketRef<'_>) ->
  Result<GenericAudioBufferRef<'_>>`** (NOT `decode(&Packet)` — that's the
  provided default; impl `decode_ref`; `self.buf.as_generic_audio_buffer_ref()`),
  `finalize()->Default`, `last_decoded()->self.buf.as_generic_audio_buffer_ref()`.
  Port `decode_inner`: 0.6 `AudioBuffer<i32>` write API — verify
  `render_reserved`/`chan_mut`/`transform` still exist (read
  `symphonia-core/src/audio/mod.rs`); `packet.dur` is `Duration` newtype
  (use `.get()`/`u64::from`).
- `impl RegisterableAudioDecoder for ApeDecoder { fn try_registry_new(params,
  opts) -> Result<Box<dyn AudioDecoder>> { Ok(Box::new(ApeDecoder::try_new(
  params,opts)?)) } fn supported_codecs() -> &'static [SupportedAudioCodec] {
  &[support_audio_codec!(CODEC_ID_APE,"ape","Monkey's Audio (APE)")] } }`

**Wiring:** workspace `Cargo.toml` member `symphonia-bundle-ape`;
`symphonia/Cargo.toml` `ape = ["dep:symphonia-bundle-ape"]` + optional dep
(version 0.6.0, path); `symphonia/src/lib.rs` — in `register_enabled_codecs`
add `#[cfg(feature="ape")] registry.register_audio_decoder::<codecs::
ApeDecoder>();` and `register_enabled_formats` add `#[cfg(feature="ape")]
probe.register_format::<formats::ApeReader<'_>>();`; add re-exports in
`default::{codecs,formats}` like flac. Bump all touched crate Cargo.toml
`version=0.6.0`, workspace `edition=2024`, `rust-version=1.85`. `ape-decoder`
path dep `../../decoder` unchanged (resolves to `/home/johns/repos/ape/decoder`
from the worktree too).

**Build/iterate:** `cd /home/johns/repos/ape/Symphonia-06 && cargo build -p
symphonia-bundle-ape --features <…>` then `-p symphonia --features ape,flac,
mp3,…`; let the compiler surface remaining exact-API gaps; `cargo test -p
symphonia-bundle-ape` (port `tests/decode.rs`); standalone APE→PCM vs a
0.5.5-decoded reference (≤1 ULP).

## APE bundle specifics (Phase 2)

- 0.6 ships `symphonia_metadata::ape::ApeReader` (APEv2 **tag** reader,
  feature `ape`) — our bundle's hand-rolled APEv2 tag emission should delegate
  to it for parity + simplicity (it is a METADATA reader; distinct from our
  Monkey's-Audio **format/codec**). Avoid name confusion: keep our type in the
  `symphonia_bundle_ape` namespace (consider `MonkeysAudioReader`/`-Decoder`).
- Port `ApeReader`→`ApeReader<'s>: FormatReader + ProbeableFormat<'s> +
  Scoreable`; `ApeDecoder`→`AudioDecoder` (impl `decode_ref`). External
  `ape-decoder` crate (pure DSP) unchanged. Mirror 0.6
  `symphonia-bundle-flac` exactly.

## Feature map (fork `symphonia/Cargo.toml` ↔ rust_core)

0.6 decoders are per-crate: `symphonia_codec_{aac,alac,pcm,vorbis,adpcm}`,
`symphonia_bundle_flac`, `symphonia_bundle_mp3` (`MpaDecoder`/`MpaReader`,
`Mp3Decoder`/`Mp3Reader` deprecated aliases). Format readers:
`AdtsReader,CafReader,IsoMp4Reader<'_>,FlacReader,MpaReader<'_>,AiffReader,
WavReader,OggReader,MkvReader`. Metadata feature flags: `all-meta` (default),
`ape`,`id3v1`,`id3v2`. rust_core feature list (`mp3,wav,pcm,flac,alac,isomp4,
aac,aiff,ogg,vorbis,ape`) maps 1:1 except verify `ape` (our fork feature) +
ensure `all-meta`/`id3v2` on for tag parity. **G7:** crate is still
`symphonia_bundle_mp3` (ring_logger target ok) but verify the `::layer3`
submodule path still exists post-`MpaDecoder` reorg.
