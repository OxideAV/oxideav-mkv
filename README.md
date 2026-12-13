# oxideav-mkv

[![CI](https://github.com/OxideAV/oxideav-mkv/actions/workflows/ci.yml/badge.svg)](https://github.com/OxideAV/oxideav-mkv/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/oxideav-mkv.svg)](https://crates.io/crates/oxideav-mkv) [![docs.rs](https://docs.rs/oxideav-mkv/badge.svg)](https://docs.rs/oxideav-mkv) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Pure-Rust **Matroska (MKV)** and **WebM** container — demuxer + muxer
built on the EBML primitives from RFC 8794. Zero C dependencies.

Part of the [oxideav](https://github.com/OxideAV/oxideav-workspace)
framework but usable standalone.

[Engineering notes](ENGINEERING.md) cover Matroska and WebM features, codec mappings, seeking, live streams and throughput.

## Installation

```toml
[dependencies]
oxideav-core = "0.1"
oxideav-mkv = "0.0.12"
```

## Quick use

Register both containers (`"matroska"` and `"webm"`) and let the probe
pick which DocType the file carries:

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use oxideav_core::RuntimeContext;

    let mut ctx = RuntimeContext::new();
    oxideav_mkv::register(&mut ctx);

    let mut input: Box<dyn oxideav_core::ReadSeek> = Box::new(
        std::fs::File::open("movie.mkv")?,
    );
    let format = ctx.containers.probe_input(input.as_mut(), Some("mkv"))?; // "matroska" or "webm"
    let mut dmx = ctx.containers.open_demuxer(&format, input, &ctx.codecs)?;
    for s in dmx.streams() {
        println!("track {}: {}", s.index, s.params.codec_id.as_str());
    }
    loop {
        match dmx.next_packet() {
            Ok(p) => { /* feed p into a decoder from ctx.codecs */ let _ = p; }
            Err(oxideav_core::Error::Eof) => break,
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}
```

The demuxer returns raw `Packet` bytes — pair it with a decoder crate
(e.g. [`oxideav-opus`](https://crates.io/crates/oxideav-opus),
[`oxideav-flac`](https://crates.io/crates/oxideav-flac),
[`oxideav-vp9`](https://crates.io/crates/oxideav-vp9)) registered into
the same `RuntimeContext`, or call `oxideav_meta::register_all(&mut ctx)`
to register every codec the build enables.

## Limitations

- Concatenated Segments are read forward only: `seek_to`, the Cues /
  SeekHead audits and `scan_for_cues` address the first Segment, and the
  per-track typed accessors (`track_audio`, `video_colour`, ...) keep
  describing the first Segment's `Tracks`. A chained Segment's `Tags`,
  `Chapters` and `Attachments` are not surfaced (RFC 9559 §23.2 bars the
  latter two from continuous Segments), and a `ContentEncodings` chain
  that differs from the first Segment's is not re-derived.

- CRC-32 validation covers Top-Level master elements parsed up front and
  every `Cluster` the demuxer opens through `next_packet` / `seek_to`; a
  `Cues` element found after the final Cluster (through its SeekHead entry
  or the opt-in `scan_for_cues()` hunt) is checksummed too — a leading
  `CRC-32` child on it validates and surfaces through `crc_status()`
  exactly the same way the up-front masters do. A `Cluster` declared with the unknown-size
  VINT still produces no status (RFC 8794 §11.3.1 needs a bounded body).
  The muxer writes a leading `CRC-32` child on every Top-Level master it
  buffers end-to-end before flushing — `Info`, `Tracks`, `Cues`, plus
  `Chapters` and `Attachments` when those are queued. `SeekHead` and
  `Cluster` are deliberately not CRC'd on the mux side: the `SeekHead`
  Cues entry is patched in `write_trailer` (which would invalidate any
  CRC computed up front), and a `Cluster` body goes to the sink as it
  is written, before a leading `CRC-32` could be known.
- The reclaimed content-signing quartet (RFC 9559 Appendix A.33..A.36 —
  `ContentSignature` `0x47E3`, `ContentSigKeyID` `0x47E4`, `ContentSigAlgo`
  `0x47E5`, `ContentSigHashAlgo` `0x47E6`) is now decoded and written on both
  sides (see [`ContentEncodings` in the demuxer notes](ENGINEERING.md#demuxer-demuxopen)). The container surfaces and
  round-trips the four values verbatim; it never computes or verifies a
  signature (out of container scope).
- `TrackOperation` is decoded, written, and now *applied* (RFC 9559
  §18.8): `MkvDemuxer::set_apply_track_operations(true)` synthesises the
  virtual track's packet stream from its source tracks — both
  `TrackCombinePlanes` (stereo 3D, per-packet plane roles) and
  `TrackJoinBlocks` (block joining) — with virtual-track seek via the
  §18.8 Cues union and a mux→demux re-apply round trip pinned in CI.
  The remaining boundary is deliberate: combining the decoded *pictures*
  of the planes into one 3D frame is a compositor/decoder concern (§18.8
  makes the virtual track's codec ID meaningless — each sub track
  decodes with its own decoder), so the container assembles the packet
  stream, never the pixels. Application is a typed-surface feature
  (`open_typed` / `open_resilient_typed`); the boxed trait `open` keeps
  the default off behaviour.
- `ContentEncodings` is decoded and surfaced (compression / encryption
  headers). The demuxer *undoes* a Block-scoped Header-Stripping chain
  (algo 3) on read — packets carry the original frame bytes — but the
  generic compression algorithms (zlib / bzlib / lzo1x) and encryption are
  not reversed: for those a caller that wants raw codec bytes must apply the
  reported encoding chain itself. zlib/bzlib/lzo1x decompression and
  decryption are out of container scope. The mux side now *writes* the
  `ContentEncodings` master (`MkvMuxer::set_track_content_encodings`, see
  the Muxer section) — it carries the declared chain but does not itself
  compress or encrypt the frame bytes; the caller supplies already-encoded
  payloads.
- `Video` sub-element coverage is now complete on the demux side:
  `PixelWidth` / `PixelHeight` (§5.1.4.1.28.6 / §5.1.4.1.28.7) feed the
  `StreamInfo` dimensions; `FlagInterlaced` / `FieldOrder`
  (§5.1.4.1.28.1 / §5.1.4.1.28.2) surface through `video_interlacing`;
  the `PixelCrop{Top,Bottom,Left,Right}` + `DisplayWidth` /
  `DisplayHeight` / `DisplayUnit` quartet
  (§5.1.4.1.28.8..§5.1.4.1.28.14) surfaces through `video_geometry`;
  the full `Colour` master (§5.1.4.1.28.16) — including HDR metadata
  (`MaxCLL` / `MaxFALL` / `MasteringMetadata`) — surfaces through
  `video_colour`; `StereoMode` (§5.1.4.1.28.3) surfaces through
  `video_stereo_mode` and the legacy `OldStereoMode` (§5.1.4.1.28.5, id
  `0x53B9`) through `video_old_stereo_mode`; the `Projection` master
  (§5.1.4.1.28.41) —
  including `ProjectionType`, the verbatim ISOBMFF-mirrored
  `ProjectionPrivate` payload, and the yaw / pitch / roll pose triple —
  surfaces through `video_projection`; `AlphaMode` (§5.1.4.1.28.4)
  surfaces through `video_alpha_mode`; the reclaimed Appendix-A
  `AspectRatioType` element surfaces through
  `video_aspect_ratio_type`; and `UncompressedFourCC`
  (§5.1.4.1.28.15) surfaces through `video_uncompressed_fourcc`. On the
  mux side, `PixelWidth` / `PixelHeight`, the `FlagInterlaced` /
  `FieldOrder` pair (`MkvMuxer::set_video_interlacing`,
  §5.1.4.1.28.1 + §5.1.4.1.28.2), the `StereoMode` / `AlphaMode`
  pair (`MkvMuxer::set_video_stereo_mode` /
  `MkvMuxer::set_video_alpha_mode`, §5.1.4.1.28.3 + §5.1.4.1.28.4),
  the `PixelCrop{Top,Bottom,Left,Right}` + `DisplayWidth` /
  `DisplayHeight` / `DisplayUnit` quartet
  (`MkvMuxer::set_video_geometry`, §5.1.4.1.28.8..§5.1.4.1.28.14),
  `UncompressedFourCC`
  (`MkvMuxer::set_video_uncompressed_fourcc`, §5.1.4.1.28.15), the
  eleven scalar children of the `Colour` master
  (`MkvMuxer::set_video_colour`, §5.1.4.1.28.16,
  §5.1.4.1.28.17..§5.1.4.1.28.29 — `MatrixCoefficients`,
  `BitsPerChannel`, `ChromaSubsampling{Horz,Vert}`,
  `CbSubsampling{Horz,Vert}`, `ChromaSiting{Horz,Vert}`, `Range`,
  `TransferCharacteristics`, `Primaries`, `MaxCLL`, `MaxFALL`; the
  convenience constructors `MkvVideoColour::bt709()` and
  `MkvVideoColour::bt2020_pq()` cover the SDR HD and HDR10 PQ
  shapes), and the ten chromaticity / luminance children of the
  `Colour > MasteringMetadata` sub-master
  (`MkvVideoColour::mastering_metadata = Some(MkvMasteringMetadata)`,
  §5.1.4.1.28.30..§5.1.4.1.28.40 — `Primary{R,G,B}Chromaticity{X,Y}`,
  `WhitePointChromaticity{X,Y}`, `Luminance{Max,Min}`; the convenience
  constructor `MkvMasteringMetadata::bt2020_d65_hdr10()` covers the
  canonical HDR10 shape), and the `Projection` master
  (`MkvMuxer::set_video_projection`, §5.1.4.1.28.41 — `ProjectionType`,
  the verbatim `ProjectionPrivate` payload, and the yaw / pitch / roll
  pose triple; the convenience constructors
  `MkvProjection::equirectangular()` and `MkvProjection::rotated()` cover
  the 360°-VR and roll-only shapes), and the reclaimed Appendix-A
  `AspectRatioType` element (`MkvMuxer::set_video_aspect_ratio_type`,
  Appendix A.24, id `0x54B3`), and the legacy `OldStereoMode`
  (`MkvMuxer::set_video_old_stereo_mode`, §5.1.4.1.28.5, id `0x53B9`) are
  written. The `Video` sub-element set is now fully symmetric — every
  element the demux side reads, the mux side can write.

## Track records in `CodecParameters::options`

Two keys, both under the `mkv:` prefix, carry track records that have no
field in `CodecParameters`; the demuxer sets them and the muxer reads
them back:

- `mkv:compat_header` — lowercase hex of the Win32 header of a
  compatibility track, without the codec extradata that follows it: the
  40-byte `BITMAPINFOHEADER` of `V_MS/VFW/FOURCC`, or the `WAVEFORMATEX`
  of `A_MS/ACM` (18 bytes, 40 with the EXTENSIBLE extension). The muxer
  writes it back in front of the extradata while it still names the
  track's FourCC / `wFormatTag`, so `nBlockAlign`, `biBitCount`,
  `biSizeImage` and the channel mask survive a copy (a WMA track is
  undecodable without its `nBlockAlign`).
- `mkv:uncompressed_fourcc` — 8 hex digits, the `UncompressedFourCC` of
  a `V_UNCOMPRESSED` track; the muxer writes it when
  `set_video_uncompressed_fourcc` was not called, and refuses a
  `V_UNCOMPRESSED` track that has neither.

## License

MIT - see [LICENSE](LICENSE).
