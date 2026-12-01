# oxideav-mkv

[![CI](https://github.com/OxideAV/oxideav-mkv/actions/workflows/ci.yml/badge.svg)](https://github.com/OxideAV/oxideav-mkv/actions/workflows/ci.yml) [![crates.io](https://img.shields.io/crates/v/oxideav-mkv.svg)](https://crates.io/crates/oxideav-mkv) [![docs.rs](https://docs.rs/oxideav-mkv/badge.svg)](https://docs.rs/oxideav-mkv) [![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

Pure-Rust **Matroska (MKV)** and **WebM** container — demuxer + muxer
built on the EBML primitives from RFC 8794. Zero C dependencies.

Part of the [oxideav](https://github.com/OxideAV/oxideav-workspace)
framework but usable standalone.

## Installation

```toml
[dependencies]
oxideav-core = "0.1"
oxideav-mkv = "0.0"
```

## Quick use

Register both containers (`"matroska"` and `"webm"`) and let the probe
pick which DocType the file carries:

```rust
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
# Ok::<(), Box<dyn std::error::Error>>(())
```

The demuxer returns raw `Packet` bytes — pair it with a decoder crate
(e.g. [`oxideav-opus`](https://crates.io/crates/oxideav-opus),
[`oxideav-flac`](https://crates.io/crates/oxideav-flac),
[`oxideav-vp9`](https://crates.io/crates/oxideav-vp9)) registered into
the same `RuntimeContext`, or call `oxideav_meta::register_all(&mut ctx)`
to register every codec the build enables.

## What's implemented

### Demuxer (`demux::open`)

- EBML header parse, DocType validation (`matroska` / `webm`).
- **Typed EBML header accessor** (RFC 8794 §11.2): `MkvDemuxer::ebml_header()
  -> &EbmlHeader` surfaces the full parsed header — `ebml_version` /
  `ebml_read_version` / `ebml_max_id_length` / `ebml_max_size_length`
  (§11.2.2..§11.2.5, spec defaults `1` / `1` / `4` / `8` materialised when
  absent), `doc_type`,
  `doc_type_version` / `doc_type_read_version` (spec default `1` materialised
  when the element was absent), and every well-formed `DocTypeExtension`
  (§11.2.9..§11.2.11) declaration in document order. Each `DocTypeExtension`
  pairs a per-header-unique `name` (`DocTypeExtensionName`, §11.2.10, length
  `>0`) with a non-zero `version` (`DocTypeExtensionVersion`, §11.2.11) — the
  experimental / out-of-band element-set declarations a reader checks before
  relying on extension elements. A malformed extension missing either
  mandatory child (or carrying an empty name / zero version) is dropped at
  parse time. The common file declares none and surfaces an empty list.
- Segment walk: `Info`, `Tracks`, `Tags`, `Cues`, `Cluster`. Known- and
  unknown-size Segment/Cluster both supported.
- **Seeking, tiered** (`seek_to`, strict and resilient alike; which tier
  landed is readable through `MkvDemuxer::seek_strategy() ->
  Option<SeekStrategy>`). The tiers below are how the index gets the
  reader close; by default `seek_to` then moves on to the requested
  track's last key frame at or before the target (*Seek landing* below;
  `SeekPrecision::Index` stops at the tier's own landing):
  1. `SeekStrategy::Cues` — a `Cues` index stored before the first Cluster
     or reached through a `SeekHead` entry (RFC 9559 §6.4): one jump to the
     `CueClusterPosition` of the last `CuePoint` at or before the target.
  2. `SeekStrategy::Bisection` — no usable `Cues` (`mkvmerge --no-cues`-style
     output, a damaged `Cues` master the resilient open skipped, a lying
     cue): a byte-offset search over the Cluster run. Each probe reads one
     bounded window inside the unexplored byte range, resynchronises on
     the next vetted `Cluster` header in it (header + leading children
     parse, `Timestamp` before the first block, successor is a Top-Level
     element) and reads that Cluster's `Timestamp`. The probe point is
     interpolated from the bracketing Timestamps (the Segment `Duration`
     stands in for the Segment end until a later Cluster is seen), pulled
     back one Cluster length, and handed to plain halving whenever an
     interpolated probe fails to halve the range — so a skewed bitrate or
     a wrong `Duration` costs at most ~2x the bisection bound and never
     moves the landing. Measured on Cues-stripped ffmpeg output: a mean of
     4.6–4.8 byte-range requests per seek (worst 6) on 54- and 540-Cluster
     files, against 11–13 for plain halving and ~500 for a linear walk.
     Lands exactly where a Cues lookup would: the last Cluster at or
     before the target, monotone in the target.
  3. `SeekStrategy::LinearScan` — the bisection premise (ascending Cluster
     `Timestamp`s, a MUST in the WebM guidelines and the assumption behind
     every §25.3 layout) is checked on every probe; a Cluster found out of
     order degrades the seek to the linear Cluster-`Timestamp` walk, which
     assumes nothing about order.
  `open` no longer walks the Cluster run hunting for a `Cues` element that
  is neither front-stored nor SeekHead-reachable (one positioned read per
  Cluster, i.e. one HTTP range request per Cluster over a byte-range
  reader — issue #9); `MkvDemuxer::scan_for_cues()` is the opt-in for
  callers with cheap local I/O who want the index anyway. The RFC 9559
  §23.2 non-seekable signal (unknown-size Segment with neither SeekHead nor
  Cues — the live-stream shape) is honoured by the strict path and
  overridden by the resilient one. `cargo run --example seek_cost
  <file.mkv>` prints the request / read / byte cost of an open and a seek
  sweep as a byte-range transport would bill them.
- Clusters: `SimpleBlock` and `BlockGroup -> Block`, all three lacing
  modes (Xiph, fixed, EBML-signed-delta).
- **Typed `BlockGroup` meta** (`demux::open_typed`):
  `MkvDemuxer::block_group_meta() -> Option<&BlockGroupMeta>` surfaces the
  four `BlockGroup` children the `Packet` type has no slot for —
  `ReferenceBlock` (RFC 9559 §5.1.3.5.5, every value in on-disk order),
  `ReferencePriority` (§5.1.3.5.4, default `0` materialised), `CodecState`
  (§5.1.3.5.6), and `DiscardPadding` (§5.1.3.5.7) — alongside the existing
  `block_additions()` side channel (same read-after-`next_packet` call
  discipline, cleared on seek). The same record also surfaces the reclaimed
  DivX trick-track / old-lacing `BlockGroup` children (RFC 9559 Appendix
  A.3..A.14) for a faithful re-mux: `block_virtual()` (`BlockVirtual`, A.3),
  `reference_virtual()` (`ReferenceVirtual`, A.4), `slices()` (every
  `Slices > TimeSlice` master, A.5..A.11 — each `TimeSlice` folds `LaceNumber` /
  `FrameNumber` / `BlockAdditionID` / `Delay` / `SliceDuration`), and
  `reference_frame()` (`ReferenceFrame`, A.12..A.14 — `ReferenceOffset` +
  `ReferenceTimestamp`). Every reclaimed field is a pure on-disk projection
  (`None`/empty = absent, present `0` = `Some(0)`); none is interpreted by the
  container. The muxer writes them through `BlockGroupOptions`
  (`block_virtual` / `reference_virtual` / `slices` / `reference_frame`), so a
  mux→demux pipeline round-trips every populated child.
- **`SilentTracks`** (RFC 9559 Appendix A.1 / A.2): per-Cluster
  `SilentTrackNumber` lists surface on `ClusterRecord::silent_track_numbers`
  in on-disk order (deprecated element, but read for faithful re-mux).
- **`EncryptedBlock`** (RFC 9559 Appendix A.15, id `0xAF`): the reclaimed
  Cluster-level element whose body is structurally a `SimpleBlock` but with
  its contents Transformed (encrypted and/or signed). Its raw, still-
  Transformed payload surfaces on `ClusterRecord::encrypted_blocks` in
  on-disk order rather than being skipped silently — it yields no `Packet`
  (the track-number header lives inside the Transformed region), so a caller
  that decrypts itself or a re-muxer copying a legacy stream recovers the
  bytes verbatim. The container performs no decryption and exposes no track
  binding.
- Metadata lift: title, muxer, encoder, date (Matroska `DateUTC` ->
  ISO-8601), Tags `SimpleTag` name/value pairs with **target-scope
  resolution** (`Tags.Targets.TagTrackUID` -> `tag:track:N:<name>`,
  `TagChapterUID` -> `tag:chapter:N:<name>`, `TagAttachmentUID` ->
  `tag:attachment:N:<name>`, `TagEditionUID` -> `tag:edition:N:<name>`;
  all-zero UIDs -> bare `<name>` global key; unresolved non-zero UIDs
  are dropped per RFC 9559 §5.1.8.1.1.x "MUST match"), `Chapters`
  (`chapter:N:start_ms` / `:end_ms` / `:title`, ns→ms), and
  `Attachments` (`attachment:N:filename` / `:mime_type` / `:size_bytes`;
  payload is skipped, only the index surfaces).
- **Typed `Tag` accessor**: `demux::open_typed` returns the concrete
  `MkvDemuxer`, whose `.tags() -> &[Tag]` exposes RFC 9559 §5.1.8.1
  fields the flat metadata view drops — `TargetType` /
  `TargetTypeValue` informational hints, multi-UID `Targets` masters
  (one `Tag` can scope to several tracks/chapters at once), per-
  `SimpleTag` `TagLanguage` / `TagLanguageBCP47` / `TagDefault`,
  and binary `TagBinary` payloads (e.g. embedded cover-art bytes). The
  reclaimed `TagDefaultBogus` id (RFC 9559 Appendix A.43, `0x44B4`) — a
  mis-encoded variant some historical Writers emitted — is read as a
  synonym for `TagDefault` so a `SimpleTag` carrying it still surfaces
  its default flag.
  Tags with only dangling non-zero UIDs are filtered out per
  §5.1.8.1.1.3..§5.1.8.1.1.6; mixed Targets keep their resolvable UIDs.
  Nested `SimpleTag`s (§5.1.8.1.2 `recursive: True`) surface through
  `SimpleTag::children` — a hierarchical tag (e.g. a `TITLE` carrying a
  `SORT_WITH` sub-tag, or a name-only parent grouping several `ARTIST`
  leaves) is preserved as a tree rather than being flattened or dropped,
  parsed up to a 16-level depth cap with name-less children dropped per
  the §5.1.8.1.2.1 `minOccurs: 1` rule. The flat `metadata()` view still
  surfaces only top-level descriptors.
- **`Targets::target_level()` typed hierarchy** (RFC 9559 §5.1.8.1.1.1,
  Table 33): `Targets::target_level() -> Option<TargetLevel>` resolves
  the raw `target_type_value` integer into the typed `TargetLevel`
  enum (`Shot=10` / `Subtrack=20` / `Track=30` / `Part=40` /
  `Album=50` / `Edition=60` / `Collection=70`, plus `Other(u64)` for
  values registered under the §27.13 "Matroska Tags Target Types"
  registry after RFC 9559). The enum derives `Ord` in spec-containment
  order so a player can walk the album → track → subtrack hierarchy
  without re-comparing raw integers — the §5.1.8.1.1.1 usage note
  ("Higher values MUST correspond to a logical level that contains
  the lower logical level TargetTypeValue values") falls straight out
  of `Ord`. `Other(_)` sorts after every named level so a future entry
  doesn't break the comparison rule for the named ones. Returns `None`
  when the `TargetTypeValue` element was absent on disk —
  distinguishable from `Some(TargetLevel::Album)` (the spec default
  `50` materialised by a writer). Inverse `TargetLevel::to_raw()`
  round-trips every named variant + the `Other(u64)` forward-compat
  passthrough. Companion `TargetLevel::canonical_label()` returns the
  leftmost / most common Table 33 label for the level (e.g. `ALBUM`
  for value `50`, not the alternate `OPERA` / `CONCERT` / `MOVIE` /
  `EPISODE` labels); the file's own `TargetType` informational string
  stays on the existing `Targets::target_type` field — the typed level
  helper doesn't overwrite it.
- **Typed `TrackAudienceFlags` accessor** (RFC 9559 §5.1.4.1.6..§5.1.4.1.11):
  `MkvDemuxer::track_audience_flags(stream_index) -> Option<&TrackAudienceFlags>`
  (and the per-stream `all_track_audience_flags()` slice) folds the six
  per-`TrackEntry` audience hints — `FlagForced` (id `0x55AA`),
  `FlagHearingImpaired` (id `0x55AB`), `FlagVisualImpaired` (id `0x55AC`),
  `FlagTextDescriptions` (id `0x55AD`), `FlagOriginal` (id `0x55AE`),
  `FlagCommentary` (id `0x55AF`) — into one typed record per stream. Spec
  defaults are materialised asymmetrically: `forced()` returns a bare `bool`
  with the §5.1.4.1.6 default `0` always reflected (a `TrackEntry` with no
  `FlagForced` child decodes `false`); the five `minver: 4` flags carry no
  spec default and surface as `Option<bool>` so callers can distinguish
  "writer was silent" (`None`) from "writer explicitly cleared the flag"
  (`Some(false)`) — the §5.1.4.1.7..§5.1.4.1.11 wording ("Set to 1 *if and
  only if* …") makes that distinction load-bearing. Convenience predicates
  `is_default_presentation()` (no flag is `Some(true)`) and
  `is_accessibility()` (any of `hearing_impaired` / `visual_impaired` /
  `text_descriptions` is `Some(true)`) cover the common filter cases. Every
  track surfaces a record — `FlagForced`'s spec wording "applies only to
  subtitles" does not suppress the surface on audio / video tracks because
  the spec puts the elements on `TrackEntry` itself with `minOccurs: 1` for
  `FlagForced`; the typed surface trusts the caller to apply each flag
  where it makes sense for the track's `TrackType` / `CodecID`.
- **Typed `TrackAudio` accessor** (RFC 9559 §5.1.4.1.29.1..§5.1.4.1.29.4):
  `MkvDemuxer::track_audio(stream_index) -> Option<&TrackAudio>` (and the
  per-stream `all_track_audio()` slice) folds the four `Audio` sub-master
  children — `SamplingFrequency` (id `0xB5`, §5.1.4.1.29.1),
  `OutputSamplingFrequency` (id `0x78B5`, §5.1.4.1.29.2), `Channels`
  (id `0x9F`, §5.1.4.1.29.3), `BitDepth` (id `0x6264`, §5.1.4.1.29.4) —
  into one typed record. Spec defaults are materialised asymmetrically:
  `sampling_frequency()` returns a bare `f64` with the §5.1.4.1.29.1
  default `0x1.f4p+12` = `8000.0` always reflected (an `Audio` master with
  no explicit child still surfaces 8000.0 Hz, never `0.0`); `channels()`
  returns a bare `u64` with the §5.1.4.1.29.3 default `1` (mono) always
  reflected; `output_sampling_frequency()` folds Table 19's derived default
  (= `sampling_frequency()` when the element was absent) but
  `output_sampling_frequency_explicit()` preserves the on-disk presence as
  `Option<f64>` so a re-muxer doesn't materialise an element that wasn't
  in the source. `bit_depth()` stays `Option<u64>` — §5.1.4.1.29.4 defines
  no default, so absence is observable. Convenience predicate `is_sbr()`
  returns `true` exactly when the writer emitted an explicit
  `OutputSamplingFrequency` strictly greater than `SamplingFrequency` (the
  canonical SBR-doubling signal for HE-AAC and similar tracks). Records
  surface only for `TrackEntry`s that carried an `Audio` master at all:
  video / subtitle / button tracks (where the master is `maxOccurs: 1` but
  carries no `minOccurs` at the `TrackEntry` level) return `None`, as does
  a malformed audio track that emitted no `Audio` child — the typed
  surface never synthesises a record from the spec defaults alone.
- **Typed `TrackTiming` accessor** (RFC 9559 §5.1.4.1.13..§5.1.4.1.15):
  `MkvDemuxer::track_timing(stream_index) -> Option<&TrackTiming>` (and the
  per-stream `all_track_timing()` slice) folds the three `TrackEntry`-level
  timing elements — `DefaultDuration` (id `0x23E383`, §5.1.4.1.13),
  `DefaultDecodedFieldDuration` (id `0x234E7A`, §5.1.4.1.14), and
  `TrackTimestampScale` (id `0x23314F`, §5.1.4.1.15) — into one record per
  track. The elements sit directly on `TrackEntry` (no gating master), so
  every valid track surfaces a record; `track_timing` returns `None` only
  for an out-of-range stream index. `default_duration()` is the container's
  nominal nanoseconds-per-frame source — `TrackTiming::nominal_frame_rate()`
  derives fps (`1e9 / ns`), so e.g. a `41708333` ns track yields `~23.976`.
  Both nanosecond durations carry a "not 0" range and no spec default, so
  they stay `Option<u64>` and a spec-illegal explicit `0` is dropped at parse
  time. `track_timestamp_scale()` materialises the §5.1.4.1.15 default `1.0`
  while `track_timestamp_scale_explicit()` preserves the on-disk presence
  (a non-finite / non-positive payload is dropped, since the spec range is
  `> 0x0p+0`). `TrackTiming::is_empty()` reports the all-absent state — a
  track that carried none of the three elements.
- **Typed `TrackIdentity` accessor** (RFC 9559 §5.1.4.1.18 / .19 / .20 / .23 /
  .4 / .5 / .12 / .24): `MkvDemuxer::track_identity(stream_index) ->
  Option<&TrackIdentity>` (and the per-stream `all_track_identity()` slice)
  folds the eight `TrackEntry`-level identity / selection elements — `Name`
  (id `0x536E`, §5.1.4.1.18), `Language` (id `0x22B59C`, §5.1.4.1.19),
  `LanguageBCP47` (id `0x22B59D`, §5.1.4.1.20), `CodecName` (id `0x258688`,
  §5.1.4.1.23), `FlagEnabled` (id `0xB9`, §5.1.4.1.4), `FlagDefault` (id
  `0x88`, §5.1.4.1.5), `FlagLacing` (id `0x9C`, §5.1.4.1.12), and
  `AttachmentLink` (id `0x7446`, §5.1.4.1.24) — into one record per track.
  The elements sit directly on `TrackEntry` (no gating master), so every
  valid track surfaces a record; `track_identity` returns `None` only for an
  out-of-range stream index. The four strings carry no spec default and stay
  `Option` (`name()` / `codec_name()` / `language_matroska()` /
  `language_bcp47()`); `language()` returns the effective language honouring
  the §5.1.4.1.20 precedence (`LanguageBCP47` supersedes `Language` — "any
  Language elements ... MUST be ignored"), and `uses_bcp47()` reports it. The
  three selection flags carry the spec default `1`: `enabled()` / `default()`
  / `lacing_allowed()` materialise it while `*_explicit()` preserve the
  on-disk presence so a re-muxer can distinguish "writer was silent" from
  "writer explicitly cleared the flag". `attachment_link()` surfaces the
  `FileUID` of an attachment the track's codec uses (e.g. a font for an
  ASS/SSA subtitle track), matching an `Attachment::uid` from `attachments()`;
  a spec-illegal `0` (range "not 0") is dropped at parse time, and per
  RFC 9559 errata ID 8615 (the printed `maxOccurs: 1` is bogus) the full
  multi-occurrence list surfaces on `attachment_links()` in on-disk
  order, the singular accessor returning the first.
  `TrackIdentity::is_default()` reports the all-absent state. The effective
  language also lifts onto the flat `StreamInfo` view (BCP-47 preferred).
- **Typed `TrackCodecTiming` accessor** (RFC 9559 §5.1.4.1.25 + §5.1.4.1.26):
  `MkvDemuxer::track_codec_timing(stream_index) -> Option<&TrackCodecTiming>`
  (and the per-stream `all_track_codec_timing()` slice) folds the two
  `TrackEntry`-level codec-timing elements — `CodecDelay` (id `0x56AA`,
  §5.1.4.1.25) and `SeekPreRoll` (id `0x56BB`, §5.1.4.1.26), both nanosecond
  (Matroska Tick) `uinteger`s — into one record per track. The elements sit
  directly on `TrackEntry` (no gating master), so every valid track surfaces a
  record; `track_codec_timing` returns `None` only for an out-of-range stream
  index. `codec_delay()` is the encoder's built-in delay (Opus pre-skip) the
  player MUST subtract from each frame timestamp; `seek_pre_roll()` is the
  audio the decoder MUST decode after a seek before its output is valid (Opus
  convention 80 ms). Unlike the `TrackTiming` durations, both elements carry
  spec default `0` and **no** "not 0" range, so an explicit on-disk `0` is a
  legal value distinct from "absent": the plain accessors materialise the `0`
  default while `codec_delay_explicit()` / `seek_pre_roll_explicit()` preserve
  the on-disk presence (a re-muxer can avoid emitting an element the source
  omitted). `TrackCodecTiming::is_empty()` reports the both-absent state — a
  track that emitted an explicit `0` for either element is *not* empty. The
  mux side is now fully symmetric:
  `MkvMuxer::set_track_codec_timing(stream_index, MkvTrackCodecTiming)` writes
  both elements on **any** track (each `Some(v)` field explicit, each `None`
  off-disk), and an explicit hint overrides the auto-derived Opus values
  (`CodecDelay` = `OpusHead` pre-skip in ns, `SeekPreRoll` = 80 ms) per field —
  so a re-mux preserves a source's `CodecDelay` / `SeekPreRoll` verbatim rather
  than being limited to the Opus recommendation.
- **Typed `TrackTranslate` accessor** (RFC 9559 §5.1.4.1.27):
  `MkvDemuxer::track_translates(stream_index) -> &[TrackTranslate]` (and the
  per-stream `all_track_translates()` slice) returns each
  `Tracks > TrackEntry > TrackTranslate` master the file carries, in on-disk
  order. `TrackTranslate` maps a track to the value a Chapter Codec (DVD-menu,
  Matroska Script) uses to name it, so a file can be remuxed (acquiring new
  `TrackNumber` / `TrackUID` values) without rewriting the opaque chapter-codec
  command data — only the mapping changes. It is the `TrackEntry`-level twin of
  the `Info > ChapterTranslate` (§5.1.2.8) master already surfaced through
  `segment_linking()`, and is unbounded (a single `TrackEntry` may carry
  several). Each record exposes `track_id` (`TrackTranslateTrackID`,
  §5.1.4.1.27.1 — surfaced verbatim, *not* a Matroska `TrackUID`; its format is
  defined by the chapter codec), `codec` (`TrackTranslateCodec`, §5.1.4.1.27.2 —
  same value space as `ChapProcessCodecID`, Table 31: `0` = Matroska Script,
  `1` = DVD-menu), and the unbounded `edition_uids` list
  (`TrackTranslateEditionUID`, §5.1.4.1.27.3 — an empty list means "all
  editions using the codec"). A master missing a mandatory child is surfaced
  verbatim (empty bytes / `0` codec) so callers can inspect a malformed file,
  mirroring the tolerant `ChapterTranslate` parse. Returns an empty slice for a
  track with no `TrackTranslate` child (the common case) or an out-of-range
  `stream_index`.
- **Typed `TrackLegacy` accessor** (RFC 9559 Appendix A.16..A.27 +
  A.28..A.32): `MkvDemuxer::track_legacy(stream_index) ->
  Option<&TrackLegacy>` (and the per-stream `all_track_legacy()` slice)
  folds the reclaimed `TrackEntry`-level legacy elements — the ones the
  RFC 9559 core body no longer documents but whose Element IDs stay
  reserved in the registry, and which historical Writers still emit — into
  one typed record per track. Three families share the record: the
  codec-description metadata (`CodecSettings` A.19 utf-8, `CodecInfoURL`
  A.20 + `CodecDownloadURL` A.21 string lists, `CodecDecodeAll` A.22
  uinteger — `can_decode_damaged()` predicate), the cache / offset hints
  (`MinCache` A.16, `MaxCache` A.17, signed `TrackOffset` A.18 — a
  Matroska-Tick playback-offset the container surfaces but does not apply),
  the reclaimed Video/Audio-master children (`GammaValue` A.25 + `FrameRate`
  A.26 floats nested in `Video`; `ChannelPositions` A.27 binary nested in
  `Audio` — all surfaced verbatim, none applied), the **ordered**
  `TrackOverlay` fallback list (A.23 — "the order of multiple TrackOverlay
  matters", surfaced verbatim so the preference chain is preserved), and
  the DivXTrickTrack Smooth-FF/RW pairing quintet (`TrickTrackUID` A.28,
  `TrickTrackSegmentUID` A.29, `TrickTrackFlag` A.30 — `is_trick_track()`,
  `TrickMasterTrackUID` A.31, `TrickMasterTrackSegmentUID` A.32). None of
  the appendix entries carries a spec default or range, so every field is a
  pure on-disk projection: absence is always observable (`None` / empty
  `Vec`), a present `0` round-trips as `Some(0)` distinct from omission, and
  an off-length SegmentUID binary is preserved verbatim for inspection. The
  accessor returns `None` (never a hollow record) when the `TrackEntry`
  carried none of these — the common case for a modern file — or for an
  out-of-range `stream_index`; `TrackLegacy::is_empty()` reports the
  all-absent state. The container surfaces these for a faithful re-mux and
  never interprets them. The mux side writes the populated fields via
  `MkvMuxer::set_track_legacy` (see the Muxer section) — a mux→demux
  pipeline round-trips every populated field verbatim.
- **Typed per-Cluster `Position` / `PrevSize` records** (RFC 9559
  §5.1.3.2 / §5.1.3.3): `MkvDemuxer::cluster_records() ->
  &[ClusterRecord]` surfaces each Cluster's optional `Position`
  (id `0xA7`, `uinteger`) and `PrevSize` (id `0xAB`, `uinteger`)
  children as they're walked. Records are appended in first-encounter
  order through `next_packet` / `seek_to`, with `body_offset` (the
  absolute file offset of the byte right after the Cluster's id+size
  header) as the dedup key — a back-then-forward seek that revisits
  the same Cluster doesn't push a duplicate row. Both typed fields
  are `Option<u64>`: `None` when the on-disk child was absent (common
  for `PrevSize` on the first Cluster of a Segment, and for both
  fields when a writer omitted them entirely), `Some(v)` when present.
  The `Some(0)` `Position` case is the §5.1.3.2 spec convention for
  live streams (Cluster offset not determined ahead of time) and is
  distinct from `None`. Consumers can verify a recorded `Position`
  matches the actual on-disk offset by subtracting `segment_data_start`
  + the Cluster's header length from `body_offset` (the §16
  Segment-Position definition), build a reverse walker on top of
  `PrevSize` without re-scanning the SeekHead, or detect a live stream
  by seeing `Some(0)` `Position` values. The slice grows incrementally
  as the demuxer walks the Segment — callers wanting the full
  per-Cluster set should drain the file via `next_packet` first.
- **Typed `SeekHead` accessor** (RFC 9559 §5.1.1, including
  §5.1.1.1..§5.1.1.1.2): `MkvDemuxer::seek_entries() -> &[SeekEntry]`
  surfaces the MetaSeek index — the `SeekHead > Seek` rows that point each
  Top-Level Element to its Segment Position — in document order. Besides
  inspection / re-mux, the open path now *navigates* by it (RFC 9559
  §6.3): a SeekHead entry referencing a `Tags` / `Chapters` /
  `Attachments` / `Cues` master stored **after** the Cluster run (the
  common single-pass-mux layout) is followed at open time, so late
  masters surface through their typed accessors, the flat metadata view,
  and the seek index — including on-demand `attachment_data` reads —
  without draining the stream. Trust-but-verify: the target must carry
  exactly the promised element ID with a bounded body inside the
  Segment, the parse lands in temporaries merged only on success (a
  hostile or stale `SeekPosition` can never leave partial state), and
  masters the pre-Cluster walk already parsed are never chased again. A
  leading `CRC-32` on a followed master validates onto `crc_status()`
  like every other Top-Level master. Each `SeekEntry` pairs a `SeekID` (§5.1.1.1.1, the 4-byte binary
  EBML ID of the referenced element) with a `SeekPosition` (§5.1.1.1.2, a
  Segment Position per Section 16 — relative to the first Segment-data
  byte, *not* an absolute file offset). `seek_id() -> Option<u32>` decodes
  the big-endian EBML id for the common case (compare against `ids::CUES`
  / `ids::TRACKS` / …); `seek_id_bytes()` keeps the raw bytes verbatim so
  a `SeekID` referencing an element this build doesn't recognise still
  round-trips through a re-mux. A malformed `Seek` missing its mandatory
  `SeekPosition` (`minOccurs: 1`) is surfaced for inspection with
  `seek_position() == 0` and `has_position() == false` rather than dropped.
  Files using the §6.3 two-`SeekHead` layout (`maxOccurs: 2`, the first
  referencing the second) accumulate both SeekHeads' entries onto the one
  slice in document order. The in-tree muxer's emitted `SeekHead` (Info /
  Tracks / Cues) reads back through this accessor with every
  `SeekPosition + segment_data_start` landing on the matching on-disk
  element header. Returns an empty slice when the file carries no
  `SeekHead` (legal — §6.3 only RECOMMENDS it).
- **Typed `Attachments` accessor** (RFC 9559 §5.1.6):
  `MkvDemuxer::attachments() -> &[Attachment]` returns one
  [`Attachment`] per `AttachedFile` parsed from the Segment, in document
  order. Each entry carries the 1-based `index` (matching the
  `attachment:N:*` flat metadata keys and any `tag:attachment:N:<name>`
  Tag scope), `filename` (`FileName`, §5.1.6.2), `mime_type`
  (`FileMimeType`, §5.1.6.3), `description` (`FileDescription`,
  §5.1.6.1), `uid` (`FileUID`, §5.1.6.5), and the on-disk byte range
  (`data_offset` + `data_size`) of the `FileData` payload. The payload
  bytes are **not** read up front — a multi-megabyte embedded font
  stays on disk until `MkvDemuxer::attachment_data(index)` is called,
  at which point exactly `data_size` bytes are read from `data_offset`
  and returned; the demuxer's reader position is preserved across the
  fetch so calling it between `next_packet` calls is safe. The flat
  `metadata()` view also gains an `attachment:N:description` key when
  the source element was present. Each `Attachment` also surfaces the
  three reclaimed DivX-font children (RFC 9559 Appendix A.40..A.42) —
  `referral` (`FileReferral`, A.40, binary), `used_start_time`
  (`FileUsedStartTime`, A.41) and `used_end_time` (`FileUsedEndTime`,
  A.42) — as `Option`s (`None` = absent; a present empty referral stays
  `Some(vec![])` and a present `0` used-time stays `Some(0)`), read and
  written verbatim by the muxer (`MkvAttachment` carries the same three
  fields) so a mux→demux pipeline round-trips a legacy font attachment.
- **Typed `Chapters` accessor** (RFC 9559 §5.1.7):
  `MkvDemuxer::chapters() -> &[Edition]` exposes the structured chapter
  tree the flat `chapter:N:*` metadata view collapses — every
  `EditionEntry` keeps its `EditionUID`, `EditionFlagDefault` and
  `EditionFlagOrdered` flags; every `ChapterAtom` keeps its
  `ChapterUID`, `ChapterStringUID` (e.g. WebVTT cue id), full-precision
  `ChapterTimeStart` / `ChapterTimeEnd` nanoseconds, `ChapterFlagHidden`,
  `ChapterFlagEnabled` (id `0x4598` — a legacy pre-RFC element the RFC
  9559 registry leaves unassigned; historical default `1` materialised
  as `true`),
  Medium-Linking fields `ChapterSegmentUUID` (raw 16 B) +
  `ChapterSegmentEditionUID` (zero suppressed per spec "range: not 0"),
  `ChapterPhysicalEquiv` (DVD/SIDE physical mapping per §20.4),
  **all** multilingual `ChapterDisplay` rows (each with `ChapString`,
  `ChapLanguage` + `ChapLanguageBCP47`, `ChapCountry`), the `ChapProcess`
  sub-tree (RFC 9559 §5.1.7.1.4.14–19 — `ChapProcessCodecID`,
  `ChapProcessPrivate`, and zero or more `ChapProcessCommand` rows each
  with `ChapProcessTime` + raw `ChapProcessData`; payloads surfaced
  verbatim, never executed), and any nested
  child atoms (the spec marks `ChapterAtom` as recursive). Atoms are
  1-indexed depth-first in document order — the same index the flat
  `chapter:N:*` keys and `TagChapterUID`-resolved tags use, now extended
  to nested chapters. Returns an empty slice when the file has no
  `Chapters` element.
- **Legacy pre-registry elements** (staged `legacy-element-ids.md`
  mapping — three groups Matroska dropped before RFC 9559 without
  registry rows, their IDs formally unassigned in the IANA registry):
  `Edition::hidden` reads the legacy `EditionFlagHidden` (id `0x45BD`,
  historical default `0` materialised); `Chapter::track_uids` reads the
  legacy `ChapterTrack` (id `0x8F`) > `ChapterTrackUID` (id `0x89` —
  the element old schemas spell `ChapterTrackNumber`) list in on-disk
  order with spec-illegal zeros dropped, empty = "all tracks apply";
  and the removed *global* Signature family (`SignatureSlot`
  `0x1B538667` + seven children) is recognised and skipped as
  known-legacy — a strict open steps over it, a resilient open records
  no `DamageEvent` for it, and the resync scanner can re-anchor on its
  four-octet ID. All three groups are read-side only: the muxer never
  emits them (an unassigned ID could collide with a future registry
  assignment).
- **Matroska v5 elements** (staged `post-rfc9559-elements.md` — the six
  elements the CELLAR schema carries with `minver: 5` that no RFC and no
  IANA registry row define; parsed unconditionally per the staged doc's
  "parse all six" posture, mirror-image of the legacy set above):
  - `EditionDisplay` (`0x4520`) + `EditionString` (`0x4521`) +
    `EditionLanguageIETF` (`0x45E4`): edition-level display names — the
    `EditionEntry` analogue of `ChapterDisplay` — surface on
    `Edition::displays` in on-disk order, each pairing one name string
    with its BCP 47 tag list (note the upstream `…IETF` spelling; every
    other BCP 47 element is named `…BCP47`). A master missing its
    mandatory `EditionString` is dropped; a present-but-*empty* string is
    kept (the schema doesn't prohibit it); no `und` fallback is
    synthesised for a language-less entry (none is specified). The full
    list is surfaced — the schema names no selection rule among multiple
    displays, so the caller picks by language.
  - `ChapterSkipType` (`0x4588`): per-atom skip classification on
    `Chapter::skip_type` as `Option<ChapterSkipType>` — the element has
    **no default**, so absence stays observable (`None` carries no
    assertion, distinct from `Some(NoSkipping)`'s positive "do not skip
    this"). The closed 0..=7 enumeration (incl. the post-RFC
    `Intermission = 7` addition) decodes to named variants;
    out-of-enumeration values degrade to `Unknown(v)` ("unrecognised, do
    not skip" — `is_skippable()` never fires for them). The v5
    nested-atom rule (a nested atom MUST NOT repeat its nearest
    ancestor's value) is checked by the schema validator
    (`ChapterSkipTypeNesting`), ancestor-chain-aware and independent of
    on-disk child order. `Edition::skip_type_at(ns)` resolves "the skip
    classification at timestamp T" applying the staged implicit-range
    rule — an end-less governing atom classifies until the *next atom
    carrying a `ChapterSkipType`* (skip-less atoms neither classify nor
    terminate) or EOF, which needs a forward sibling scan rather than an
    interval lookup; the overlap tie-break (latest-starting governing
    atom wins) is documented as this Reader's deterministic choice, not
    spec.
  - `Emphasis` (`0x52F1`): per-`Audio`-master emphasis filter on the
    typed `TrackAudio` record — `emphasis()` returns a bare
    `AudioEmphasis` with the mandatory-but-defaulted `0` materialised
    (RFC 8794 §11.1.5), `emphasis_explicit()` preserves the on-disk
    presence (an explicit `0` is distinct from absence — load-bearing
    for re-mux, since the element carries the CELLAR
    `stream copy keep="1"` marker: dropping it on a stream copy is a
    correctness bug, the stored samples stay emphasised). The
    enumeration is deliberately non-contiguous (0..=5 + 10..=16; 2 is
    `reserved`, 6..=9 and 17+ unassigned) and closed — no registry, no
    FCFS path; `needs_deemphasis()` reports the values whose inverse
    filter the player MUST apply.
  - `TagBlockAddIDValue` (`0x63C7` — the only one of the six that
    genuinely postdates RFC 9559): `Targets::block_add_id_values`
    surfaces the repeatable selector verbatim (default `0` = wildcard;
    empty list ≡ single `0`). It is the only `Targets` child whose scope
    is qualified by a *sibling* child: `Targets::applies_to_block_addition
    (stream_index, mapping_value)` resolves the joint 2×2
    `TagBlockAddIDValue` × `TagTrackUID` matrix (wildcard/wildcard = all
    mappings in the Segment; the both-concrete cell is the v5 MUST-match
    case), and `MkvDemuxer::tags_for_block_addition_mapping` filters the
    tag list through it. A selector of `1` matches nothing (the referent
    `BlockAddIDValue` is ranged `>= 2`) — surfaced, not errored.
- **RFC 9559 errata surfaced** (both `Reported` errata transcribed in the
  staged `post-rfc9559-elements.md` §8): per errata ID 8615 the printed
  `AttachmentLink` `maxOccurs: 1` is bogus, so `TrackIdentity` models the
  element as a list — `attachment_links()` returns every non-zero value
  in on-disk order while the historical singular `attachment_link()`
  keeps returning the first. (Errata ID 8616 — `CueTime` = Cluster
  Timestamp + Block Timestamp, `CodecDelay` / `DiscardPadding` /
  `SeekPreRoll` excluded — matches the arithmetic `seek_to` already
  uses.)
- **Damage-resilient open** (`demux::open_resilient` /
  `demux::open_resilient_typed`): RFC 9559 §26 leaves error handling to
  the Reader ("Matroska Readers decide how to handle the errors whether
  or not they are recoverable in their code"); this Reader recovers where
  the strict `open` fails. A known-size Segment whose declared size runs
  past the input end is clamped (truncated-file recovery); a damaged
  Top-Level master before the first Cluster (`Tags`, `Chapters`, `Cues`,
  ...) is skipped keeping whatever parsed before the error; garbage
  between Top-Level elements is stepped over by scanning for the next
  well-formed 4-byte Top-Level element ID; and a corrupt element inside
  the Cluster stream makes `next_packet` resynchronise on the next
  plausible Cluster — the §5.1.3.2 damaged-stream resynchronisation
  unit — instead of ending the stream (a candidate must header-parse and
  its first child must carry a legal Cluster-child ID per the §5.1.3.1
  usage note; a resync floor guarantees forward progress). A truncated
  final Cluster yields the packets that physically fit, then a clean
  `Error::Eof` — the resilient `next_packet` never surfaces any other
  error class. Every recovery is recorded as a typed `DamageEvent`
  (`DamagedMaster(id)` / `GarbageData` / `ClusterStream` /
  `SegmentTruncated` / `UnrecoverableTail`, each carrying the damage
  offset, resume offset, and bytes skipped) on
  `MkvDemuxer::damage_events()` — empty exactly when the file needed no
  recovery, so strict-minded callers can reject after the fact. The
  strict `open` / `open_typed` behaviour is unchanged byte-for-byte.
- **Cues-less seek**: `seek_to` on a file with no usable `Cues` (absent —
  RFC 9559 §22.1 only RECOMMENDS the element — or damaged and skipped by
  the resilient open) bisects the Cluster run on byte offset (see
  *Seeking, tiered* above) and lands on the last Cluster at or before the
  target; the linear Cluster-`Timestamp` walk (§5.1.3.1) is the fallback
  when a probe finds the run out of ascending order. Unknown-size Clusters
  are stepped over with the same vetted Top-Level scan the resync path
  uses; targets before the first / past the last Cluster snap to the first
  / last Cluster. Strict and resilient demuxers seek alike, with one
  strict refusal kept: an unknown-size Segment with neither SeekHead nor
  Cues — the RFC 9559 §23.2 "neither SeekHead nor Cues at the start SHOULD
  be considered non-seekable" live-stream signal — still returns
  `Error::Unsupported` from a strict demuxer, and `open_resilient` seeks
  it anyway.
- **Cues that LIE — trust-but-verify seek + whole-index audit**: the
  index is pure metadata (every `CueClusterPosition` / `CueTime` /
  `CueRelativePosition` / `CueBlockNumber` claim restates information
  about bytes that exist elsewhere in the Segment — RFC 9559 §5.1.5.1,
  Section 16), so every claim is checkable against the Segment itself.
  The real-world damage class is a *stale* index (the file was edited or
  truncated after the `Cues` element was written); the hostile class is
  a forged one. Two surfaces:
  - On a resilient open, `seek_to` verifies the chosen cue's landing
    before committing: the promised offset must carry a parseable
    `Cluster` header inside the Segment (§5.1.5.1.2.2 — "the Segment
    Position of the Cluster containing the associated Block"), and the
    landed Cluster's `Timestamp` must not prove the promised `CueTime`
    impossible (§11.2 stores Block timestamps as 16-bit signed
    Track-Tick offsets from the Cluster `Timestamp`, so a `Timestamp`
    beyond `CueTime + 32768 × TrackTimestampScale` cannot contain the
    promised Block; the check uses `max(scale, 1.0)` — the global
    maximum across tracks, since a §18.8 virtual-track seek resolves
    through source-track cues — so it can never false-positive on a
    spec-legal file). A lying cue records a `DamageKind::CueLie` event
    (lying target offset, fallback landing, `bytes_skipped: 0`) and the
    seek falls back to the linear Cluster-`Timestamp` scan — landing
    correctly instead of feeding `next_packet` garbage (packet loss
    through resynchronisation) or silently overshooting the target. The
    fine-grained `CueRelativePosition` / `CueBlockNumber` lies are not
    seek lies — those already degrade to a cluster-start walk, which
    lands correctly. A truncated-but-present final Cluster is not a lie
    either: its surviving prefix is still the right landing. The strict
    path stays byte-for-byte unchanged — it trusts the index and
    surfaces whatever the landing yields (RFC 9559 §26 leaves the
    choice to the Reader).
  - `MkvDemuxer::audit_cues() -> CueAuditReport` audits the whole index
    on strict and resilient opens alike, one entry per
    `CueTrackPositions` (the same denormalised table `seek_to`
    consults), typed per-claim findings (`CueLieKind`): `UnknownTrack`
    (dangling `CueTrack` after a track was dropped),
    `TargetOutOfSegment`, `TargetNotCluster`, `ClusterTruncated` (the
    declared Cluster body runs past the Segment end — a truthful index
    whose file lost its tail), `TimestampImpossible` (the §11.2 bound
    above; `detail()` carries the landed `Timestamp`),
    `RelativePositionInvalid` (doesn't resolve to a `SimpleBlock` /
    `BlockGroup` header inside the body), and `BlockNumberOutOfRange`
    (1-based count unreachable, or the spec-illegal `0`; `detail()`
    carries the Blocks found). Read-only with respect to demux state
    (reader position restored, no packet / CRC / damage bookkeeping
    touched — callable between `next_packet` calls), findings capped at
    4096 with an exact uncapped `findings_total()` counter and a
    per-offset probe cache against hostile fan-in, `is_truthful()` as
    the headline verdict. `Err` only on input-level I/O failure —
    hostile content becomes findings, never errors. The in-tree muxer's
    own emitted index audits truthful, pinned in CI
    (`tests/seek_cues_lies.rs`, 18 tests: stale/forged offsets, void
    and mid-element targets, truncation both sides of the last Cluster
    header, `TrackTimestampScale` slack widening, findings-cap flood,
    per-seek event logging, fuzz-corpus + byte-soup no-panic sweeps,
    strict-path trust pin, and the `seed_cue_lies.mkv` corpus-seed pin
    — one lie of every checkable class from a well-formed start).
  - `MkvDemuxer::audit_seek_head() -> SeekHeadAuditReport` extends the
    same treatment to the file's *other* self-referential index: every
    MetaSeek `Seek` entry's `SeekID` / `SeekPosition` pair (RFC 9559
    §5.1.1.1) is resolved and must land on an element header carrying
    exactly the promised ID. Typed `SeekLieKind` findings:
    `MissingPosition` (the `minOccurs: 1` child omitted),
    `MalformedId` (payload not a 1..=4-octet EBML ID),
    `TargetOutOfSegment`, and `TargetMismatch` (with the ID that
    actually parsed on `found_id()`). The open path already
    trust-but-verifies the entries it *follows* (late post-Cluster
    masters); the audit checks every entry, including the ones
    navigation never needed. Same contract as `audit_cues` (read-only,
    both open modes, 4096-cap + exact counter, `Err` only on I/O). The
    in-tree muxer's emitted SeekHead audits truthful — pinned along
    with mismatch/garbage/malformed shapes in
    `tests/seek_head_lies.rs` (8 tests).
- **Zero-Cluster (metadata-only) Segments open** — the schema gives
  `Cluster` no `minOccurs`, so a Segment carrying only Info / Tracks /
  Chapters / Tags / Attachments (a chapters-only sidecar, or the
  in-tree muxer's own zero-packet output) is legal: strict and
  resilient opens both succeed with zero `DamageEvent`s, every
  non-Cluster master surfaces through its usual accessor,
  `next_packet` reports a clean `Error::Eof` from the first call, and
  `seek_to` returns `Error::Unsupported` (nothing to land on) in both
  modes.
- Duration: `Segment\Info\Duration` translated to microseconds.
- **Linked-Segment `Info` metadata** (RFC 9559 §5.1.2.1..§5.1.2.8 +
  Section 17) via `MkvDemuxer::segment_linking()` → [`SegmentLinking`]:
  the Segment's own `SegmentUUID`, the previous / next Segment UIDs of a
  Hard-Linked chain (`PrevUUID` / `NextUUID`) with their display
  `*Filename`s, the unbounded `SegmentFamily` UID list, and the
  `ChapterTranslate` sub-tree ([`ChapterTranslate`]: `ChapterTranslateID`
  + `ChapterTranslateCodec` + optional `ChapterTranslateEditionUID` list).
  UID binaries are surfaced verbatim — off-length values round-trip for
  inspection rather than being truncated. `is_empty()` reports the common
  standalone Segment; `is_hard_linked()` reports a chain member. Pure
  container surface: no neighbouring-file resolution.
- Seek: `seek_to(stream, pts)` uses the Cues index. Handles Cues at
  either end of the Segment, and walks an unknown-size final Cluster to
  find Cues that sit past it.
- **`CueRelativePosition` honoured on seek** (RFC 9559 §5.1.5.1.2.3): when
  a Cues entry carries the `CueRelativePosition` element, `seek_to` opens
  the target Cluster, captures its `Timestamp` (RFC 9559 §5.1.3.1 — SHOULD
  be the first child), and then repositions the reader directly at the
  byte offset of the referenced `SimpleBlock` / `BlockGroup` (`0` being
  the first possible element position inside that Cluster). The next
  packet emitted is the cue's exact block, not the first block in the
  Cluster — finer seek granularity than the legacy "scan from cluster
  start" path, which is preserved as a fallback when the cue has no
  `CueRelativePosition` or the encoded position is out of range.
- **`CueBlockNumber` seek fallback** (RFC 9559 §5.1.5.1.2.5): when a Cues
  entry carries `CueBlockNumber` ("Number of the Block in the specified
  Cluster") but no `CueRelativePosition` — common for files indexed by
  older tools — `seek_to` walks the Cluster body counting `SimpleBlock` /
  `BlockGroup` elements and lands the reader on the exact 1-based n-th
  Block instead of scanning from the Cluster start. Out-of-range or
  malformed block numbers degrade gracefully to the cluster-start walk.
- **Typed `Cues` accessor** (RFC 9559 §5.1.5.1, including
  §5.1.5.1.1..§5.1.5.1.2.8 and the reclaimed Appendix A.37..A.39
  `CueReference` children): `MkvDemuxer::cue_points() -> &[CuePoint]`
  surfaces the full on-disk seek-index tree in document order. The
  `seek_to` path consumes a denormalised, sorted projection internally
  (track, time, cluster offset, relative position); `cue_points` instead
  preserves everything that projection collapses, so callers can read
  per-cue `CueDuration` (§5.1.5.1.2.4) and `CueBlockNumber`
  (§5.1.5.1.2.5), the `CueCodecState` (§5.1.5.1.2.6, spec default `0`
  materialised — `0` meaning "taken from the initial `TrackEntry`"), and
  walk the nested `CueReference` rows (§5.1.5.1.2.7 — each carrying
  `CueRefTime` plus the reclaimed `CueRefCluster` / `CueRefNumber` /
  `CueRefCodecState`), or re-mux the `Cues` element sub-element-for-sub-
  element. Each `CuePoint` pairs an absolute `CueTime` (in Segment Ticks
  — the file's `TimestampScale`, not microseconds) with one or more
  `CueTrackPositions` (the spec gives the latter `minOccurs: 1` with no
  `maxOccurs`, so a single timestamp can index blocks on several tracks).
  Populated whether `Cues` sits before the first Cluster or after the
  last (the late best-effort rescan feeds the same typed collector);
  optional children surface as `Option<u64>` (absent vs present), `0`-but-
  present and `0`-by-default `CueCodecState` are observationally identical
  per the spec default. Unknown children inside `CueTrackPositions` are
  skipped (forward-compat). Returns an empty slice when the file has no
  `Cues` element.
- An unknown-size Cluster is terminated cleanly when a sibling Segment-
  child element follows it (no more "Cues silently eaten as payload").
- **CRC-32 validation** (RFC 8794 §11.3.1, RFC 9559 §6.2): when a Top-Level
  master element (`Info`, `Tracks`, `Tags`, `Cues`, `Chapters`,
  `Attachments`, `SeekHead`) **or a `Cluster`** carries a leading `CRC-32`
  child, the demuxer recomputes the IEEE CRC-32 (reflected poly
  `0xEDB88320`, init `0xFFFFFFFF`, final XOR, little-endian storage) over
  the rest of the element and records the result.
  `MkvDemuxer::crc_status() -> &[CrcStatus]` exposes each
  `{element_id, stored, computed}` triple with an `is_valid()` helper.
  Up-front masters are checked at open time in segment order; Cluster
  checks land lazily on the first `next_packet` / `seek_to` that opens
  each Cluster (the element id on a Cluster status is `ids::CLUSTER`),
  with a body-offset dedup so a back-then-forward seek revisiting the
  same Cluster never produces two statuses for it. A `Cues` element
  reached through its SeekHead entry (the common single-pass-mux layout
  — `Cues` after the final `Cluster` — and the one our own muxer emits)
  or found by the opt-in `scan_for_cues()` hunt also validates a leading
  `CRC-32` and pushes its status, so a Cues CRC mismatch surfaces
  regardless of whether the `Cues` was placed before or after Clusters.
  A Cluster declared with the unknown-size VINT can't be CRC-checked
  (the spec requires a bounded body) and produces no status. Validation
  is informational — a mismatch does **not** abort the open (RFC 8794
  §12: a reader MAY ignore the data); strict callers reject any non-
  valid status. Elements with no `CRC-32` child produce no status
  (omission is spec-legal).
- **`TrackOperation` typed decode** (RFC 9559 §5.1.4.1.30): a *virtual*
  track assembled from other tracks. `MkvDemuxer::track_operation(stream_index)`
  (and the per-stream `track_operations()` slice) returns a typed
  `TrackOperation` for any `TrackEntry` carrying the element, `None` for an
  ordinary track. `TrackCombinePlanes` (§5.1.4.1.30.1) surfaces as a
  `Vec<TrackPlane>` — each pairs a referenced track with its
  `TrackPlaneType` (`LeftEye` / `RightEye` / `Background`, with `Other(u64)`
  preserving FCFS-registry values per §27.17) — and `TrackJoinBlocks`
  (§5.1.4.1.30.5) surfaces as a `Vec<TrackRef>`. Every `TrackPlaneUID` /
  `TrackJoinUID` is resolved back to a `TrackRef` carrying both the on-disk
  `TrackUID` and the matching 0-indexed stream index (`None` for a dangling
  reference, kept rather than dropped). A `TrackPlane` missing its mandatory
  `TrackPlaneUID` and a zero `TrackJoinUID` ("not 0" per spec) are dropped.
- **`TrackOperation` application** (RFC 9559 §18.8):
  `MkvDemuxer::set_apply_track_operations(true)` turns the decoded recipe
  into an actual packet stream, so a reader opens the virtual track like
  any real one. Every packet whose stream is referenced by a virtual
  track's operation is followed by a synthesised copy re-tagged with the
  virtual track's stream index — §18.8's "the Block elements (from
  BlockGroup and SimpleBlock) of all the tracks SHOULD be used as if they
  were defined for this new virtual Track", applied to both mechanisms:
  a `TrackJoinBlocks` virtual stream is the merged source stream, and a
  `TrackCombinePlanes` stereo-3D virtual stream carries every plane's
  frames, each copy tagged with its plane role. Copies preserve the
  source Block's bytes, timestamps, duration, flags, and per-Block side
  channels (`BlockAdditions` / `BlockGroup` meta), and are queued
  directly after their source frame so the virtual stream keeps the
  writer's Block interleave — storage order is coding order (§10), which
  a PTS re-sort would break; overlapping-timestamp joins forward both
  Blocks (§18.8 leaves the handling "up to the underlying system").
  `virtual_packet_origin()` reports each synthesised packet's provenance
  (`VirtualPacketOrigin`: virtual stream, source stream,
  `VirtualPacketRole::Plane(TrackPlaneType)` / `Joined`) under the same
  read-after-`next_packet` discipline as `block_additions()`, so a
  caller routes each plane packet to its own decoder — the virtual
  track's own codec ID is meaningless per §18.8, and the container
  assembles the packet stream, never the pixels. Dangling and
  self-references synthesise nothing; source tracks keep emitting their
  own packets; the toggle works on strict and resilient opens alike and
  is off by default (the pre-application behaviour, byte-for-byte).
  Seeking the virtual stream works too: a virtual track with no Cues
  rows of its own resolves `seek_to` through the §18.8 Cues *union* of
  its source tracks (per-source best cue, earliest cluster offset wins —
  the conservative landing that cannot skip any source's Blocks at or
  after the target; the landed Cluster is walked from its start). The
  mux→demux round trip is validated end-to-end: our own muxed
  `TrackOperation` files re-apply with correct per-packet roles and
  seek through their own emitted Cues
  (`tests/mux_track_operation_apply.rs`), and
  `examples/gen_track_operation.rs` generates join / stereo files for
  black-box cross-checks.
- **`BlockAdditionMapping` typed decode** (RFC 9559 §5.1.4.1.17):
  `MkvDemuxer::block_addition_mappings(stream_index)` (and the per-stream
  `all_block_addition_mappings()` slice) returns each
  `Tracks > TrackEntry > BlockAdditionMapping` master the file carries,
  in on-disk order, as a typed `BlockAdditionMapping` record exposing
  `value` (`BlockAddIDValue`, §5.1.4.1.17.1, `Option<u64>` — spec range
  `>=2`, no default), `name` (`BlockAddIDName`, §5.1.4.1.17.2,
  `Option<String>`), `addid_type` (`BlockAddIDType`, §5.1.4.1.17.3,
  `u64` — spec default `0` (codec-defined) materialised), and
  `extra_data` (`BlockAddIDExtraData`, §5.1.4.1.17.4, `Option<Vec<u8>>`
  — opaque per-track binary state the type interpreter consults). The
  helper `is_codec_defined()` reports whether `addid_type == 0` (the
  §5.1.4.1.17.3 usage-note case in which the matching `BlockAddID` must
  be `1`). Unknown child elements inside the master are skipped — the
  spec allows additions to the registry. Tracks with no
  `BlockAdditionMapping` child surface as an empty slice (the common
  case — the element only appears on tracks that use `BlockAdditional`
  to extend their on-disk format). The typed view declares the *shape*
  of the side channel; the per-frame `BlockAdditional` payload bytes
  themselves surface through the per-packet `block_additions()`
  accessor below, and payload semantics stay with the codec /
  track-format extension that owns each `BlockAddIDType` value. The mux
  side is symmetric: `MkvMuxer::set_block_addition_mappings(stream_index,
  Vec<BlockAdditionMapping>)` takes the **same** demux-side records and
  writes each `BlockAdditionMapping` master into the carrying `TrackEntry`
  in slice order, so a mux→demux pipeline round-trips every mapping
  element-for-element. Per-field omission mirrors the decode: `value` /
  `name` / `extra_data` emit their child only when `Some`, and
  `BlockAddIDType` is emitted only when non-zero (the §5.1.4.1.17.3
  default `0` stays off-disk and still round-trips as `0`).
- **Per-Block `BlockAdditions` typed decode** (RFC 9559 §5.1.3.5.2,
  including §5.1.3.5.2.1..§5.1.3.5.2.3) **+ `MaxBlockAdditionID`**
  (§5.1.4.1.16): `MkvDemuxer::block_additions() -> &[BlockAddition]`
  surfaces the side-channel payloads attached to the most recently
  returned packet — one typed `BlockAddition` per `BlockMore` in
  on-disk order, each pairing `block_add_id()` (`BlockAddID`,
  §5.1.3.5.2.3, spec default `1` = codec-defined materialised on
  omission) with the verbatim `data()` bytes (`BlockAdditional`,
  §5.1.3.5.2.2, never interpreted by the container — id `1` is e.g.
  the WebM alpha plane when the track's `AlphaMode` is `Present`; ids
  `>= 2` are described by the track's `BlockAdditionMapping`). The
  slice is empty for `SimpleBlock` packets (the element only exists on
  `BlockGroup`), for `BlockGroup`s without the master (the common
  case), before the first `next_packet`, and after a seek; every frame
  de-laced from one laced Block shares the Block's additions (the spec
  attaches the master to the Block as a whole). Malformed `BlockMore`s
  are dropped: a missing mandatory `BlockAdditional`, a `BlockAddID`
  of `0` (range "not 0"), and a duplicate `BlockAddID` (uniqueness
  MUST — first occurrence kept). The per-track declaration surfaces
  through `MkvDemuxer::max_block_addition_id(stream_index)` with the
  §5.1.4.1.16 spec default `0` ("there is no BlockAdditions for this
  track") materialised on absence.
- **`ContentEncodings` typed decode** (RFC 9559 §5.1.4.1.31):
  `MkvDemuxer::content_encodings(stream_index)` (and the per-stream
  `all_content_encodings()` slice) returns the track's transformation chain
  — compression and/or encryption applied to frame data / `CodecPrivate`
  before the bytes hit Blocks — as typed `ContentEncodings`, `None` for an
  ordinary track. Each `ContentEncoding` carries its `ContentEncodingOrder`,
  `ContentEncodingScope` bit field (`block()` / `private()` / `next()`
  accessors), and a `ContentEncodingTransform` enum: `Compression`
  (`ContentCompAlgo` → `Zlib` / `Bzlib` / `Lzo1x` / `HeaderStripping` /
  `Other(u64)`, plus the `ContentCompSettings` stripped bytes) or
  `Encryption` (`ContentEncAlgo` → `None` / `Des` / `TripleDes` / `Twofish`
  / `Blowfish` / `Aes` / `Other(u64)`, the `ContentEncKeyID`, the
  nested `ContentEncAESSettings` → `AESSettingsCipherMode` as
  `Ctr` / `Cbc` / `Other(u64)`, and the reclaimed content-signing quartet
  (RFC 9559 Appendix A.33..A.36) as a typed `ContentSigning` record —
  `ContentSignature` (id `0x47E3`, binary) + `ContentSigKeyID` (`0x47E4`,
  binary) + `ContentSigAlgo` (`0x47E5`, uinteger) + `ContentSigHashAlgo`
  (`0x47E6`, uinteger). Each signing field is an `Option` whose `None` means
  "absent on disk" — the appendix names no values and no defaults, so a
  present `0` round-trips as `Some(0)` distinct from absence, mirroring the
  reclaimed Appendix-A `AspectRatioType` raw-value rule;
  `ContentSigning::is_empty()` reports the all-absent state). The list is
  pre-sorted into *decode* order
  (highest `ContentEncodingOrder` first, per §5.1.4.1.31.2). Element
  defaults are honoured (order 0, scope 0x1 Block, type 0 compression,
  comp-algo 0 zlib). The headers are surfaced; zlib/bzlib/lzo1x and
  encryption are never decompressed or decrypted (out of container scope).
- **Header-Stripping applied on read** (RFC 9559 §5.1.4.1.31.6 algo 3,
  §5.1.4.1.31.7): Header Stripping is the one `ContentEncoding` transform
  the container can reverse without a codec — the `ContentCompSettings`
  bytes were removed from the front of each frame on write, so the demuxer
  prepends them back to every de-laced frame, and `next_packet` returns the
  original (un-stripped) frame data. Block scope (§5.1.4.1.31.3 bit 0x1) is
  honoured per-frame (the prefix lands on each laced sub-frame, not the
  Block once); a chain of several Header-Stripping steps is combined in
  decode order. If the Block-scoped chain contains any step the container
  can't undo (zlib/bzlib/lzo1x compression or encryption), packets pass
  through encoded — the demuxer never *partially* strips. Private-scope
  (`CodecPrivate`-only) Header Stripping leaves frame data untouched.
- **`Video` geometry quartet typed decode** (RFC 9559
  §5.1.4.1.28.8..§5.1.4.1.28.14):
  `MkvDemuxer::video_geometry(stream_index)` (and the per-stream
  `video_geometries()` slice) folds the `PixelCrop{Top,Bottom,Left,Right}`
  hide-window plus the `DisplayWidth` / `DisplayHeight` / `DisplayUnit`
  render-size triple into a single typed `VideoGeometry`. `DisplayUnit`
  surfaces as the `DisplayUnit` enum (`Pixels` / `Centimeters` / `Inches` /
  `DisplayAspectRatio` / `Unknown` / `Other(u64)` for forward-compat with
  the §27.9 "Matroska Display Units" registry). `display_width()` /
  `display_height()` return `Option<u64>`: the explicit element when the
  file carries it, otherwise the §5.1.4.1.28.12 / §5.1.4.1.28.13 derived
  default (`PixelWidth - PixelCropLeft - PixelCropRight` / `PixelHeight -
  PixelCropTop - PixelCropBottom`) — but only when `DisplayUnit == 0`
  (pixels), since the spec explicitly states "If the DisplayUnit of the
  same TrackEntry is 0, then the default value for DisplayWidth is ...;
  else, there is no default value". For any other `DisplayUnit` an absent
  element resolves to `None`. The PixelCrop defaults (`0`, §5.1.4.1.28.8..11)
  and DisplayUnit default (`0`, §5.1.4.1.28.14) are always materialised.
  Non-video tracks (and video tracks with no `Video` master) return `None`;
  a derivation that would underflow (malformed file with crops larger than
  the encoded width or height on the same axis) returns `None` on that
  axis rather than wrapping.
- **`Video > Colour` typed decode** (RFC 9559 §5.1.4.1.28.16, including
  §5.1.4.1.28.17..§5.1.4.1.28.40 sub-elements and the SMPTE 2086 /
  CTA-861.3 HDR `MasteringMetadata`):
  `MkvDemuxer::video_colour(stream_index)` (and the per-stream
  `video_colours()` slice) folds the `Colour` master's children into a
  single typed `VideoColour`. Each of `MatrixCoefficients`,
  `TransferCharacteristics`, `Primaries`, `ColourRange`,
  `ChromaSitingHorz` and `ChromaSitingVert` surfaces as a typed enum;
  forward-compat values outside the registered tables pass through
  via an `Other(u64)` variant (§27 leaves registries open for future
  additions). `BitsPerChannel`, `ChromaSubsampling{Horz,Vert}`,
  `CbSubsampling{Horz,Vert}`, `MaxCLL` / `MaxFALL` surface as the raw
  unsigned integer (Optional when the spec doesn't define a default).
  The nested `MasteringMetadata` (§5.1.4.1.28.30..§5.1.4.1.28.40)
  surfaces as `Option<&MasteringMetadata>` with the six
  `Primary{R,G,B}Chromaticity{X,Y}` floats, the two
  `WhitePointChromaticity{X,Y}` floats and the
  `Luminance{Max,Min}` cd/m² pair — each independently optional, since
  the spec does not require all-or-nothing. Spec defaults are
  materialised on the typed surface so an empty `Colour` master decodes
  as fully-typed *unspecified* (§5.1.4.1.28.17 / .26 / .27 default `2`;
  §5.1.4.1.28.23..25 default `0`). Non-video tracks (and video tracks
  with no `Colour` child) return `None`.
- **`Video > StereoMode` typed decode** (RFC 9559 §5.1.4.1.28.3):
  `MkvDemuxer::video_stereo_mode(stream_index) -> Option<StereoMode>`
  (and the per-stream `video_stereo_modes()` slice) returns the
  single-track stereo-3D packing — `Mono` / `SideBySide{Left,Right}First`
  / `TopBottom{Left,Right}First` / `Checkboard{Left,Right}First` /
  `RowInterleaved{Left,Right}First` /
  `ColumnInterleaved{Left,Right}First` / `Anaglyph{CyanRed,GreenMagenta}`
  / `BothEyesLaced{Left,Right}First` (the full §5.1.4.1.28.3 Table 5
  set) plus `Other(u64)` for values registered after RFC 9559 (§27.7
  leaves the registry open). The §5.1.4.1.28.3 default `0` (`Mono`) is
  materialised: a `Video` master with no explicit `StereoMode` decodes
  as `Some(StereoMode::Mono)`, distinguishable from `None` (which means
  "no `Video` master at all"). Multi-track stereo (`TrackOperation >
  TrackCombinePlanes`, §5.1.4.1.30.1) is independent and surfaces
  through `track_operation`; a single track MAY carry both. A convenience
  `StereoMode::is_stereo()` returns `true` for any non-`Mono` packing.
- **`Video > OldStereoMode` typed decode** (RFC 9559 §5.1.4.1.28.5, id
  `0x53B9`, `maxver 2`): `MkvDemuxer::video_old_stereo_mode(stream_index) ->
  Option<OldStereoMode>` (and the per-stream `video_old_stereo_modes()` slice)
  surfaces the "bogus" stereo-3D mode value that [libmatroska] prior to 0.9.0
  wrote at the *wrong* Element ID (`0x53B9` instead of `0x53B8`, §18.10). The
  spec marks the element `maxver 2` and says a Writer MUST NOT use it, but a
  Reader MAY support legacy files by reading it — which this accessor does. Its
  value space (Table 7) is **incompatible** with the modern `StereoMode`
  (Table 5): only `Mono` (`0`) / `RightEye` (`1`) / `LeftEye` (`2`) /
  `BothEyes` (`3`) appear here, plus `Other(u64)` for any out-of-Table-7 value,
  so the surface is deliberately kept **separate** from `video_stereo_mode`.
  Unlike `StereoMode`, **no** spec default is materialised — a modern file with
  no `OldStereoMode` element returns `None`, never a synthesised `Mono`; a
  track MAY carry both (a transitional file aware of the libmatroska bug), and
  the two surfaces report independently. `OldStereoMode::is_stereo()` /
  `to_raw()` mirror the `StereoMode` helpers. This closes the last RFC 9559
  element-registry entry the crate had not yet handled.
- **`Video > Projection` typed decode** (RFC 9559 §5.1.4.1.28.41,
  including §5.1.4.1.28.42..§5.1.4.1.28.46):
  `MkvDemuxer::video_projection(stream_index)` (and the per-stream
  `video_projections()` slice) folds the `Projection` master's children
  into a single typed `Projection`. `ProjectionType` surfaces as a typed
  enum (`Rectangular` / `Equirectangular` / `Cubemap` / `Mesh` /
  `Other(u64)` for values registered after RFC 9559 — §27.15 leaves the
  registry open). `ProjectionPrivate` (the verbatim ISOBMFF box body —
  `equi` / `cbmp` / `mshp` — that pairs with the projection type)
  surfaces verbatim as `Option<&[u8]>` and is never parsed or validated
  by the container; that's a renderer concern. The yaw / pitch / roll
  pose triple (degrees, ranges `±180 / ±90 / ±180` per §5.1.4.1.28.44..46)
  surfaces as three `f64`s with the spec default `0.0` materialised. An
  empty `Projection` master decodes as a fully-typed identity projection
  (rectangular + zero pose), distinguishable from `None` (which means
  "no `Projection` master at all" — the common case for ordinary 2D
  video). The §5.1.4.1.28.46 worked example
  `<Projection><ProjectionPoseRoll>90</ProjectionPoseRoll></Projection>`
  (signalling a 90° counter-clockwise rotation) round-trips with
  `projection_type == Rectangular`, `pose_roll == 90.0`, and the other
  pose components at their defaults. Convenience helpers
  `ProjectionType::is_spherical()` and `Projection::is_rotated()` provide
  the headline yes/no answers. Non-video tracks (and video tracks with no
  `Projection` child) return `None`.
- **`Video > AlphaMode` typed decode** (RFC 9559 §5.1.4.1.28.4):
  `MkvDemuxer::video_alpha_mode(stream_index) -> Option<AlphaMode>`
  (and the per-stream `video_alpha_modes()` slice) folds the per-track
  WebM-alpha hint into a typed enum (`None` / `Present` / `Other(u64)`
  for values registered after RFC 9559 — §27.8 leaves the registry
  open). The §5.1.4.1.28.4 default `0` (`None`) is materialised: a
  `Video` master with no explicit `AlphaMode` decodes as
  `Some(AlphaMode::None)`, distinguishable from `None` (which means "no
  `Video` master at all"). `AlphaMode::Present` (value `1`) signals
  that the track's `BlockAdditional` element with `BlockAddID=1` carries
  alpha-channel data per the codec mapping for `CodecID` (the WebM
  VP8/VP9 alpha extension is the canonical user). A convenience
  `AlphaMode::has_alpha()` returns `true` exactly for the `Present`
  variant — values outside Table 6 are conservatively treated as "no
  alpha" because the spec leaves their semantics implementation-defined.
- **`Video > AspectRatioType` typed decode** (RFC 9559 Appendix A.24,
  reclaimed): `MkvDemuxer::video_aspect_ratio_type(stream_index) ->
  Option<u64>` (and the per-stream `video_aspect_ratio_types()` slice)
  surfaces the raw `u64` value rather than synthesising an enum — the
  reclaimed appendix says only "Specifies the possible modifications to
  the aspect ratio" and enumerates no values. Returns `None` whenever
  the file did not carry the element (the appendix specifies no
  default, so absence is *not* materialised).
- **`Video > UncompressedFourCC` typed decode** (RFC 9559
  §5.1.4.1.28.15): `MkvDemuxer::video_uncompressed_fourcc(stream_index)
  -> Option<&UncompressedFourCC>` (and the per-stream
  `video_uncompressed_fourccs()` slice) surfaces the 4-byte FourCC that
  identifies the uncompressed pixel layout. Spec-mandatory only when
  `CodecID == "V_UNCOMPRESSED"` (Table 11); the typed surface carries
  the verbatim on-disk bytes via `as_bytes()`, plus convenience
  `fourcc() -> Option<[u8; 4]>` and `as_str() -> Option<String>` (UTF-8
  lossy) accessors that return `None` whenever the on-disk payload
  isn't exactly 4 bytes. A malformed non-4-byte payload is preserved
  verbatim rather than being dropped, so callers debugging a malformed
  file can still see what the writer emitted. Absence on any track is
  legal — the spec specifies no default — and returns `None`.
- **`Video > FlagInterlaced` + `FieldOrder` typed decode** (RFC 9559
  §5.1.4.1.28.1 + §5.1.4.1.28.2):
  `MkvDemuxer::video_interlacing(stream_index)` (and the per-stream
  `video_interlacings()` slice) folds both elements into a typed
  `VideoInterlacing` — `flag()` returns a `FlagInterlaced` enum
  (`Undetermined` / `Interlaced` / `Progressive` / `Other(u64)`) and
  `field_order()` returns `Some(FieldOrder)`
  (`Progressive` / `Tff` / `Undetermined` / `Bff` / `TffInterleaved` /
  `BffInterleaved` / `Other(u64)`) only when the track is actually
  interlaced. §5.1.4.1.28.2's "If FlagInterlaced is not set to 1, this
  element MUST be ignored" is honoured by the typed surface: a stray
  `FieldOrder` on a progressive / undetermined track silently resolves to
  `None`. Spec defaults materialised — bare `Video` master with no
  `FlagInterlaced` child decodes as `Undetermined` (default `0`); an
  interlaced track with no explicit `FieldOrder` decodes as
  `Some(FieldOrder::Undetermined)` (default `2`). Non-video tracks (and
  video tracks with no `Video` master) return `None`.

### Muxer (`mux::open` and `mux::open_webm`)

- EBML header + Segment. Segment and Clusters are opened with the
  unknown size in its 8-octet form and, on every layout that can go
  back (everything but `with_live_streaming`), closed with their real
  size: `write_trailer` leaves a file with a sized Segment, sized
  Clusters and a measured `Duration`. A capture that never reaches
  `write_trailer` keeps the unknown sizes and still reads. (Up to
  0.0.12 both stayed unknown, written as the 1-octet `0xFF` — valid per
  RFC 8794 §6.2, and refused as corrupt by a widely used player.)
- **Remux helpers** for a Matroska → Matroska copy:
  `MkvMuxer::copy_track_header(stream, &demuxer, source_stream)` carries
  the `TrackEntry` records `StreamInfo` has no field for (`CodecDelay` /
  `SeekPreRoll`, `DefaultDuration`, name and flags, the Audio and Video
  children, `Colour`, `Projection`, `MaxBlockAdditionID` and mappings),
  `copy_chapters_and_attachments(&mut demuxer)` queues the first
  edition's chapters and every attached file, and
  `write_packet_from(&packet, &demuxer)` writes a packet together with
  its Block's `BlockAdditions` and `DiscardPadding`.
  `examples/remux.rs` is the whole loop.
- **`Muxer::set_metadata`**: the flat pairs `Demuxer::metadata()` lists
  go back in — `title` → `Info\Title`, `track:<n>:codec_delay_ns` /
  `track:<n>:seek_pre_roll_ns` → that track's `CodecDelay` /
  `SeekPreRoll`, `tag:track:<n>:<name>` → a track-targeted `SimpleTag`,
  any other free key → a global `SimpleTag` (`TagName` upper-cased).
  `muxer` / `encoder` / `date` / `duration`, per-track `duration`
  statistics and the `chapter:` / `attachment:` / `tag:edition:` /
  `tag:chapter:` / `tag:attachment:` families are accepted and not
  stored (`carries_metadata_key` says which). So a caller that only
  knows the `Demuxer` / `Muxer` traits keeps title, tags and audio
  priming across a copy.
- **`BlockDuration` where a reader needs it** (§5.1.3.5.3): a packet
  with a duration is written as a `BlockGroup` carrying it when the
  track is a subtitle track, or when the duration differs from the
  track's `DefaultDuration` (the shortened last frame of an audio
  track). Everything else stays a `SimpleBlock`. An Opus packet without
  a duration gets the one its TOC implies, converted to the stream time
  base.
- **`DocTypeExtension` on write** (RFC 8794 §11.2.9..§11.2.11):
  `MkvMuxer::set_doc_type_extensions(Vec<DocTypeExtension>)` queues the
  EBML-header extension declarations, emitted after `DocTypeReadVersion` in
  the header at `write_header` time. Takes the **same** demux-side
  `DocTypeExtension` record `MkvDemuxer::ebml_header` surfaces, so a
  header→header copy round-trips every extension verbatim. Queue-time
  validation rejects post-`write_header` use, an empty `DocTypeExtensionName`
  (§11.2.10 length `>0`), a zero `DocTypeExtensionVersion` (§11.2.11 "not 0"),
  and a duplicate name (§11.2.10 "MUST be unique within the EBML Header").
  Omitting the call (the default) keeps the header free of extensions — the
  common case. Pairs symmetrically with `MkvDemuxer::ebml_header`.
- Fixed-size `SeekHead` at the start of the Segment with Seek entries
  for `Info`, `Tracks`, and `Cues` - so players that pre-walk the
  SeekHead jump straight to Cues without scanning. The
  Cues `SeekPosition` is patched in `write_trailer`; if no packets were
  written, the Cues entry is rewritten as a Void filler.
- A video track whose `CodecParameters::frame_rate` is set is written
  with the matching `DefaultDuration` (§5.1.4.1.13) unless
  `set_track_timing` gave one.
- `Info` (1 ms `TimecodeScale`), `Tracks`, rolling `Cluster`s with
  `SimpleBlock` payload, budgeted per RFC 9559 §25.1 ("no more than
  five seconds or five megabytes of content"): a new Cluster starts
  when the open one would pass 5 s **or** once its Block content
  reaches 5 MB (so a high-bitrate stream rotates on bytes long before
  the duration budget; a Cluster exceeds the byte budget by at most
  one Block and the audio packet that was waiting). The live layout's
  budgets are 1 s and 32 KiB — what established muxers give a stream
  that cannot be sought, so that a reader joining it finds a Cluster
  start soon. `MkvMuxer::with_cluster_limits(max_duration_ms,
  max_bytes)` tunes both budgets (duration capped at `i16::MAX` ms —
  the Section 10 signed-16-bit Block-timestamp bound; bytes floored at
  1024); `cluster_limits()` reads them back. Smaller budgets buy finer
  seek granularity and a smaller damage blast radius per broken
  Cluster at the cost of per-Cluster overhead. A Block whose timestamp
  is before its Cluster's `Timestamp` (a reordered frame, a track a few
  ms behind another) gets a negative offset (§10.1) and stays in the
  Cluster.
- **Packet placement: the layout established muxers write** (the
  default, `KeyFramePlacement::Common`; measured, see *Packet
  placement, measured* below). Packets are written in the order they
  are given, never reordered. A video key frame starts a new Cluster
  when the open one already holds more than 4 KiB, and the one audio
  packet that was given directly before the key frame goes into the
  new Cluster ahead of it. For that the muxer keeps the most recent
  audio packet until the next packet arrives — one packet, in every
  file and layout (the live layout included: an audio packet is on the
  wire when the call for the packet after it returns; a muxer dropped
  without its trailer writes it). The Cluster budgets are applied to
  the packet that arrives, against what the Cluster holds then, so the
  waiting audio packet starts the new Cluster. A key frame that finds
  4 KiB or less in the open Cluster stays where it arrived — with
  Cluster budgets of a fraction of a second, or a few hundred bytes
  between key frames, key frames sit inside Clusters.
  `MkvMuxer::with_key_frame_placement` selects the alternatives:
  `KeyFramePlacement::Guideline` is the WebM container guidelines'
  muxer section to the letter ("Key frames SHOULD be placed at the
  beginning of clusters", "Audio blocks that contain the video key
  frame's timecode SHOULD be in the same cluster as the video key
  frame block"): every key frame that follows dependent frames of its
  track starts a Cluster whatever the Cluster holds, with every audio
  frame still sounding at its timestamp ahead of it, for which the
  audio packets of a file with video wait for the next video packet
  (64 at most; none in the live layout); `KeyFramePlacement::Off`
  (also `with_key_frame_clusters(false)`) leaves the budgets alone in
  charge and writes every packet when it arrives.
- **Every audio and subtitle Block is a key frame** (RFC 9559 §10:
  "Usually, all audio and subtitle BlockGroups or SimpleBlocks are
  RAPs"; a RAP "MUST set the keyframe flag" in a `SimpleBlock` and its
  `BlockGroup` "MUST NOT contain a ReferenceBlock"), whatever
  `Packet::flags.keyframe` says — encoders of such codecs often leave
  it clear, and a strict player refuses to seek in a file whose audio
  has no key frame. MLP and TrueHD, whose streams have dependent access
  units between restart points, keep the flag they are given. The
  demuxer applies the same rule to what it reads.
- `Cues` element emitted in `write_trailer` - index entries for every
  video key frame and, for audio, one every 500 ms at most (§22.1), so
  the resulting file is seekable without a second pass. A WebM file
  with a video track lists the video key frames only (guidelines: "The
  Cues element SHOULD contain only video key frames"; §22.1 allows
  it). Each entry carries the full
  `CueTrackPositions` sub-tree, symmetric with the demux read surface:
  `CueRelativePosition` (RFC 9559 §5.1.5.1.2.3, recommended by §22.1)
  so seek-aware readers jump straight to the indexed `SimpleBlock`
  inside the Cluster; `CueBlockNumber` (§5.1.5.1.2.5) — the 1-based
  ordinal of the indexed Block within its Cluster (every block counted
  across all tracks in write order, `range: not 0` honoured); and
  `CueDuration` (§5.1.5.1.2.4) when the indexed packet carried a usable
  duration. **Subtitle tracks** follow §22.1's stronger recommendation
  ("each subtitle frame SHOULD be referenced by a CuePoint element with
  a CueDuration element"): a `MediaType::Subtitle` track is indexed once
  per *frame* (each carrying its `CueDuration`).
- Codec-specific fields: `CodecPrivate` normalisation for FLAC (`fLaC`
  magic prepended), Opus `CodecDelay` derived from the `OpusHead`
  pre-skip plus an 80 ms `SeekPreRoll` per the WebM spec.
- `Chapters` (RFC 9559 §5.1.7): `MkvMuxer::add_chapter(start_ns,
  end_ns, title)` queues a single English-language `ChapterAtom`;
  `add_chapter_full(MkvChapter)` takes a fully-specified record with
  multilingual `ChapterDisplay` rows (`ChapString` + `ChapLanguage`
  + optional `ChapCountry` + optional `ChapLanguageBCP47`, §5.1.7.1.4.11 —
  when the BCP-47 tag is set the muxer writes it in place of `ChapLanguage`,
  which the spec says MUST be ignored when the BCP-47 form is present) plus
  the complete `ChapterAtom` field set —
  `ChapterUID` (§5.1.7.1.4.1, auto-derived non-zero when `None`),
  `ChapterStringUID` (.2), `ChapterFlagHidden` (.5), `ChapterFlagEnabled`
  (default `1`, written only when cleared), `ChapterSegmentUUID` (.6,
  16-byte), `ChapterSegmentEditionUID` (.7), `ChapterPhysicalEquiv` (.8),
  and the `ChapProcess > ChapProcessCommand` chapter-codec command tree
  (§5.1.7.1.4.14–19) via `MkvChapProcess` / `MkvChapProcessCommand`
  (write-side mirror of the demux `ChapProcess` surface). `add_chapter_full`
  rejects `ChapterUID 0` / `ChapterSegmentEditionUID 0` (range "not 0") and
  a non-16-byte `ChapterSegmentUUID`. Chapters must be added before
  `write_header`; the muxer emits a single `EditionEntry` between
  Tracks and the first Cluster and patches the SeekHead `Chapters`
  slot to point at it (slot is voided if no chapters were queued).
- `Attachments` (RFC 9559 §5.1.6): `MkvMuxer::add_attachment(MkvAttachment
  { filename, mime_type, data, uid, description })` queues one
  `AttachedFile`. Attachments must be added before `write_header`; the
  muxer emits the `Attachments` master right after `Chapters` (or
  directly after `Tracks` when no chapters are queued) and patches the
  SeekHead `Attachments` slot to point at it (slot is voided if no
  attachments were queued). Field handling matches the demux side
  field-for-field so an end-to-end demux→mux pipeline preserves
  attachments: `FileName` (§5.1.6.1.2) + `FileMediaType` (§5.1.6.1.3)
  are mandatory and rejected up front when empty; `FileUID` (§5.1.6.1.5,
  `range: not 0`) auto-derives from the 1-based attachment index when
  the caller passes `None`, and an explicit `Some(0)` is rejected;
  `FileDescription` (§5.1.6.1.1) is omitted on disk when `None` or
  empty. `MkvAttachment::new(filename, mime_type, data)` is a
  convenience constructor mirroring the demux-side typed surface.
- `Tags` (RFC 9559 §5.1.8): `MkvMuxer::add_tag(MkvTag)` queues one `Tag`
  per call, emitted as the file's single `Tags` master (§5.1.8,
  `maxOccurs: 1`) sandwiched after `Attachments` and before the first
  `Cluster` so the demuxer's single-pass header walk catches it. Tags
  must be added before `write_header`; the SeekHead grew a sixth slot
  (`Tags`, between `Attachments` and `Cues`) that is patched to the
  emitted master's offset or voided when no tags were queued, and the
  master carries a leading `CRC-32` child like the other Top-Level
  masters (§6.2). `MkvTag` pairs an `MkvTagTargets` scope with one or
  more `MkvSimpleTag` `(name, value)` descriptors — the write-side mirror
  of the demux `tags()` surface, field-for-field, so a demux→mux pipeline
  preserves tags. `MkvTagTargets` carries `TargetTypeValue`
  (§5.1.8.1.1.1, omitted when `None`, `Some(0)` rejected per `range: not
  0`), `TargetType` (§5.1.8.1.1.2, informational), and the four
  `TagTrackUID` / `TagEditionUID` / `TagChapterUID` / `TagAttachmentUID`
  lists (§5.1.8.1.1.3..§5.1.8.1.1.6 — multi-UID scoping, a `0` UID
  dropped since "all of that kind" is expressed by omission). The muxer
  assigns each track `TrackUID == track_number` (1-based), so a tag
  scoped via `MkvTagTargets::track(N)` resolves back to stream index
  `N - 1` on read. `MkvSimpleTag` carries `TagName` (§5.1.8.1.2.1,
  mandatory), `TagLanguage` (§5.1.8.1.2.2, default `"und"` left
  off-disk), `TagLanguageBCP47` (§5.1.8.1.2.3, written instead of
  `TagLanguage` when present per the spec's "MUST be ignored" rule),
  `TagDefault` (§5.1.8.1.2.4, default `1` written only when cleared), a
  `TagString` (§5.1.8.1.2.5) / `TagBinary` (§5.1.8.1.2.6) payload enum
  (`MkvSimpleTagValue`), and a `children` list for the spec's
  `recursive: True` nesting — symmetric with the demux-side
  `SimpleTag::children`. Queue-time validation rejects an empty
  `simple_tags` list (§5.1.8.1.2 `minOccurs: 1`), an empty `TagName` at
  any nesting depth (§5.1.8.1.2.1), `TargetTypeValue 0`, and any call
  after `write_header`. Convenience constructors: `MkvTag::global(name,
  value)`, `MkvTagTargets::track(uid)`, `MkvSimpleTag::new(name, value)`
  / `MkvSimpleTag::binary(name, data)`.
- **Cluster `Position` / `PrevSize` hints** (RFC 9559 §5.1.3.2 +
  §5.1.3.3): opt-in via `MkvMuxer::with_cluster_position_hints()`. Every
  Cluster gains a `Position` child (its own Segment Position — the
  element the spec offers as a damaged-stream resync hint) right after
  its `Timestamp`, and every Cluster from the second on gains a
  `PrevSize` child (the previous Cluster's full element size in octets —
  the backward-play jump: a Cluster's start minus its `PrevSize` lands on
  the previous Cluster's ID). Off by default, so muxer output stays
  byte-identical with prior releases. Round-trip tests verify the exact
  offset semantics (including on the surviving Clusters after a damage
  resync); black-box validated against a widely-deployed reader.
- **Front-`Cues` layout** (RFC 9559 §25.3.3 "Optimum Layout with Cues
  at the Front"): opt-in via `MkvMuxer::with_front_cues(reserved_bytes)`.
  `write_header` reserves a caller-sized `Void` between the last
  pre-Cluster master and the first Cluster; `write_trailer` writes the
  finished `Cues` into the slot (filler `Void` over the remainder; a
  1-byte remainder is absorbed by widening the `Cues` size VINT) and
  patches the SeekHead `Cues` entry to it — so seek-aware players get
  the whole index without first seeking to the end of the file. If the
  finished index doesn't fit the reservation, the muxer falls back to
  the ordinary end placement (the `Void` stays, the file stays valid,
  the SeekHead points at the end `Cues`). Conflicts with
  `with_live_streaming` in both directions (§25.3.4: a live stream
  writes no Cues). Works in strict WebM mode (Cues + Void are both
  in-profile). Black-box validated with a widely-deployed prober.
- **SeekHead-expansion `Void`** (RFC 9559 §25.2 "It is RECOMMENDED that
  the first SeekHead element be followed by a Void element to allow for
  the SeekHead element to be expanded"): opt-in via
  `MkvMuxer::with_seek_head_expansion_void(reserved_bytes)`.
  `write_header` writes a `Void` of exactly the requested size (>= 2,
  the smallest encodable `Void`) immediately after the SeekHead, before
  `Info`, so a downstream editor can grow the SeekHead in place —
  §25.2 sizes the reservation "depending on the Tags, Chapters, and
  Attachments elements", hence caller-sized (one extra fixed-width Seek
  entry costs 21 bytes). The muxer itself never grows its SeekHead (all
  six slots are reserved up front), so its own output keeps the `Void`
  intact; the patched SeekPositions still land on their targets with
  the `Void` in between. Conflicts with `with_live_streaming` in both
  directions (§25.3.4 writes no SeekHead). In-profile under strict
  WebM (`Void` is guidelines-Supported).
- **Two-pass `Duration` finalization** (RFC 9559 §5.1.2.10): what every
  non-live muxer does unless `set_duration` supplied the value
  (`MkvMuxer::with_duration_finalization()` now only records the
  intent). `write_header` reserves a
  `Duration`-sized `Void` inside `Info` (at the §5.1.2 element-order
  position) and `write_trailer` patches it in place with the *measured*
  duration — the maximum packet end time (`pts + duration`) across all
  streams — then rewrites the Info `CRC-32` payload over the patched
  body (RFC 8794 §11.3.1; skipped in strict WebM mode where no CRC
  child exists). Failure modes are truthful: a crashed producer (no
  trailer), a zero-packet mux or a measured duration of 0 leaves a
  harmless `Void`, never a bogus duration. Conflicts are rejected in both directions with
  `set_duration` (explicit vs measured) and `with_live_streaming`
  (forward-only output has no known end to patch). Black-box validated:
  a widely-deployed prober reads the patched duration.
- **Livestreaming layout** (RFC 9559 §25.3.4 + §23.2): opt-in via
  `MkvMuxer::with_live_streaming()`. Omits the up-front `SeekHead` and
  writes no `Cues` in `write_trailer` ("SeekHead and Cues are useless" in
  a live stream; §23.2 says a stream with neither at its start SHOULD be
  considered non-seekable — the signal a live producer wants to send).
  Everything other than Clusters still lands before the Clusters, and
  Segment and Clusters keep the unknown size §23.2 mandates (the other
  layouts replace it when the element ends), so the output can be cut
  at any Cluster boundary.
  Combined with `with_cluster_position_hints()`, each Cluster's
  `Position` is written as `0` — the §5.1.3.2 live-stream convention —
  while `PrevSize` stays real. Pairs with the resilient demuxer: a live
  capture cut at an arbitrary byte still demuxes its packet prefix, and
  `seek_to` works through the Cues-less Cluster-Timestamp fallback.
- **§23.2 live tagging** (`MkvMuxer::write_live_tags`): on a
  livestreaming muxer, emits a `Tags` element *between Clusters* ("The
  Tags element can be placed between Clusters each time it is
  necessary"), flushing in-flight laces and ending the open unknown-size
  Cluster. The demux side applies the §23.2 MUST-reset when its walk
  crosses a mid-stream `Tags`: `tags()` is replaced wholesale and the
  tag-derived flat-metadata entries are swapped in place (Info- /
  Chapters- / Attachments-derived metadata untouched), with UID scopes
  resolved against the open-time maps and a leading `CRC-32` validated
  onto `crc_status()`. The same read path surfaces a *trailing* `Tags`
  element placed after the last Cluster — a common Writer layout the
  single-pass open walk never reaches — once the stream is drained.
- WebM profile: `mux::open_webm` pins `DocType="webm"` and rejects any
  stream whose codec isn't VP8/VP9/AV1 video or Vorbis/Opus audio with
  `Error::Unsupported`.
- **Strict WebM element gating** (default on a WebM muxer): emission is
  gated to the WebM guidelines' supported subset (the same table the
  `webm` module scans against), so `webm::scan(output).is_conformant()`
  holds. Queue-time setters whose elements are guidelines-`Unsupported`
  return `Error::Unsupported` naming the element and the opt-out —
  `Attachments`, `TrackOperation`, `TrackTranslate`, the legacy
  `TrackEntry` set, Linked-Segment Info metadata, `MaxBlockAdditionID`,
  `DefaultDecodedFieldDuration` / `TrackTimestampScale`,
  `AttachmentLink`, `ContentCompression` (encryption stays in-profile;
  the signing quartet doesn't), off-profile chapter fields
  (`ChapterFlagHidden` / legacy enabled flag / Medium-Linking pair /
  `ChapterPhysicalEquiv` / `ChapProcess`), and edition / chapter /
  attachment Tag scopes (track + global scopes stay). Emission-level
  gates: Top-Level masters carry no `CRC-32` child (guidelines-
  unsupported), the per-Cluster `Position` hint is suppressed while
  `PrevSize` survives, the chapters `EditionEntry` omits `EditionUID`,
  `BlockGroup` extras (`ReferencePriority` / `CodecState` / reclaimed
  children) are rejected per call, and a queued `SilentTracks` list
  errors at the next Cluster open. `MkvMuxer::with_webm_lenient()`
  restores the full Matroska surface under the `webm` DocType;
  `webm_strict()` reports the mode. Matroska muxers are unaffected.
- **CRC-32 on Top-Level masters** (RFC 8794 §11.3.1, RFC 9559 §6.2):
  the muxer prepends a 6-byte `CRC-32` child (id `0xBF`, fixed size 4,
  little-endian IEEE CRC-32 of the rest of the element's data) to every
  Top-Level master it buffers end-to-end before flushing — `Info`,
  `Tracks`, `Cues`, plus `Chapters` and `Attachments` when those are
  queued. RFC 9559 §6.2 says "all Top-Level Elements of an EBML Document
  SHOULD include a CRC-32 element as their first Child Element," and the
  in-tree demuxer's `validate_top_level_crc` peel-off-leading-CRC rule
  verifies every emitted master round-trips to a matching stored /
  computed pair. `SeekHead` is deliberately not CRC'd — its Cues entry
  is patched in `write_trailer`, which would invalidate any CRC computed
  up front. `Cluster` is not CRC'd: its body is streamed to the sink
  as it is written, and the leading `CRC-32` child would have to be
  known before the first Block.
- **`Video > FlagInterlaced` + `FieldOrder` on write** (RFC 9559
  §5.1.4.1.28.1 + §5.1.4.1.28.2): `MkvMuxer::set_video_interlacing(
  stream_index, FlagInterlaced, Option<FieldOrder>)` queues a per-track
  interlacing hint that lands inside the track's `Video` master at
  `write_header` time, alongside the existing `PixelWidth` /
  `PixelHeight`. The demux-side `FlagInterlaced` / `FieldOrder` enums
  gained `to_raw()` inverses so every Table 3 / Table 4 value
  round-trips, including the `Other(u64)` forward-compat variant on
  both. Spec rules enforced at queue time: the call rejects
  post-`write_header` use, out-of-range `stream_index`, non-video
  tracks, and `FieldOrder` paired with anything other than
  `FlagInterlaced::Interlaced` (the §5.1.4.1.28.2 "If FlagInterlaced is
  not set to 1, this element MUST be ignored" rule applied
  symmetrically on write). Omitting the call leaves both elements
  off-disk so the demuxer materialises the §5.1.4.1.28.1 default `0` /
  §5.1.4.1.28.2 default `2` (Undetermined). Pairs symmetrically with
  the existing `MkvDemuxer::video_interlacing` typed accessor — a
  mux→demux pipeline preserves the interlacing pair bit-exactly.
- **`Video` geometry quartet on write** (RFC 9559
  §5.1.4.1.28.8..§5.1.4.1.28.14):
  `MkvMuxer::set_video_geometry(stream_index, MkvVideoGeometry)` queues a
  per-track hint that lands inside the track's `Video` master at
  `write_header` time, alongside `PixelWidth` / `PixelHeight`. The hint
  carries `PixelCrop{Top,Bottom,Left,Right}` (§5.1.4.1.28.8..11),
  `DisplayWidth` / `DisplayHeight` (§5.1.4.1.28.12 / .13), and
  `DisplayUnit` (§5.1.4.1.28.14). The demux-side `DisplayUnit` enum
  gained a `to_raw()` inverse so every Table 10 value round-trips,
  including the `Other(u64)` forward-compat variant (§27.9 leaves the
  "Matroska Display Units" registry open). Per-element omission rules:
  zero crops stay off-disk (spec default `0`); `DisplayWidth` /
  `DisplayHeight` are written when `Some` and skipped when `None`;
  `DisplayUnit` is written explicitly only for non-`Pixels` values
  (omitting it lets the demuxer materialise the §5.1.4.1.28.14 spec
  default). Spec rules enforced at queue time: rejects post-`write_header`
  use, out-of-range `stream_index`, calls on non-video tracks, and
  `Some(0)` on either `display_width` / `display_height` per the
  §5.1.4.1.28.12 / .13 `range: not 0` pin. Convenience constructors
  `MkvVideoGeometry::cropped(top, bottom, left, right)` (RFC 9559 §11.1
  pillar-box / letterbox shape, no display-size override, `Pixels` unit)
  and `MkvVideoGeometry::aspect_ratio(num, den)`
  (`DisplayUnit::DisplayAspectRatio` + the ratio encoded as
  `DisplayWidth` / `DisplayHeight`) cover the two common shapes. Pairs
  symmetrically with the existing `MkvDemuxer::video_geometry` typed
  accessor — a mux→demux pipeline preserves the quartet bit-exactly,
  including the §5.1.4.1.28.12 / .13 derived-default behaviour when
  display dimensions were omitted on write and `DisplayUnit == Pixels`.
- **`Video > StereoMode` + `AlphaMode` on write** (RFC 9559
  §5.1.4.1.28.3 + §5.1.4.1.28.4):
  `MkvMuxer::set_video_stereo_mode(stream_index, StereoMode)` and
  `MkvMuxer::set_video_alpha_mode(stream_index, AlphaMode)` queue
  per-track hints that land inside the track's `Video` master at
  `write_header` time. The demux-side `StereoMode` and `AlphaMode`
  enums gained `to_raw()` inverses so every Table 5 / Table 6 value
  round-trips, including the `Other(u64)` forward-compat variant on
  both (§27.7 / §27.8 leave the "Matroska Stereo Modes" / "Matroska
  Alpha Modes" registries open). Spec rules enforced at queue time:
  both setters reject post-`write_header` use, out-of-range
  `stream_index`, and calls on non-video tracks. The two settings are
  independent — setting one does not affect the other. Omitting the
  call leaves the element off-disk so the demuxer materialises the
  §5.1.4.1.28.3 default `0` (`Mono`) / §5.1.4.1.28.4 default `0`
  (`None`). Calling `set_video_stereo_mode(_, StereoMode::Mono)` /
  `set_video_alpha_mode(_, AlphaMode::None)` explicitly still writes
  the element on disk — that is the way for a producer to override a
  downstream tool that might infer something else. Pairs symmetrically
  with the existing `MkvDemuxer::video_stereo_mode` /
  `MkvDemuxer::video_alpha_mode` typed accessors.
- **`Video > OldStereoMode` on write** (RFC 9559 §5.1.4.1.28.5, id `0x53B9`):
  `MkvMuxer::set_video_old_stereo_mode(stream_index, OldStereoMode)` queues the
  legacy libmatroska-bug element, written inside the track's `Video` master at
  `write_header` time. This is a **legacy / re-mux-only** surface: the spec
  marks the element `maxver 2` and says a Writer MUST NOT use it for new files
  (modern stereo-3D belongs in `set_video_stereo_mode` or
  `set_track_operation`). It exists solely so a faithful re-mux of a Matroska
  v2 / libmatroska-bug source can round-trip the element the demuxer surfaced
  through `video_old_stereo_mode`. `OldStereoMode::to_raw()` round-trips every
  Table 7 value plus the `Other(u64)` forward-compat variant. Omitting the call
  (the default) keeps the element off-disk — the correct behaviour for every
  modern file. Spec rules enforced at queue time: rejects post-`write_header`
  use, out-of-range `stream_index`, and calls on non-video tracks. Pairs
  symmetrically with `MkvDemuxer::video_old_stereo_mode` — a mux→demux pipeline
  preserves the legacy value bit-exactly. With this, **every element in the
  RFC 9559 element-ID registry is now both read and written**.
- **`Video > UncompressedFourCC` on write** (RFC 9559 §5.1.4.1.28.15):
  `MkvMuxer::set_video_uncompressed_fourcc(stream_index, [u8; 4])`
  queues a per-track FourCC hint that lands inside the track's
  `Video` master at `write_header` time (id `0x2EB524`, `binary`
  type, schema-fixed `length: 4`). The setter takes a `[u8; 4]` array
  directly, so the schema's fixed length is enforced at the type
  system; every byte (including high bytes and `0x00`) is written
  verbatim — the element is `binary`, not `string`, and the muxer
  never interprets the payload as text. Spec rules enforced at queue
  time: the setter rejects post-`write_header` use, out-of-range
  `stream_index`, and calls on non-video tracks. Omitting the call
  leaves the element off-disk so the demuxer's
  `MkvDemuxer::video_uncompressed_fourcc` surfaces `None` —
  §5.1.4.1.28.15 defines no default, and Table 11's `minOccurs=1`
  only fires for `CodecID == "V_UNCOMPRESSED"`, which the muxer does
  not presently emit. Pairs symmetrically with the existing
  `MkvDemuxer::video_uncompressed_fourcc` typed accessor — a
  mux→demux pipeline preserves the four-byte FourCC bit-exactly.
- **`Video > AspectRatioType` on write** (RFC 9559 Appendix A.24,
  reclaimed, id `0x54B3`): `MkvMuxer::set_video_aspect_ratio_type(
  stream_index, u64)` queues a per-track hint that lands inside the
  track's `Video` master at `write_header` time as a plain `uinteger`
  element. The reclaimed appendix documents the element only as
  "Specifies the possible modifications to the aspect ratio" and
  enumerates no values and no default, so the setter takes the raw
  `u64` verbatim — mirroring the demux side, which deliberately
  surfaces it as a raw `Option<u64>` rather than a synthesised enum.
  Per-element omission rule: the element is written only when the
  caller opts in; an explicit `0` is written and round-trips as
  `Some(0)` (distinct from absence, since the appendix defines no
  default). Spec rules enforced at queue time: the setter rejects
  post-`write_header` use, out-of-range `stream_index`, and calls on
  non-video tracks. Omitting the call leaves the element off-disk so
  the demuxer's `MkvDemuxer::video_aspect_ratio_type` surfaces `None`.
  Pairs symmetrically with the existing
  `MkvDemuxer::video_aspect_ratio_type` typed accessor — a mux→demux
  pipeline preserves the raw value bit-exactly. This closes the last
  remaining `Video` sub-element that the demux side read but the mux
  side could not write.
- **`Video > Colour` scalar children on write** (RFC 9559
  §5.1.4.1.28.16, §5.1.4.1.28.17..§5.1.4.1.28.29):
  `MkvMuxer::set_video_colour(stream_index, MkvVideoColour)` queues a
  per-track colour-description hint that lands inside the track's
  `Video` master at `write_header` time as a `Colour` master (id
  `0x55B0`) carrying the eleven scalar children: `MatrixCoefficients`
  / `BitsPerChannel` / `ChromaSubsampling{Horz,Vert}` /
  `CbSubsampling{Horz,Vert}` / `ChromaSiting{Horz,Vert}` / `Range` /
  `TransferCharacteristics` / `Primaries` / `MaxCLL` / `MaxFALL`.
  Convenience constructors `MkvVideoColour::bt709()` (matrix `1` /
  transfer `1` / primaries `1` / broadcast range — the canonical SDR
  HD shape) and `MkvVideoColour::bt2020_pq()` (matrix `9` / transfer
  `16` / primaries `9` / full range / 10 bpc — the canonical HDR10
  shape) cover the two everyday cases; every field can be overridden
  on the returned value for one-off departures. Per-element omission
  rules apply at write time: every scalar that equals its
  §5.1.4.1.28 spec default is left off-disk so the demuxer
  materialises the spec default; every `Option<u64>` (the four
  chroma-subsampling integers + `MaxCLL` / `MaxFALL`) is written
  when `Some(v)` and skipped when `None`. As a result, queueing
  `MkvVideoColour::default()` writes an empty 3-byte `Colour` master
  (id `0x55B0` + size VINT `0x80`), which the demuxer parses into
  `Some(VideoColour::default())` with every getter returning the
  materialised spec default — distinguishable on disk from the
  call-was-omitted case, which keeps the `Colour` master off-disk
  entirely so the demuxer surfaces `None` from `video_colour`. Spec
  rules enforced at queue time: the setter rejects post-`write_header`
  use, out-of-range `stream_index`, and calls on non-video tracks.
  The `Colour > MasteringMetadata` sub-master
  (§5.1.4.1.28.30..§5.1.4.1.28.40, id `0x55D0`) is emitted whenever
  the queued hint carries `mastering_metadata: Some(MkvMasteringMetadata)`;
  inside that master each chromaticity / luminance child
  (`PrimaryRChromaticityX/Y` / `PrimaryGChromaticityX/Y` /
  `PrimaryBChromaticityX/Y` / `WhitePointChromaticityX/Y` /
  `LuminanceMax` / `LuminanceMin`, ids `0x55D1`..`0x55DA`) is written
  as an 8-byte big-endian `f64` only when its own `Option<f64>` slot is
  `Some(v)` — mirroring the per-child omission rules above. A
  `Some(MkvMasteringMetadata::default())` (every slot `None`)
  serialises as an empty 3-byte `MasteringMetadata` master that the
  demuxer parses into `Some(MasteringMetadata::default())`; setting
  `mastering_metadata: None` keeps the entire sub-master off-disk so
  the demuxer surfaces `None` from `mastering_metadata()`. The
  convenience `MkvMasteringMetadata::bt2020_d65_hdr10()` populates the
  ten-child set with BT.2020 primaries + D65 white point + 1000 cd/m²
  peak / 0.005 cd/m² floor — the canonical HDR10 mastering display.
  Pairs symmetrically with the existing `MkvDemuxer::video_colour`
  typed accessor — a mux→demux pipeline preserves every scalar child
  verbatim, including the `Other(u64)` forward-compat variants on each
  of the six enum-typed children, plus every populated
  `MasteringMetadata` chromaticity / luminance child.
- **`Video > Projection` master on write** (RFC 9559 §5.1.4.1.28.41,
  including §5.1.4.1.28.42..§5.1.4.1.28.46):
  `MkvMuxer::set_video_projection(stream_index, MkvProjection)` queues a
  per-track hint that lands inside the track's `Video` master at
  `write_header` time, after the `Colour` master, as a `Projection`
  master (id `0x7670`). The demux-side `ProjectionType` enum gained a
  `to_raw()` inverse so every Table 18 value round-trips, including the
  `Other(u64)` forward-compat variant (§27.15 leaves the registry open).
  Per-element omission rules: `ProjectionType` is written only for
  non-`Rectangular` types (the §5.1.4.1.28.42 default `0` stays off-disk);
  each `ProjectionPose{Yaw,Pitch,Roll}` child is written as an 8-byte
  big-endian `f64` only when non-zero (the §5.1.4.1.28.44..46 default
  `0.0` stays off-disk); `ProjectionPrivate` (the verbatim ISOBMFF box
  body — `equi` / `cbmp` / `mshp`) is written only when `Some(_)` and is
  never interpreted by the muxer. Queueing `MkvProjection::default()`
  writes an empty `Projection` master that the demuxer parses into
  `Some(Projection::default())`; omitting the call keeps the master
  off-disk so the demuxer surfaces `None`. Convenience constructors
  `MkvProjection::equirectangular(private)` (the 360°-VR shape) and
  `MkvProjection::rotated(roll_degrees)` (the §5.1.4.1.28.46 worked
  example) cover the two common shapes. Spec rules enforced at queue
  time: rejects post-`write_header` use, out-of-range `stream_index`, and
  calls on non-video tracks. Pairs symmetrically with the existing
  `MkvDemuxer::video_projection` typed accessor — a mux→demux pipeline
  preserves the projection record (type, pose, and verbatim
  `ProjectionPrivate` payload) bit-exactly.
- **TrackEntry audience flags on write** (RFC 9559
  §5.1.4.1.6..§5.1.4.1.11):
  `MkvMuxer::set_track_audience_flags(stream_index, MkvTrackAudienceFlags)`
  queues a per-track hint whose six `Option<bool>` slots — `forced`
  (`FlagForced`, id `0x55AA`), `hearing_impaired` (`FlagHearingImpaired`,
  id `0x55AB`), `visual_impaired` (`FlagVisualImpaired`, id `0x55AC`),
  `text_descriptions` (`FlagTextDescriptions`, id `0x55AD`), `original`
  (`FlagOriginal`, id `0x55AE`), `commentary` (`FlagCommentary`, id
  `0x55AF`) — land directly inside the `TrackEntry` (the elements sit on
  `TrackEntry` itself, not in a sub-master) at `write_header` time, after
  `FlagLacing`, in numerical-id order. Per-element omission rule: each
  `Some(v)` slot writes the element explicitly as `0` / `1`; each `None`
  slot stays off-disk. For `FlagForced` (the only one with a spec
  default), omission and `Some(false)` decode identically (`false`) but
  differ on disk — the explicit write is the way to override a
  downstream tool. For the five default-less `minver: 4` flags the
  distinction is semantic: omission decodes as `None` while `Some(false)`
  round-trips as `Some(false)`, preserving the §5.1.4.1.7..§5.1.4.1.11
  "set to 1 *if and only if* …" explicit-zero signal. Unlike the
  `set_video_*` family there is **no track-type restriction** — the spec
  carries all six elements on every `TrackEntry`, so audio / video /
  subtitle tracks all accept the call (mirroring the demux side, which
  surfaces a record for every track). The muxer already pins
  `DocTypeVersion` to `4`, so emitting the `minver: 4` elements never
  violates the declared document version. Convenience constructors
  `MkvTrackAudienceFlags::forced_subtitle()` /
  `hearing_impaired_track()` / `visual_impaired_track()` /
  `commentary_track()` cover the common single-flag shapes. Rejects
  post-`write_header` use and out-of-range `stream_index`. Pairs
  symmetrically with the existing `MkvDemuxer::track_audience_flags`
  typed accessor — a mux→demux pipeline preserves every explicit flag,
  including the `Some(false)`-vs-absent distinction.
- **Per-Block `BlockAdditions` on write** (RFC 9559 §5.1.3.5.2 +
  §5.1.4.1.16): `MkvMuxer::write_packet_with_additions(&packet,
  &[MkvBlockAddition])` emits the packet as a `BlockGroup` (§5.1.3.5)
  instead of a `SimpleBlock` — `Block` (frame bytes, unlaced; any
  pending same-track lace is flushed first so Block order is
  preserved), `BlockAdditions` with one `BlockMore` per addition in
  slice order (each writing `BlockAdditional` verbatim and `BlockAddID`
  only when it differs from the §5.1.3.5.2.3 default `1`),
  `BlockDuration` (§5.1.3.5.3) when the packet carries a duration (a
  `SimpleBlock` could not have carried it), and `ReferenceBlock`
  (§5.1.3.5.5) when the packet is not a keyframe (a plain `Block` has
  no KEY flag bit; keyframe-ness is the element's absence — the
  relative value points at the track's most recently written Block,
  falling back to the spec-sanctioned `0` "reference unknown" when
  there is none). Prerequisite: declare the track's maximum id via
  `MkvMuxer::set_max_block_addition_id(stream_index, max)` before
  `write_header` — it lands as the `MaxBlockAdditionID` TrackEntry
  element, and `write_packet_with_additions` rejects an undeclared
  stream (§5.1.4.1.16's default `0` means "no BlockAdditions for this
  track"), a `BlockAddID` of `0` (range "not 0"), an id above the
  declared maximum, and duplicate ids within one call (§5.1.3.5.2.3
  uniqueness MUST) — all before any byte is written. An empty
  additions slice degrades to plain `write_packet` behaviour
  (`BlockMore` is mandatory inside the master, so an empty
  `BlockAdditions` would be malformed). The convenience constructor
  `MkvBlockAddition::codec_defined(data)` covers the `BlockAddID = 1`
  shape (e.g. WebM alpha — pair with `set_video_alpha_mode`). Pairs
  symmetrically with the new `MkvDemuxer::block_additions` /
  `max_block_addition_id` typed accessors — a mux→demux pipeline
  preserves every addition byte-for-byte, plus the packet's keyframe
  flag and duration.
- **Full `BlockGroup` child set on write** (RFC 9559 §5.1.3.5.4–§5.1.3.5.7):
  `MkvMuxer::write_packet_with_block_group(&packet, &BlockGroupOptions)`
  wraps a packet in a `BlockGroup` carrying any combination of
  `BlockAdditions`, an explicit multi-`ReferenceBlock` list (§5.1.3.5.5),
  `ReferencePriority` (§5.1.3.5.4, written only when non-zero),
  `CodecState` (§5.1.3.5.6) and `DiscardPadding` (§5.1.3.5.7), emitted in
  §5.1.3.5 order, plus the reclaimed DivX trick-track / old-lacing children
  (RFC 9559 Appendix A.3..A.14): `block_virtual` (`BlockVirtual`),
  `reference_virtual` (`ReferenceVirtual`), `slices` (a `Vec<TimeSlice>`
  emitted as one `Slices` master, each `TimeSlice` built via
  `TimeSlice::from_fields`), and `reference_frame` (`ReferenceFrame::from_fields`).
  The write-side mirror of `MkvDemuxer::block_group_meta`
  — a mux→demux round-trip preserves every child value, including an empty
  `TimeSlice` (the on-disk element count is preserved). A group needing
  no additions skips the `MaxBlockAdditionID` requirement.
- **`SilentTracks` on write** (RFC 9559 Appendix A.1 / A.2):
  `MkvMuxer::set_next_cluster_silent_tracks(&[track_numbers])` queues a
  `SilentTrackNumber` list for the next Cluster the muxer opens (drained
  after one Cluster to match the element's per-Cluster scope);
  `MkvMuxer::track_number(stream_index)` maps a stream index to its
  on-wire `TrackNumber`.
- Opt-in **block lacing** on write (RFC 9559 §5.1.4.5.5, §10.3):
  `MkvMuxer::with_block_lacing(LacingMode::{Xiph,Ebml,FixedSize})`
  before `write_header` aggregates same-track, same-keyframe-status
  consecutive audio frames (up to 8 per Block, never crossing a cluster
  boundary) into a single laced `SimpleBlock`. Only the first frame of a
  lace has a timestamp (§10.3.5) and readers place the rest one
  `DefaultDuration` apart, so a frame joins a lace only on an audio
  track whose `DefaultDuration` is a whole number of ticks
  (`set_track_timing`) and only when it sits exactly that far after the
  previous one; video, subtitles, tracks without `DefaultDuration`, a
  21.33 ms AAC frame and any frame off the grid get a Block of their
  own. Every timestamp therefore survives a laced copy. Default stays
  `LacingMode::None` (one frame per Block, `FlagLacing = 0`) for
  byte-identical back-compat. When lacing is on, the muxer writes
  `TrackEntry.FlagLacing = 1`, sets the LACING bits in the
  SimpleBlock flags byte to the requested mode, and encodes the
  per-frame size header (Xiph 255-additive octets,
  EBML signed-VINT deltas, or no header for fixed-size). For
  fixed-size mode, a frame whose size differs from the buffered run
  flushes the lace and starts a new one. Demuxer side already
  handles all three modes — the new write path completes the
  round-trip in-tree.
- **`Audio` master children on write** (RFC 9559 §5.1.4.1.29,
  §5.1.4.1.29.1..§5.1.4.1.29.4):
  `MkvMuxer::set_track_audio(stream_index, MkvTrackAudio)` queues a
  per-track hint that lands inside the track's `Audio` master (id
  `0xE1`) at `write_header` time. The muxer already derives a minimal
  `Audio` master from the stream's `StreamInfo` (`sample_rate` →
  `SamplingFrequency`, `channels` → `Channels`, sample-format bit width
  → `BitDepth`); this hint lets a caller override those derived children
  **and** supply the one child the `StreamInfo`-derived path cannot
  express: `OutputSamplingFrequency` (id `0x78B5`, §5.1.4.1.29.2), the
  Spectral Band Replication (SBR) output rate the demux-side
  `track_audio` / `TrackAudio::is_sbr()` accessor already reads back.
  Per-field rule: a `Some(v)` overrides the `StreamInfo`-derived child;
  a `None` defers to the `StreamInfo` value (and for
  `output_sampling_frequency`, simply omits the element). Children that
  resolve to nothing stay off-disk so the demuxer materialises the
  §5.1.4.1.29.1 default `8000.0` / §5.1.4.1.29.3 default `1` (mono);
  `BitDepth` has no spec default, so its absence surfaces as `None`. The
  convenience constructor `MkvTrackAudio::sbr(core)` produces the
  canonical HE-AAC pair (`core`, `2*core`). Spec range checks enforced
  at queue time: `SamplingFrequency` / `OutputSamplingFrequency` ranged
  `> 0x0p+0` (a `Some(v)` `<= 0.0` / non-finite is rejected),
  `Channels` / `BitDepth` ranged `not 0` (a `Some(0)` is rejected).
  Track-type restriction mirrors the demux side (which returns `None`
  for non-audio tracks): the setter rejects non-`Audio` streams plus
  post-`write_header` use and out-of-range `stream_index`; repeated
  calls are last-write-wins; the read-back
  `MkvMuxer::track_audio(stream_index)` accessor returns the queued hint
  pre-`write_header`. Pairs symmetrically with the existing
  `MkvDemuxer::track_audio` typed accessor — a mux→demux pipeline
  preserves every supplied child bit-exactly, including the
  `OutputSamplingFrequency` SBR signal.
- **`TrackEntry` timing trio on write** (RFC 9559
  §5.1.4.1.13..§5.1.4.1.15): `MkvMuxer::set_track_timing(stream_index,
  MkvTrackTiming)` queues a per-track hint whose three `Option` slots —
  `default_duration` (`DefaultDuration`, id `0x23E383`),
  `default_decoded_field_duration` (`DefaultDecodedFieldDuration`, id
  `0x234E7A`), and `track_timestamp_scale` (`TrackTimestampScale`, id
  `0x23314F`) — land directly inside the `TrackEntry` (no gating master) at
  `write_header` time, after `MaxBlockAdditionID`. Per-field omission rule:
  each `Some(v)` writes the element explicitly, each `None` stays off-disk
  (the demuxer surfaces `None` for the two durations and materialises the
  §5.1.4.1.15 `TrackTimestampScale` default `1.0`). There is no track-type
  restriction — the spec carries all three on every `TrackEntry`. Spec
  range checks enforced at queue time: the two durations are ranged `not 0`
  (a `Some(0)` is rejected) and `TrackTimestampScale` is ranged `> 0x0p+0`
  (a non-finite / non-positive `Some(v)` is rejected); the setter also
  rejects post-`write_header` use and out-of-range `stream_index`. The
  convenience constructor `MkvTrackTiming::from_frame_rate(fps)` rounds
  `1e9 / fps` to the nanosecond `DefaultDuration` interval (rejecting
  non-finite / non-positive fps). Repeated calls are last-write-wins; the
  read-back `MkvMuxer::track_timing(stream_index)` accessor returns the
  queued hint pre-`write_header`. Pairs symmetrically with the new
  `MkvDemuxer::track_timing` typed accessor — a mux→demux pipeline
  preserves every supplied child bit-exactly, including the
  `DefaultDuration`-derived nominal frame rate.
- **`TrackEntry` identity / selection on write** (RFC 9559 §5.1.4.1.18 /
  .19 / .20 / .23 / .4 / .5 / .12 / .24):
  `MkvMuxer::set_track_identity(stream_index, MkvTrackIdentity)` queues a
  per-track hint whose eight `Option` slots — `name` (`Name`, id `0x536E`),
  `codec_name` (`CodecName`, id `0x258688`), `language` (`Language`, id
  `0x22B59C`), `language_bcp47` (`LanguageBCP47`, id `0x22B59D`),
  `flag_enabled` (`FlagEnabled`, id `0xB9`), `flag_default` (`FlagDefault`,
  id `0x88`), `flag_lacing` (`FlagLacing`, id `0x9C`), and `attachment_link`
  (`AttachmentLink`, id `0x7446`) — land directly inside the `TrackEntry` (no
  gating master) at `write_header` time. Per-field omission rule: each
  `Some(v)` writes the element explicitly, each `None` stays off-disk (the
  demuxer materialises the §default `1` for the three selection flags and
  `None` for the strings / link). The `language` slot, when `Some`, overrides
  the `StreamInfo`-derived `Language`; the `flag_lacing` slot, when `Some`,
  overrides the muxer's auto-derived `FlagLacing`. Per §5.1.4.1.20, when both
  `language` and `language_bcp47` are `Some` the muxer writes only
  `LanguageBCP47` (the spec says `Language` MUST be ignored when BCP-47 is
  present), mirroring the `TagLanguageBCP47` handling. There is **no
  track-type restriction** — the spec carries all eight on every
  `TrackEntry`. Spec checks enforced at queue time: `attachment_link` is
  ranged `not 0` (a `Some(0)` is rejected, §5.1.4.1.24); an empty `Name` /
  `CodecName` / `Language` / `LanguageBCP47` string is rejected; plus
  post-`write_header` use and out-of-range `stream_index`. Convenience
  constructors `MkvTrackIdentity::named(name)` /
  `MkvTrackIdentity::language_bcp47(lang)` / `MkvTrackIdentity::non_default()`
  cover the common shapes; a read-back `MkvMuxer::track_identity(stream_index)`
  returns the queued hint pre-`write_header`. Pairs symmetrically with the new
  `MkvDemuxer::track_identity` typed accessor — a mux→demux pipeline preserves
  every supplied element, including the BCP-47 precedence and the
  explicit-`0`-vs-absent flag distinction.
- **`TrackOperation` on write** (RFC 9559 §5.1.4.1.30):
  `MkvMuxer::set_track_operation(stream_index, MkvTrackOperation)` queues a
  per-track *virtual-track* recipe that lands as a `TrackOperation` master
  (id `0xE2`) directly inside the carrying `TrackEntry` (sibling to
  `Video` / `Audio`) at `write_header` time. `MkvTrackOperation` carries a
  `combine_planes: Vec<MkvTrackPlane>` (`TrackCombinePlanes`,
  §5.1.4.1.30.1 — each `MkvTrackPlane` pairs a 0-indexed source
  `stream_index` with a `TrackPlaneType`, §5.1.4.1.30.4) and a
  `join_tracks: Vec<usize>` (`TrackJoinBlocks`, §5.1.4.1.30.5). Each
  plane / join reference's stream index is resolved to the source track's
  on-disk `TrackUID` at write time — the symmetric inverse of the demux
  side, which resolves each `TrackPlaneUID` (§5.1.4.1.30.3) /
  `TrackJoinUID` (§5.1.4.1.30.6) back to a stream index. The demux-side
  `TrackPlaneType` enum gained a `to_raw()` inverse so every Table 20
  value (`LeftEye` / `RightEye` / `Background`) round-trips, including the
  `Other(u64)` forward-compat variant (§27.17 leaves the "Matroska Track
  Plane Types" registry open). Both operation kinds may coexist on one
  track. Convenience constructors `MkvTrackOperation::stereo_3d(left,
  right)` (the canonical left/right-eye 3D recipe) and
  `MkvTrackOperation::join(streams)` cover the two common shapes. Spec
  rules enforced at queue time: rejects post-`write_header` use,
  out-of-range `stream_index`, an empty operation (`TrackCombinePlanes` /
  `TrackJoinBlocks` exist only to carry references), and any plane / join
  reference pointing at a non-existent stream (the `TrackPlaneUID` /
  `TrackJoinUID` "not 0" pins fall out of the stream-index→`TrackUID`
  mapping). Unlike the `set_video_*` family there is no track-type
  restriction — the spec carries `TrackOperation` on every `TrackEntry`,
  so a `TrackJoinBlocks` audio virtual track is accepted. Omitting the
  call keeps the master off-disk so the demuxer surfaces `None` from
  `track_operation`. Pairs symmetrically with the existing
  `MkvDemuxer::track_operation` typed accessor — a mux→demux pipeline
  preserves every plane (with its type) and every join reference — and
  the demuxer can now *re-apply* the written structures
  (`set_apply_track_operations`, see the Demuxer section): a muxed
  stereo-3D file synthesises its virtual stream with correct per-packet
  plane roles, a muxed join synthesises the merged stream, and the muxed
  virtual track seeks through the muxer's own emitted Cues via the §18.8
  union (`tests/mux_track_operation_apply.rs`, including a
  `schema::validate` zero-findings pin on TrackOperation-carrying
  output).
- **`TrackTranslate` on write** (RFC 9559 §5.1.4.1.27):
  `MkvMuxer::set_track_translates(stream_index, Vec<MkvTrackTranslate>)` queues
  zero or more chapter-codec track-mapping masters that land directly inside the
  carrying `TrackEntry` (after the `TrackOperation` / `ContentEncodings` masters)
  at `write_header` time, in slice order. Each `MkvTrackTranslate` carries the
  mandatory `track_id` (`TrackTranslateTrackID`, binary, written verbatim — its
  format is defined by the chapter codec, not by Matroska) and `codec`
  (`TrackTranslateCodec`, Table 31), plus zero or more `edition_uids`
  (`TrackTranslateEditionUID`, an empty list meaning "all editions using the
  codec"). Unlike the `set_video_*` family there is **no track-type
  restriction** — the spec carries `TrackTranslate` on every `TrackEntry`. Spec
  rules enforced at queue time: rejects post-`write_header` use, out-of-range
  `stream_index`, an empty `track_id` (`minOccurs: 1`), and a zero
  `TrackTranslateEditionUID` ("not 0"). Calling with an empty slice clears any
  previously-queued mappings; repeated calls are last-write-wins. The
  convenience constructor `MkvTrackTranslate::new(track_id, codec)` covers the
  all-editions shape. Omitting the call keeps every master off-disk so the
  demuxer surfaces an empty `track_translates` slice. Pairs symmetrically with
  the new `MkvDemuxer::track_translates` typed accessor — a mux→demux pipeline
  round-trips every mapping field-for-field.
- **Reclaimed Appendix-A `TrackLegacy` on write** (RFC 9559 Appendix
  A.16..A.27 + A.28..A.32): `MkvMuxer::set_track_legacy(stream_index,
  MkvTrackLegacy)` queues the historical `TrackEntry`-level legacy elements —
  `CodecSettings` / `CodecInfoURL` / `CodecDownloadURL` / `CodecDecodeAll`
  codec-description metadata, the `MinCache` / `MaxCache` / signed `TrackOffset`
  cache-and-offset hints (A.16..A.18), the `GammaValue` / `FrameRate` floats
  (A.25 / A.26, written inside the `Video` master) and `ChannelPositions`
  binary (A.27, written inside the `Audio` master), the ordered `TrackOverlay`
  fallback list, and the DivXTrickTrack pairing quintet — which land inside the carrying `TrackEntry`
  (after the `TrackTranslate` masters) at `write_header` time. Only populated
  fields reach the disk: an absent field (`None` / empty `Vec`) keeps its
  element off-disk, so the demuxer observes the same absence. The appendix
  specifies no defaults, so a `Some(0)` `decode_all` / `trick_track_flag` is
  written as an explicit `0` distinct from omission. Spec rules enforced at
  queue time: rejects post-`write_header` use, an out-of-range `stream_index`,
  and a `TrickTrackSegmentUID` / `TrickMasterTrackSegmentUID` whose length is
  not the canonical 16 bytes (a `SegmentUUID` is a 128-bit value). Calling with
  an all-absent record clears the queue; repeated calls are last-write-wins.
  Pairs symmetrically with the `MkvDemuxer::track_legacy` typed accessor — a
  mux→demux pipeline round-trips every populated field verbatim.
- **Linked-Segment `Info` on write** (RFC 9559 §5.1.2.1..§5.1.2.8 + Section 17):
  `MkvMuxer::set_segment_linking(SegmentLinking)` queues the Linked-Segment
  metadata that lands inside the `Info` master at `write_header` time, in the
  §5.1.2 element order (before `TimestampScale`): `SegmentUUID` (§5.1.2.1),
  `SegmentFilename` (§5.1.2.2), `PrevUUID` (§5.1.2.3), `PrevFilename`
  (§5.1.2.4), `NextUUID` (§5.1.2.5), `NextFilename` (§5.1.2.6), every
  `SegmentFamily` (§5.1.2.7), and every `ChapterTranslate` (§5.1.2.8 —
  `ChapterTranslateID` + `ChapterTranslateCodec` + zero or more
  `ChapterTranslateEditionUID`). The setter takes the **same** demux-side
  `SegmentLinking` record `MkvDemuxer::segment_linking()` produces, so a
  mux→demux pipeline round-trips every UID / filename / family / translate
  field byte-for-byte — the Segment-level twin of the `set_track_translates`
  surface. Spec rules enforced at queue time (before any byte is written):
  rejects post-`write_header` use; an off-length UID (§5.1.2.1 / .3 / .5 / .7
  are all `length: 16`); a `PrevUUID` / `NextUUID` equal to `SegmentUUID`
  (§5.1.2.3 / .5 "MUST NOT be equal"); a `ChapterTranslate` without the
  REQUIRED `SegmentFamily` (§5.1.2.7 usage note); and an empty
  `ChapterTranslateID` (§5.1.2.8.1, `minOccurs: 1`). The read-only
  `segment_linking()` accessor exposes the queued record before sealing. An
  all-default record (or omitting the call) writes nothing — the common
  standalone Segment, which the demuxer surfaces as an empty `SegmentLinking`.
- **`Info` metadata on write** (RFC 9559 §5.1.2.11 / §5.1.2.12):
  `MkvMuxer::set_title(impl Into<String>)` writes the Segment `Title`
  (§5.1.2.12, the general name), and `MkvMuxer::set_date_utc_ns(i64)` writes
  the Segment `DateUTC` (§5.1.2.11) as signed nanoseconds since the Matroska
  epoch (2001-01-01T00:00:00 UTC — the `date` element type), at a fixed 8-byte
  on-disk width. `MkvMuxer::set_date_utc_unix_secs(i64)` is a convenience that
  rebases a Unix timestamp onto that epoch (a pre-2001 instant produces a
  negative, still-valid `DateUTC`). Both elements land in the `Info` master in
  §5.1.2 element order (after `TimestampScale`, before `MuxingApp`) and
  round-trip onto the demuxer's flat metadata view under the `"title"` /
  `"date"` keys (the latter formatted back to ISO-8601). All three setters
  reject post-`write_header` use; omitting them writes neither element.
  `MkvMuxer::set_duration(std::time::Duration)` writes the Segment `Duration`
  (§5.1.2.10, id `0x4489`) — the total Segment length as a `float` in
  `TimestampScale` ticks (= ms at the muxer's fixed 1 ms scale) — into the
  `Info` body between `TimestampScale` and `DateUTC`, inside the CRC-validated
  master. The muxer never auto-derives it: `Cluster`s stream with the
  unknown-size VINT and the `Info` master is sealed with its `CRC-32` at
  header time, so a trailer patch would invalidate that CRC — a caller that
  knows the total length ahead of time supplies it, and it round-trips through
  the demuxer's `duration_micros()`. The §5.1.2.10 `> 0x0p+0` range is
  enforced (a zero or non-finite length is rejected); omitting the call keeps
  `Duration` off-disk (the demuxer surfaces `None`).
- **`ContentEncodings` on write** (RFC 9559 §5.1.4.1.31):
  `MkvMuxer::set_track_content_encodings(stream_index, ContentEncodings)`
  queues a per-track transformation chain that lands as a
  `ContentEncodings` master (id `0x6D80`) directly inside the carrying
  `TrackEntry` at `write_header` time. The setter takes the **same**
  demux-side `ContentEncodings` record `MkvDemuxer::content_encodings`
  produces, so a mux→demux pipeline round-trips the whole chain
  element-for-element. Each `ContentEncoding` writes `ContentEncodingOrder`
  (§5.1.4.1.31.2), `ContentEncodingScope` (§5.1.4.1.31.3), and the
  `ContentEncodingType`-keyed sub-master: `ContentCompression`
  (§5.1.4.1.31.5 — `ContentCompAlgo` + `ContentCompSettings`, the latter
  written only when non-empty) or `ContentEncryption` (§5.1.4.1.31.8 —
  `ContentEncAlgo`, `ContentEncKeyID` when non-empty, the nested
  `ContentEncAESSettings > AESSettingsCipherMode` written only on AES, and
  the reclaimed content-signing quartet (RFC 9559 Appendix A.33..A.36 —
  `ContentSignature` / `ContentSigKeyID` / `ContentSigAlgo` /
  `ContentSigHashAlgo`) carried by the demux-side `ContentSigning` record,
  each of whose four children is written only when its `Option` slot is
  `Some` so an empty `ContentSigning` adds no bytes and round-trips to
  `None` on every field).
  The demux-side `ContentCompAlgo` / `ContentEncAlgo` / `AesCipherMode`
  enums gained `to_raw()` inverses so every Table 23 / 24 / 26 value
  round-trips, including each `Other(u64)` forward-compat variant (§27.2 /
  §27.3 / §27.4 leave the registries open). The container is a pure
  carrier — it does **not** compress or encrypt the frame bytes; the
  caller hands `write_packet` payloads already matching the declared
  chain. Spec rules enforced at queue time (before any byte is written):
  rejects post-`write_header` use, out-of-range `stream_index`, an empty
  chain (`ContentEncoding` is `minOccurs: 1`), a duplicate
  `ContentEncodingOrder` (§5.1.4.1.31.2 "MUST be unique"), a zero
  `ContentEncodingScope` (§5.1.4.1.31.3 "not 0"), an
  `AESSettingsCipherMode` paired with a non-AES `ContentEncAlgo` (Table 25
  forbids it), and a zero `AESSettingsCipherMode` (§5.1.4.1.31.12 "not 0").
  Chain steps are written ascending by order on disk; the demuxer re-sorts
  into descending decode order on read, so either layout parses
  identically. Omitting the call keeps the master off-disk so the demuxer
  surfaces `None` from `content_encodings`. Pairs symmetrically with the
  existing `MkvDemuxer::content_encodings` typed accessor.
- **Matroska v5 write surface — explicit opt-in, `DocTypeVersion 5`
  auto-declared** (staged `post-rfc9559-elements.md`; the conservative
  default is "write none of them"): the demux-side v5 surface is
  mux-symmetric, but only when the caller queues it —
  `MkvMuxer::set_edition_displays(Vec<MkvEditionDisplay>)` writes the
  `EditionDisplay` masters into the single emitted `EditionEntry`
  (rejected at `write_header` when no chapters are queued —
  `EditionEntry` needs a `ChapterAtom`, and silent dropping is not an
  option; `EditionLanguageIETF` tags are validated printable-ASCII at
  queue time), `MkvChapter::skip_type` writes `ChapterSkipType`,
  `MkvTrackAudio::emphasis` writes `Emphasis`, and
  `MkvTagTargets::block_add_id_values` writes the non-zero
  `TagBlockAddIDValue` selectors (zeros are wildcards expressed by
  omission, mirroring the UID lists). Queuing any of them flips the
  emitted EBML header from `DocTypeVersion 4` to `5` (the v5 draft rule:
  files carrying `minver: 5` elements MUST declare 5+);
  `DocTypeReadVersion` stays `2` — every v5 element the muxer can emit
  is skippable by an older Reader. `Emphasis` queued as `NoEmphasis`
  behaves like omission on disk and does **not** force v5 (the staged
  note: emitting `Emphasis=0` needlessly upgrades an otherwise-v4 file).
  Closed enumerations are enforced at queue time (`Reserved` /
  unassigned `Emphasis` values and `ChapterSkipType` 8+ are rejected —
  the restrictions bind writers; readers degrade). All four surfaces are
  rejected on a WebM muxer with **no lenient opt-out** — none of the six
  is a WebM element (`ChapterSkipType` carries an explicit `webm="0"`
  marker) and `DocTypeVersion 5` is undefined for the `webm` DocType.
  The full mux→demux round trip and the muxer-output schema validation
  (zero findings, v5 header) are pinned in `tests/mux_v5_elements.rs`.

### WebM-profile conformance (`webm` module)

- **Guidelines support table** (`webm::webm_element_support(id) ->
  WebmSupport`): the staged WebM container guidelines tabulate, element
  by element, whether a WebM reader supports it. The table is
  transcribed by Element ID — 250 rows: 137 `Supported`, 109
  `Unsupported`, 4 `Deprecated` (`BlockVirtual` / `TimeSlice` /
  `LaceNumber` / `FrameRate`). Elements newer than the table (e.g. the
  `Projection` master, `LanguageBCP47`, `BlockAdditionMapping`) return
  `Unlisted`. Every guideline row is keyed to a concrete ID: the 11
  rows naming elements RFC 9559 dropped without a registry entry (the
  old Signature family, `EditionFlagHidden`, `ChapterTrack`,
  `ChapterTrackNumber`) are keyed via the staged legacy-element-ID
  mapping and classify `Unsupported` exactly as the guidelines say —
  the guidelines' `ChapterTrackNumber` row is the schema's
  `ChapterTrackUID` (same ID `0x89`; its payload has always been a
  TrackUID, so the schema renamed it without reassigning the ID).
- **Whole-file conformance scan** (`webm::scan(reader) ->
  WebmConformanceReport`): a pure structural EBML walk (headers +
  master descent, leaf bodies skipped — O(file) time, O(depth) memory,
  allocation bounded on hostile input) that classifies every element
  occurrence, capturing the `DocType`, per-status occurrence counts,
  every `Unsupported` / `Deprecated` occurrence with its absolute
  offset (capped at 4096 findings), the distinct `Unlisted` IDs, and
  the offset of the first structurally-unwalkable byte if the document
  is damaged (unknown-size on a non-Segment/Cluster master, a child
  overrunning its parent, a torn header). `is_conformant()` gives the
  headline verdict: `DocType == "webm"`, zero `Unsupported` /
  `Deprecated` occurrences, clean walk — `Unlisted` is informational
  only. Unknown-size Segment and Cluster walk with the same
  sibling-termination rule the demuxer uses, so live-streaming layouts
  scan fine. `tests/webm_conformance.rs` pins the table shape, the
  conformant / off-profile verdicts with exact finding offsets, and the
  hostile shapes (every-truncation-point sweep, 4000-deep nesting,
  findings flood, arbitrary-byte soup).

### Machine-readable element schema (`schema` module)

- **Full schema table** (`schema::SCHEMA`, `schema::element_def(id)`):
  the staged IETF CELLAR EBML Schema for Matroska (`ebml_matroska.xml`)
  transcribed as 262 `ElementDef` rows — per element: name, schema
  path, derived parent ID, EBML type, `minOccurs` / `maxOccurs`,
  verbatim `range` / `length` / `default` constraint strings, the
  `minver` / `maxver` version window (the 43 `maxver: 0` rows are the
  RFC 9559 "Reclaimed" set; `is_deprecated()` reads the window), the
  `recursive` / `recurring` / `unknownsizeallowed` structural markers,
  and the `webmproject.org` WebM-usability extension marker (133 rows
  carry it). A superset of the RFC 9559 registry: the six post-RFC
  `minver: 5` elements and the legacy chapter elements are present;
  the removed Signature family is absent by design (its recognition
  lives in `ids` + the demuxer). `schema::EBML_SUPPLEMENT` adds the
  RFC 8794 EBML-header elements and the `Void` / `CRC-32` globals so
  `element_def` resolves everything a well-formed document carries.
  `tests/schema_census.rs` pins the table shape, every row's
  path/parent consistency, both directions of the `ids.rs`
  cross-census, and the corroboration between schema `webm` markers
  and the guidelines support table (zero marker-vs-Unsupported
  conflicts; exactly three explainable Supported-without-marker rows).
- **Whole-document validator** (`schema::validate(reader) ->
  SchemaReport`): a pure structural walk (O(file) time, O(depth)
  memory, leaf reads bounded at 8 bytes) that checks every element
  occurrence against the table — identity (`UnknownId`,
  informational), placement (`WrongParent`, with recursion and the
  `Void` / `CRC-32` globals exempt), type shape + `length` attributes
  (`BadLength`: uint/int over 8 octets, float not 0/4/8, date not
  0/8, `SeekID` 4, UUIDs 16), decoded-value `range` constraints
  (`OutOfRange`, full schema range grammar incl. C hex-floats),
  occurrence counts per parent instance (`TooManyOccurrences`, and
  `MissingMandatory` for `minOccurs >= 1` children with no declared
  default on cleanly-walked masters), the RFC 8794 first-child rule
  for `CRC-32` (`MisplacedCrc32`), `unknownsizeallowed` gating
  (`UnknownSizeNotAllowed`), the version window (`Deprecated` +
  `VersionMismatch` against the header's `DocTypeVersion`,
  informational), and the Matroska-v5 `ChapterSkipType` nesting rule
  (`ChapterSkipTypeNesting`, violation — a nested `ChapterAtom`
  repeating its nearest ancestor's skip value; checked with a
  dedicated ancestor-aware pass per top-level atom, transitive across
  atoms that omit the element and independent of where the parent's
  own `ChapterSkipType` sits among its children). The removed legacy
  Signature family classifies
  `KnownLegacy` (informational, masters descended) rather than
  `UnknownId`, per the staged mapping doc's recognise-and-skip
  recommendation. `is_valid()` = zero violations + clean walk;
  findings carry absolute offsets, capped at 4096 with exact
  counters. The in-tree muxer's own output validates with zero
  violations and zero informational findings — pinned in CI
  (`tests/schema_validate.rs`, 16 tests, including a no-panic sweep
  over byte soup and every truncation prefix).

### Codec ID mapping (`codec_id` module)

Matroska `CodecID` string <-> oxideav `CodecId`. Both directions are
implemented for roundtrip:

- Audio: `A_FLAC`, `A_OPUS`, `A_VORBIS`, `A_AAC` (+ `MPEG4/LC` /
  `MPEG2/LC` aliases), `A_MPEG/L3`, `A_MPEG/L2`, `A_MPEG/L1`, `A_AC3`,
  `A_EAC3`, `A_DTS`, `A_TRUEHD`, `A_MLP`, `A_ALAC` (CodecPrivate = the
  24-byte `ALACSpecificConfig`, passed as stored).
- PCM: `A_PCM/INT/LIT`, `A_PCM/INT/BIG` and `A_PCM/FLOAT/IEEE` name a
  coding and byte order; the track's `BitDepth` selects the codec id —
  `pcm_u8` / `pcm_s16le` / `pcm_s24le` / `pcm_s32le`, `pcm_s16be` /
  `pcm_s24be` / `pcm_s32be`, `pcm_f32le` / `pcm_f64le` — and the muxer
  always writes that `BitDepth`. (Up to 0.0.12 every `A_PCM/INT/LIT`
  track read as `pcm_s16le` whatever its depth.)
- Video: `V_VP8`, `V_VP9`, `V_AV1`, `V_MPEG4/ISO/AVC`,
  `V_MPEGH/ISO/HEVC`, `V_MPEG4/ISO/ASP` (also `SP` / `AP` on read; the
  CodecID as read stays on `params.tag` and is written back),
  `V_MPEG4/MS/V3`, `V_MPEG1`, `V_MPEG2`, `V_MJPEG`, `V_PRORES`,
  `V_FFV1`, `V_THEORA`, `V_DIRAC`, `V_SNOW`, and `V_UNCOMPRESSED`
  (`rawvideo`; the layout is the track's `UncompressedFourCC`).
- `V_PRORES` Blocks hold a ProRes frame from `frame_header()` on; the
  demuxer puts the `frame_size` / `'icpf'` head (SMPTE RDD 36 §5.1)
  back so a packet is a whole `frame()`, and the muxer removes it.
- Compatibility modes (demux): `V_MS/VFW/FOURCC` resolves through the
  BITMAPINFOHEADER `biCompression` FourCC and `A_MS/ACM` through the
  WAVEFORMATEX `wFormatTag` (the SubFormat's legacy tag for
  WAVE_FORMAT_EXTENSIBLE) — whichever codec claims that FourCC / tag
  in the registry, as the AVI demuxer resolves it; the header is
  stripped from `extradata` and the wire identity kept in
  `params.tag`. Unclaimed tracks surface as `mkv:vfw:<FOURCC>` /
  `mkv:acm:0xHHHH` (PCM / A-law / µ-law / `FFV1` / 24-bit `BI_RGB`
  map without a registry).
- Subtitle: `S_TEXT/UTF8` (subrip), `S_TEXT/SSA`, `S_TEXT/ASS`,
  `S_TEXT/WEBVTT`, the WebM carriage `D_WEBVTT/SUBTITLES` / `CAPTIONS` /
  `DESCRIPTIONS` / `METADATA` (codec id `webvtt`, the CodecID kept on
  `params.tag`; a Block is the cue identifier line, the cue settings
  line, then the payload), `S_TEXT/USF`, `S_VOBSUB` (DVD), `S_HDMV/PGS` /
  `S_HDMV/TEXTST` (Blu-ray), `S_DVBSUB`, `S_KATE`. Subtitle tracks
  surface with `MediaType::Subtitle`; their payload bytes pass through
  unchanged.

Unknown MKV codec IDs fall back to a pass-through `mkv:<raw-id>` form
so the demuxer never hides an unrecognised track.

**What the muxer writes** (`codec_id::plan_track_codec`, decided when
the muxer is opened):

1. the native CodecID above (the list is symmetric: every id the
   demuxer maps, the muxer writes, `V_THEORA` included);
2. a `CodecTag::Matroska` the stream carries, verbatim;
3. a demuxer placeholder back to the id it was read under —
   `mkv:<CodecID>` verbatim, `mkv:vfw:<FOURCC>` / `mkv:acm:0xHHHH`
   through the compatibility track with that FourCC / tag — so a remux
   of a track no codec claimed is lossless;
4. `V_MS/VFW/FOURCC` (CodecPrivate = 40-byte `BITMAPINFOHEADER` +
   extradata) for Cinepak (`CVID`), HuffYUV (`HFYU`), Lagarith (`LAGS`),
   24-bit `BI_RGB` (`rgb24`), and any video stream tagged with a FourCC;
   `A_MS/ACM` (CodecPrivate = `WAVEFORMATEX` + `cbSize` extradata) for
   `pcm_s64le` / A-law / µ-law and any audio stream tagged with a
   `wFormatTag`.

A `CodecTag::Matroska` naming one of the CodecIDs kept on read (the
`D_WEBVTT/*` and `V_MPEG4/ISO/*` ids) comes before rule 1, provided it
still maps to the stream's codec id.

Not mapped, for want of a staged description of their CodecPrivate /
Block layout (they read as `mkv:<CodecID>` and remux losslessly):
`A_TTA1`, `A_WAVPACK4`, `A_REAL/*`, `V_REAL/*`, `V_QUICKTIME`,
`A_QUICKTIME`.

Anything else is refused with `Error::Unsupported` at open — earlier
releases wrote an unregistered `X_<codec id>` that no reader resolved
(files carrying one still read back as `<codec id>`). Pinned by the
64-row mux → demux → remux matrix in `tests/codec_id_matrix.rs`; the
MJPEG / 24-bit PCM / A-law files it writes decode identically to their
sources in `ffmpeg`.

### Mid-stream shape changes

A Matroska track header (`CodecID`, `CodecPrivate`, `PixelWidth` /
`PixelHeight`, `SamplingFrequency`, `Channels`, `BitDepth`) states one
shape for the whole Segment; RFC 9559 §23.2 places a change of codec or
resolution at a Segment boundary. The core `Muxer` contract has no
in-band parameters event — a `Frame::StreamParams` stops at the encoder
(which re-configures or returns `Error::Unsupported`), and `Packet`
carries no shape — so this muxer writes every track header from the
`StreamInfo` it was opened with and cannot detect a later change. A
caller that follows a shape change must finish this file
(`write_trailer`) and open a new muxer for the new shape; the muxer
never rewrites a header to match.

### Probes + registration

- Registers both `"matroska"` and `"webm"` with the container registry.
- Extensions: `.mkv`, `.mka`, `.mks` -> `matroska`; `.webm` -> `webm`.
- Probe scoring: DocType=webm scores 100 on `probe_webm` and 0 on
  `probe_matroska` (so `.mkv` never masquerades as `webm`). DocType=
  matroska scores 100 on `probe_matroska` and 0 on `probe_webm`. Files
  with an ambiguous DocType fall through to the matroska entry.

## Black-box interoperability matrix

`tests/foreign_matrix.rs` runs when `ffmpeg` and `ffprobe` are installed
(it skips otherwise; `mpv` adds a second reader). Everything is
generated in a temporary directory.

**Foreign → ours, 129 files, 129 pass.** The black-box muxer writes every
codec it will put in Matroska / WebM — 38 video rows (H.264 with and
without B-frames, HEVC 8 / 10 bit, AV1, VP8, VP9, MPEG-4 Part 2,
MPEG-1 / 2, Motion JPEG, FFV1 levels 1 / 3, ProRes, the HuffYUV family
and 14 more through `V_MS/VFW/FOURCC`, `V_QUICKTIME`, `V_UNCOMPRESSED`,
raw BGR) and 41 audio rows (AAC LC / HE / 5.1, MP3, MP2, AC-3, E-AC-3,
DTS, Opus mono / 5.1, Vorbis, FLAC 16 / 24 bit / 8 channels / 96 kHz,
ALAC, TTA, WavPack, TrueHD, MLP, every native PCM layout, 64-bit PCM,
A-law, µ-law, four `A_MS/ACM` codecs, RealAudio 14.4) — plus 7 WebM rows
(VP8 / VP9 / AV1 with Vorbis / Opus, live, DASH, VP8 and VP9 alpha in
`BlockAdditional`), 36 layout rows (Cues at the end / moved to the front
/ in reserved space, live, piped, CRC-32 off, three Cluster size limits,
four Cluster time limits, start at −0.5 s / 10 s / 1 h, VFR, 60 fps,
29.97 fps, 1 frame, 1 audio packet, 2 minutes, 33×17, 1080p, four
tracks with languages / titles / flags, HDR colour, sample aspect ratio,
interlaced, stereo 3D, trimmed Opus, chapters, an attachment) and 7 text
subtitle rows (SRT, ASS, SSA, plain text, WebVTT in Matroska and WebM,
SRT next to video). Per track, this crate's reading is compared with the
black-box reader's: packet count, payload size and CRC-32, timestamp,
key flag, duration, codec id, dimensions, sample rate, channels,
language, extradata. Every track is then sought, on the resilient path,
to six targets from before its first packet to past its last — whatever
index the file has (Cues at the end, at the front, none on the live and
piped rows): the landing must be the track's last key frame at or before
the target and the track's next packet that key frame. Where the reader
reports something the file does
not contain, the row says so and states what is checked instead: key
flags the reader forces on (H.261, H.263, VC-2), extradata it
synthesises (MPEG-1 / 2, TTA, the EXTENSIBLE extension), payloads it
rebuilds (WavPack, WebVTT), timestamps before zero, and two
`V_QUICKTIME` rows it cannot read at all.

**Ours → foreign, 884 copies, 884 pass.** Each file the reader can read
is demuxed and muxed back in every writer mode — file with the index at
the end, index at the front, live, a Cluster every 100 ms, a Cluster
every 2000 bytes, laced audio, a copy through the `Demuxer` / `Muxer`
traits alone, and the WebM profile for WebM sources. The black-box
reader must report the same packets (timestamp, duration, key flag,
size, CRC-32) and stream parameters for the copy as for the source and
print nothing on its warning channel (a live Segment's "duration
estimated" notice is the one exception: §23.2 gives a live Segment no
Duration); this crate must read the copy back to the same packets (and,
on the two container rows, the same chapters, title and attachment);
the black-box muxer must accept the file-mode copy as input and its
stream copy of it must still hold the source's packets (the chain
foreign → ours → foreign); and the second reader must play the
file-mode and WebM copies and exit cleanly.

`tests/interop_pins.rs` pins each defect the matrix found on small
files built in the test, without the tools.

**Strict players, r497.** A second matrix asks what a browser needs.
20 sources from the black-box encoder (VP9 / VP8 / AV1 with Opus or
Vorbis, Opus alone at 2.5 / 20 / 60 ms frames, 5.1 Opus, two audio
tracks, 29.97 fps, 0.5 s to 10 minutes; H.264 with AAC or AC-3, FLAC,
MP2) are copied through this crate in seven writer modes (file, index
at the front, live, a Cluster every 100 ms, a Cluster every 2000
bytes, laced audio, trait-only copy), as Matroska and — for WebM
sources — as WebM, each with the key-frame flag of every audio packet
left as read and cleared: 504 files. Each is read by `ffprobe` (packets
and stream parameters equal to the source's, no warnings), decoded by
`ffmpeg` from the start and from three seek points (no warnings), and
every WebM-source file (420) is played in headless Chrome 158 from a
local page: metadata, playback, five seeks (50 %, 90 %, 10 %, 99 %, 0)
with playback resuming after each. Then the layout of each file is
checked directly:

| layout finding | files before | after |
|---|---|---|
| audio Block stored as a non-key frame | 238 | 0 |
| video key frame in the middle of a Cluster, after dependent frames | 236 | 0 |
| Cluster timestamps going backwards | 200 | 0 |
| a Cluster of one Block in mid-file | 130 | 0 |
| WebM `Cues` listing audio next to video | 120 | 0 |
| any of the above | 408 of 504 | 0 |

The readers themselves were lenient: before the fixes 497 of the 504
files already passed all three (the seven failures were the AAC copies,
whose cleared key flags the reader reports as stored), and Chrome 158
played every file, including those with unflagged Opus — the reported
refusal of such a file ("demuxer seek failed", Chrome 157) did not
reproduce here. After: 504 of 504.
`tests/random_access_tracks.rs` and `tests/mux_key_frame_clusters.rs`
pin the layout rules without the tools. The r497 muxer is today's
`KeyFramePlacement::Guideline`; the default changed in r498 (next
section).

### Packet placement, measured (r498)

Where does an established muxer put Clusters and Blocks? One was
available on the test machine (`ffmpeg` 9.0.1; no second one was
installed), and it was asked for 43 files, e.g.

```
ffmpeg -f lavfi -i testsrc2=size=160x120:rate=25:duration=20 \
       -f lavfi -i sine=frequency=440:sample_rate=48000:duration=20 \
       -c:v libvpx-vp9 -g 50 -keyint_min 50 -c:a libopus out.webm
```

across VP9 / H.264 / Motion JPEG / FFV1 video with Opus (2.5, 20,
60 ms frames) / AAC / AC-3 / FLAC / PCM audio as Matroska and WebM; key
frames every 1, 12, 25, 50, 100, 250 and 500 frames; 25, 29.97 and
60 fps; three reordered frames; audio alone, video alone, subtitles
alone, SubRip and WebVTT next to video, two audio tracks; `-live 1`,
output to a pipe (`-f matroska pipe:1`), `-dash 1`,
`-cluster_time_limit` and `-cluster_size_limit`. Thresholds were then
located with stream copies (`ffmpeg -i in.mkv -c copy out.mkv`) of
synthetic files with chosen packet sizes. The written files were read
with `examples/layout_report.rs` (one line per file: Clusters, key
frame positions, Block order, offsets, index; `--blocks` lists every
Block).

| | the measured muxer | this crate before r498 | this crate now (default) |
|---|---|---|---|
| Block order | the order the packets reach the muxer (decode order for reordered video); nothing is moved | same | same |
| packets kept back | one: the most recent audio packet, until the next packet arrives — also with `-live 1` and on a pipe | every audio packet since the last video packet (64 at most), none in the live layout | one, as measured |
| a video key frame starts a Cluster | when the open Cluster holds more than 4 KiB (4092 bytes: no; 4097: yes), whether or not dependent frames precede it; so every frame of an all-key track over 4 KiB, and none while a Cluster is still small | after any dependent frame of its track; never on an all-key track | as measured |
| audio ahead of the key frame in its Cluster | the one packet that arrived directly before it (0 or 1 Block, whichever audio track, overlapping the key frame or not) | every held audio frame still sounding at the key frame, up to 4 Blocks in the matrix | as measured |
| Cluster budgets | 5 s and 5 MiB; 1 s and 32 KiB with `-live 1` or on a pipe; applied to the arriving packet, the waiting audio packet opening the new Cluster | 5 s and 5 MB in every layout, applied to the Block being written | 5 s and 5 MB (RFC 9559 §25.1); 1 s and 32 KiB live; applied as measured |
| Block before its Cluster's Timestamp | negative offset (a video frame behind the audio packet that opened the Cluster; reordered frames) | same | same |
| audio and subtitle Blocks | all key frames | same | same |
| subtitle Blocks | `BlockGroup` with `BlockDuration`, in arrival order | same | same |
| Cluster sizes | known, also on a pipe (a Cluster is written when complete) | known in files, unknown-size in the live layout (§23.2) | unchanged |
| `Cues` | with video: video key frames and every subtitle Block, no audio, in both DocTypes; audio alone: one entry per Cluster; `CueRelativePosition` on every entry; none with `-live 1` or on a pipe | WebM as measured; Matroska adds an audio entry every 500 ms (§22.1), audio alone likewise; none live | unchanged |

Then the placement was compared directly: each of 37 files (the 20
sources of the strict-player matrix and 17 of the files above) was
stream-copied by the measured muxer and copied by `examples/remux`,
and the two Cluster lists (Timestamp, Block count, first Block of every
Cluster) compared.

| mode | identical Cluster lists, before | now | key frames in mid-Cluster: measured / now |
|---|---|---|---|
| file | 8 of 37 | 37 of 37 | 0 / 0 |
| live | 1 of 37 | 35 of 37 | 12 / 13 |
| a Cluster every 100 ms | 4 of 37 | 37 of 37 | 262 / 262 |
| a Cluster every 2000 bytes | 4 of 37 | 28 of 37 | 361 / 363 |

The lists that still differ are cut by a byte budget in both files at
Blocks whose stored size differs by a few bytes (the measured muxer
re-wraps some Blocks as `BlockGroup`s and counts a `CRC-32` this crate
does not write into Clusters).

The strict-player matrix again (504 files, same recipe as above; this
round's sources are 16 WebM and 4 Matroska files, and the layout is
counted by `examples/layout_report.rs`):

| | before r498 (= `Guideline`) | now (default) |
|---|---|---|
| audio Block stored as a non-key frame | 0 | 0 |
| WebM `Cues` listing audio next to video | 0 | 0 |
| video key frame in mid-Cluster after dependent frames | 0 | 116 files: 20 of 72 live, 46 of 72 with a Cluster every 100 ms, 50 of 72 with a Cluster every 2000 bytes; 0 of 288 in the four other modes |
| key frames first in their Cluster / behind audio only / in mid-Cluster | 1506 / 8630 / 0 | 48 / 7890 / 2198 |
| most Blocks ahead of a key frame at a Cluster start | 4 | 4 (two audio tracks, 100 ms budget) |
| a Cluster of one Block in mid-file (small budgets) | 42 | 14 |
| Cluster timestamps going backwards (reordered video, small budgets) | 2 | 4 |
| `ffprobe`: packets and parameters equal to the source's, no warnings | 504 | 504 |
| `ffmpeg`: decode from the start and three seek points, no warnings | 504 | 504 |
| headless Chrome 158, local page: metadata, playback, five seeks | 420 of 420 (the r497 run; not repeated) | 448 of 448 WebM-source files; the 60 without a Duration (live) play and offer no seek range |

The key frames inside Clusters are where the measured muxer leaves
them under the same budgets (table above): a key frame does not close
a Cluster of 4 KiB or less. `KeyFramePlacement::Guideline` keeps the
left column for callers that want every key frame at a Cluster start.
`tests/mux_key_frame_clusters.rs` pins both placements without the
tools.

What the matrix found is listed under `[Unreleased]` in the changelog.
Not covered, because the local tools produce none: Theora (no encoder
in this build), bitmap subtitles (PGS, VobSub, DVB), laced Blocks and
EBML / fixed-size lacing written by another muxer, `ContentEncodings`,
ordered chapters, and files written by a second muxer.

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

## What's NOT implemented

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
  sides (see the `ContentEncodings` entries below). The container surfaces and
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

## Conformance census

`tests/rfc9559_element_census.rs` transcribes the full RFC 9559 Table 53
"Matroska Element IDs" registry — 250 named entries (43 of them
`Reclaimed`), the 4 all-ones `Reserved` placeholders excluded — and
cross-checks `src/ids.rs` in CI, both directions: every registry element
has a const, and every numeric const is a registry entry, one of the 13
RFC 8794 EBML-header / EBML-global IDs, one of the six staged post-RFC
Matroska v5 elements (`EditionDisplay` / `EditionString` /
`EditionLanguageIETF` / `ChapterSkipType` / `Emphasis` /
`TagBlockAddIDValue` — no RFC and no IANA row define them; provenance
pinned in `post-rfc9559-elements.md`), or one of the 12 documented
legacy exceptions — `ChapterFlagEnabled` (`0x4598`) plus the
legacy-element-ID mapping set (`EditionFlagHidden` `0x45BD`,
`ChapterTrack` `0x8F`, `ChapterTrackUID` `0x89`, and the eight-element
Signature family under `SignatureSlot` `0x1B538667`), all of which
Matroska dropped before RFC 9559 without carrying the IDs forward but
historical files still carry. Const names must agree with the
registry's Element Names, no `Reserved` ID may be defined, and every ID
must sit inside the Section 27.1 valid VINT ID classes. The census is
what backs the "every element in the RFC 9559 element-ID registry is
read and written" claim.

## Live streams, growing files, concatenated Segments

`tests/streaming_shapes.rs` builds each of these from the element
definitions and pins what the demuxer does with it.

- **Unknown sizes.** A Segment and its Clusters may all carry the
  unknown-size VINT (RFC 9559 §23.2); an unknown-size Cluster inside a
  bounded Segment ends at the next Top-Level element or at the Segment
  end. `Void` and stray `CRC-32` elements are stepped over at every
  level of the tree.
- **A file that is still being written.** When the Segment (or the
  Cluster being read) has the unknown size and the input stops partway
  through an element, `next_packet` reports a clean `Error::Eof`, steps
  back to the start of that element, and exposes its offset through
  `MkvDemuxer::incomplete_tail()`. A later `next_packet` re-measures the
  input and carries on, so a reader following a growing capture gets
  every packet exactly once (pinned by feeding a live-layout mux to the
  demuxer 1, 3, 7 and 64 bytes at a time, and by cutting it at every
  byte). `open` succeeds as soon as the track headers are there, before
  the first Cluster exists. A bounded Cluster cut short in a bounded
  Segment is still an error on the strict path (that is damage, not a
  running writer); the resilient path keeps its prefix as before.
- **Concatenated Segments** (RFC 9559 §4.5 / §23.2, RFC 8794 §9). When
  another Matroska / WebM EBML Document follows the Segment — after its
  declared end, or as the EBML Header that ends an unknown-size Cluster
  — the packet walk continues into it. Each later Segment's timestamps
  are converted from its own `TimestampScale` to the stream time base
  (the first Segment's scale, nearest tick) and shifted to start where
  the previous Segment ended (its `Duration` when declared, else the
  furthest packet end). Its tracks map onto the first Segment's streams
  by `TrackType` + `CodecID`, the same `TrackNumber` first; a mapped
  stream's `StreamInfo` takes the new picture size / sample rate /
  channel count / codec configuration record and
  `stream_params_generation()` moves. A track with no matching stream is
  not handed out. `segments()` lists every document met (offsets, scale,
  start on the timeline, track map) and `current_segment()` says which
  one the walk is in. Seeks address the first Segment; reading on from
  there walks the same chain again with every Segment keeping its place.
  A following EBML Document of another DocType ends the stream.
- **Lacing** (§10.3). All three kinds de-lace; the frames of a lace are
  spaced by `BlockDuration / frames` when the BlockGroup has one, else
  by the track's `DefaultDuration` (frame `i` at `i` × the duration in
  nanoseconds, rounded once — not `i` × a rounded tick count, which
  drifts on a 21.33 ms frame), else they share the Block's timestamp
  (the lace says no more). A one-frame lace is read as the one
  frame it describes. A track's `DefaultDuration` is also the packet
  duration of Blocks that state none; Block timestamps are always taken
  as written. A lace whose sizes do not fit the Block is refused — on
  the resilient path that costs the one Block (`DamageKind::DamagedBlock`),
  the next element of the same Cluster is read normally.

## Seek landing

`seek_to(stream, pts)` lands on the last key frame of that track at or
before the target and returns that key frame's timestamp; a target
before the track's first key frame lands on the first. A track the
`Cues` do not list — the audio and subtitle tracks of the many files
that index their video track only — is sought through the other tracks'
`CuePoint`s: they name the Cluster, and the key-frame pass below finds
the track's own frame in it (up to 0.0.12 such a seek was refused). The index gets
the reader close — a `CuePoint` (trust-but-verified on the resilient
path), or without usable `Cues` the Cluster search — and then Block
headers are read forward from that landing up to the target, payloads
stepped over and nothing queued, remembering the track's last key
frame. That closes the three gaps an index landing leaves: an index
that lists one key frame per Cluster and track when the Cluster holds
several, a Cluster search that knows only Cluster Timestamps, and a
Cluster that starts in the middle of a group of pictures. When no key
frame lies between the landing and the target, the search starts again
from an earlier index landing — 1, 2, 4, ... ticks back, then from the
first Cluster — judging progress by where a pass starts in the file,
not by the Timestamp the index reports (Clusters may share one). A
`CuePoint` that names garbage, a truncated Block or a frame that is not
a key frame is thereby corrected rather than handed out. The work is
bounded at 65 536 elements per seek; a search that ends without an
answer (a track with no key frame, the budget spent) leaves the index
landing in place. From the landing on, `next_packet` returns the file's
packets in storage order.

`tests/seek_exact.rs` checks this exhaustively — every track, every
target tick from before the first packet to past the last — on
self-muxed files with the index at the end, at the front, and absent,
with Clusters cut every few Blocks, every 100 ms, and at the default
budget, a video track with one key frame in eight and reordered
timestamps, an all-key-frame audio track and a sparse subtitle track —
plus the two shapes the `mux_roundtrip` fuzz target found: Clusters
sharing a Timestamp, with the key frame in the earlier one.

The extra reads are a few per Block between the index landing and the
target. A transport that bills every positioned read can keep the
index-level landing with
`MkvDemuxer::set_seek_precision(SeekPrecision::Index)`: one jump for a
`Cues` seek, ~log2(Clusters) probes without `Cues`, at the price of a
landing that may precede the key frame or start inside a group of
pictures.

Priming and trim reach a consumer two ways. `CodecDelay` and
`SeekPreRoll` are listed in `metadata()` as `track:<stream>:codec_delay_ns`,
`track:<stream>:priming_samples` (audio, at the stream's sample rate)
and `track:<stream>:seek_pre_roll_ns` when the file states a non-zero
value, next to the typed `TrackCodecTiming` (`priming_samples(rate)`,
`seek_pre_roll_samples(rate)`). `DiscardPadding` stays on
`block_group_meta()` (`trim_samples(rate)` gives the samples to drop
from the start and the end of the Block). `PacketFlags::discard` is set
only on a Block with `DiscardPadding` and a `BlockDuration` of 0: the
RFC does not say whether `BlockDuration` counts the padding, and writers
store the duration left after the trim (a last 20 ms Opus packet with
13.5 ms of padding carries `BlockDuration` 7), so "padding at least as
long as the duration" does not mean "nothing to play".

## Packet timestamps and `CodecDelay`

RFC 9559 §11.2: "When a CodecDelay element is set, its value MUST be
subtracted from each Block timestamp of that track." A packet's `pts` /
`dts` are therefore the Block timestamp minus the track's `CodecDelay`
(rounded to the nearest tick of the stream time base) — the time the
frame is played at. The first packets of an Opus / AAC / MP3 track
usually come out slightly negative: content the decoder needs but that
is not played. `seek_to` targets and landings are in the same terms.
The muxer is the inverse: a Block is stamped `pts + CodecDelay` for a
track written with a `CodecDelay` (Opus from the `OpusHead` pre-skip, or
`set_track_codec_timing`), so the `pts` a caller writes is the `pts`
any reader reports.

`MkvDemuxer::set_timestamps_as_written(true)` and
`MkvMuxer::set_timestamps_as_written(true)` switch either side to the
Block timestamps as stored (what releases up to 0.0.12 did). Tracks
without `CodecDelay` are the same in both readings. `Cues`, chapter and
`BlockGroup` records always speak Block timestamps.

## Robustness

`tests/injection_robustness.rs` pins eighteen attacker-shaped byte
patterns against the open / `next_packet` / `seek_to` / `attachment_data`
surface: a `skip` helper that previously cast `u64 as i64` and could
seek the reader *backwards* on a forged `Size` field; demux-open
rejection of an empty input, an EBML-magic with a truncated header, an
oversize EBML-header `Size`, oversize `DocType` / `CodecID` / `TagString`
strings, and a `Segment` declared size that runs past EoF; cluster-time
handling of an oversize `SimpleBlock`, a Xiph-laced `SimpleBlock` whose
declared sub-frame sizes overrun the body, and a fixed-laced
`SimpleBlock` with `n_frames = 5` over an empty payload; on-demand
`attachment_data` short-read on a forged 4 GiB `FileData` size and a
forged 2 GiB `FileName`; an out-of-range `CueRelativePosition` in
`seek_to`; a 4000-level-deep nested `SimpleTag` chain that must parse
without a stack overflow (the §5.1.8.1.2 `recursive` depth cap), a
name-less nested `SimpleTag` that must be dropped (§5.1.8.1.2.1
`minOccurs: 1`) while its named parent survives; and an inline
fuzz-corpus replay of five malformed seed shapes. All checks land as
standard `cargo test` targets so a regression on any one surfaces in CI
without waiting for a fuzz cycle.

`tests/damage_resilience.rs` pins the resilient Reader's recovery
decisions end-to-end: clean-file parity with the strict path (zero
`DamageEvent`s), Cluster-stream resync past a corrupt Cluster header and
past a forged `SimpleBlock` size, an every-truncation-point sweep
asserting each cut of a multi-cluster file yields a packet *prefix* and
a clean `Error::Eof` (never a panic, never a non-Eof error), the
known-size-Segment-past-EoF clamp with its `SegmentTruncated` event,
damaged-`Tags` / damaged-`Cues` master skips, the unrecoverable-tail
drop, and the Cues-less seek fallback (including across an unknown-size
Cluster). `tests/mux_live_streaming.rs` re-runs the cut-anywhere prefix
property over the §25.3.4 live layout.

`tests/ebml_walker_property.rs` adds deterministic property-style coverage
for the EBML element walker (RFC 8794) that backs the whole demuxer — a
seeded splitmix64 PRNG drives ~100k generated cases per run (no
`proptest`/`quickcheck` dependency): VINT `write_vint`↔`read_vint`
round-trips with `min_width` honoured across the full 56-bit range, the
unknown-size sentinel at every width, `read_element_header` round-trips, a
sequential `read_element_header` + `skip` walk that recovers every element
id and lands exactly on the buffer end, and a no-panic / no-backward-seek
guarantee over arbitrary byte streams and every prefix of a well-formed
tree.

## Throughput

`cargo bench --bench throughput` (dependency-free; medians) self-muxes
two shapes and times each stage: an A/V file with large video Blocks
(40 KiB, 30 per second) interleaved with small audio Blocks (160 bytes
every 20 ms) — 120 s, 9600 packets, 141.6 MiB — and an audio-only file
cut into one Cluster per Block, 200 000 Clusters, with the `Cues` at
the end, at the front, or absent.

**Where the time went.** A counting reader / writer around the file
showed, before any change:

| stage | calls to the file | time inside those calls |
|-------|-------------------|-------------------------|
| demux, A/V file | 9.7 reads + 2.0 seeks per packet | 76 % |
| demux, one Block per Cluster | 16 reads + 10 seeks per packet | 90 % |
| open, 200 000 CuePoints | 4.0 M reads + 2.2 M seeks | 92 % |
| mux, A/V file | 1 write + 1 position query per packet | 73 % |
| mux, one Block per Cluster | 4 writes + 3 position queries per packet | 89 % |

Parsing was never the cost: every octet group of an element ID or size,
every "where am I?", every hop over a `Void` was its own system call.
What was left after that, on the demux side, was copying each Block
twice (element body into a buffer, then the frame out of it) — and, for
files whose Clusters state their size (the muxer here writes them
open-ended; most other writers do not), reading every Cluster twice:
the check for a leading `CRC-32` child loaded the whole Cluster body
into memory before looking at its first byte.

**What changed.** The demuxer reads through a window of the input held
in memory and tracks the position itself (4 KiB after a jump, doubling
to 64 KiB while reads stay sequential, so a seek probe does not pull in
a whole window); the muxer collects output in a 64 KiB buffer and
tracks the write position. An unlaced Block's payload is read from the
input straight into the buffer the packet owns — one copy, and none
after it — and is written from the caller's packet without passing
through an intermediate buffer. Blocks of streams the consumer
deselected with `set_active_streams` are stepped over unread. The
`CRC-32` check looks at the first child (16 bytes at most) and only
when there is a checksum reads the body — in pieces, never held whole,
through a CRC that consumes eight bytes per step. After:
1.3 reads per packet on the A/V file, 0.005 reads per packet at one
Block per Cluster, 96 reads to open the 200 000-CuePoint file.

**Before → after** (aarch64 macOS, SSD, a machine shared with other
builds: each figure is the median of three runs of the bench, each run
itself a median of three, the two versions interleaved; packets/s in
brackets):

| stage | before | after | |
|-------|--------|-------|---|
| demux ← file, A/V | 71.0 ms, 1994 MiB/s (135 k) | 15.6 ms, 9077 MiB/s (615 k) | 4.6× |
| demux ← memory, A/V | 15.2 ms (632 k) | 4.8 ms (2.0 M) | 3.2× |
| demux ← file, one Block per Cluster, Cues at the end | 4291 ms (47 k) | 76.4 ms (2.6 M) | 56× |
| demux ← file, one Block per Cluster, no Cues | 1909 ms (105 k) | 33.5 ms (6.0 M) | 57× |
| demux ← file, A/V, sized Clusters | 82.9 ms (116 k) | 14.7 ms (653 k) | 5.6× |
| demux ← file, A/V, sized Clusters each with a `CRC-32` | 395 ms (24 k) | 102 ms (94 k) | 3.9× |
| open, 200 000 CuePoints at the end | 2302 ms | 44.4 ms | 52× |
| open, 200 000 CuePoints at the front | 2077 ms | 42.0 ms | 50× |
| open, no Cues | 0.06 ms | 0.01 ms | |
| mux → file, A/V | 54.6 ms, 2593 MiB/s (176 k) | 35.5 ms, 3989 MiB/s (270 k) | 1.5× |
| mux → memory, A/V | 21.7 ms (442 k) | 13.1 ms (733 k) | 1.7× |
| mux → file, one Block per Cluster, Cues at the end | 1613 ms (124 k) | 137 ms (1.46 M) | 12× |
| mux → file, one Block per Cluster, live layout | 1582 ms (126 k) | 353 ms (567 k) | 4.5× |

The muxed bytes are identical before and after in all four files (the
bench prints an FNV-1a fingerprint of each; `tests/io_paths.rs` checks
that no output buffer size changes a byte in any layout). The live
layout gains less because it hands the sink every packet as soon as it
is written — one write per packet is its contract. A checksummed
Cluster still costs a second pass over its bytes (that is what checking
it means); the pass is now the CRC's speed, about 1.6 GiB/s here, and
holds 64 KiB instead of the Cluster. The open time with
an index is now the parse of the index itself (about 0.2 µs per
CuePoint); without one, open reads the track headers and nothing else.

**The trade-off.** The window and the buffer are 64 KiB each. The
muxer's buffer is adjustable: `MkvMuxer::with_output_buffer(0)` writes
every element through as before (one write per element, a position
query per Block), for a sink that must see each element at once in a
non-live layout. The default is the faster one.

### Seeks, measured (r494)

The bench also times `seek_to` plus the first packet after it: 2000
targets in a fixed pseudo-random order over the file, resilient path.
Same machine, shared with four other builds; medians of three bench
runs.

| file | index | before | after | |
|------|-------|--------|-------|---|
| A/V, 141.6 MiB, 24 Clusters | Cues | 76 µs | 71 µs | |
| A/V, 141.6 MiB, 24 Clusters | none (live layout) | 10 146 µs | 105 µs | 97× |
| one Block per Cluster, 200 000 Clusters | Cues | 62–69 µs | 1.8–2.1 µs | 33× |
| one Block per Cluster, 200 000 Clusters | none | 490 µs | 226 µs | 2.2× |

What was wrong, worst first:

- **Without Cues, every seek searched the file again**, and the last
  step — from the Cluster below the target to the one after it — read
  that whole Cluster looking for the next Cluster ID when Clusters have
  no size (a live capture: megabytes per seek). The demuxer now keeps a
  map of the Clusters it has met (found by seeks, or passed by the
  packet walk — at most 65 536 entries, about 3 MiB), with their
  neighbours, so a later seek starts from the nearest known Clusters
  and often needs no read at all; and the last step walks the Cluster's
  children (a header read and a hop each) instead of reading its body.
  On a 194 MiB live capture with 5-second Clusters of 22 KiB frames, a
  first seek reads 10–17 MiB (it was 15–26 MiB) and a repeat of it
  0.1–1.7 MiB (it was 15–26 MiB again). The walk is one small read per
  Block; `SeekPrecision::Index`, the mode for transports that bill each
  positioned read, keeps the few large reads instead.
- **With Cues, every seek scanned the whole index**: a linear pass over
  the entries of all tracks to find the track's last entry at or before
  the target. The entries are sorted by (track, time); three binary
  searches do it. 200 000 CuePoints: 62 µs → 2 µs per seek.
- The muxer indexed one key frame per Cluster and track. RFC 9559 §22.1
  asks for every video key frame, every subtitle frame, and audio "once
  every 500 milliseconds at most"; it now writes that, so a reader that
  seeks by the index alone lands on the right key frame instead of the
  first of a 5-second Cluster.

A `CRC-32`-checked Cluster costs a second pass at the CRC's speed; that
pass now takes sixteen bytes per step instead of eight (74 → 68 ms on
the 141.6 MiB file with every Cluster checksummed, about 2.5 GiB/s for
the checksum itself).

Throughput elsewhere is where the previous round left it (this round's
medians, same bench: mux → file 26–29 ms, demux ← file 10–13 ms, demux
← memory 3.4–4.4 ms, open with 200 000 CuePoints 24–27 ms); the sized
Clusters and the measured `Duration` cost one 8-byte patch per Cluster
and two at the end. Peak memory for a full copy of a 194 MiB file
(`examples/remux`): 7.1 MiB resident, 4.3 MiB for the live-layout
source.

### Large files, measured (r497)

`examples/large_file.rs` writes and reads back a synthetic file, one
phase per run so `/usr/bin/time -l` gives each phase's peak memory.
Two 2 GiB shapes: **audio** — one track, 17.9 million 120-byte packets
(99 hours at 20 ms), none flagged as a key frame, 716 000 CuePoints —
and **A/V** — 24 KiB video frames at 30 fps with a key frame every 2 s
plus the same audio, 231 000 packets. Same machine as above (aarch64
macOS, SSD, shared with other builds); before = 0.0.12 + r494.

| | before | after | |
|---|--------|-------|---|
| mux, audio | 2.35 s, 7.6 M packets/s | 1.67 s, 10.7 M packets/s | 1.4× |
| mux, audio, peak memory | 312 MiB | 63 MiB | 5× less |
| demux, audio | 1.39–1.48 s, 12.5 M packets/s | 1.16 s, 15.4 M packets/s | 1.2× |
| open, audio (716 000 CuePoints) | 143 ms | 109 ms | |
| open + demux, audio, peak memory | 515 MiB | 240 MiB | 2.1× less |
| seek + first packet, audio | 3032 µs | 6.7 µs | 450× |
| seek + first packet, A/V | 15 118 µs | 47 µs | 320× |
| mux, A/V | 0.46–0.60 s | 0.49–0.61 s | |
| demux, A/V | 0.23–0.30 s | 0.22–0.25 s | |
| A/V, peak memory (mux / demux) | 5.3 / 7.3 MiB | 2.8 / 5.0 MiB | |

r498, the default placement (one waiting audio packet in every file,
budgets applied on arrival), five runs each: mux, audio 1.70–1.77 s
(10.1–10.5 M packets/s) → 1.94–1.99 s (9.0–9.3 M packets/s), the copy
of each packet into the slot it waits in; peak memory 62.8 MiB before
and after. Mux, A/V 0.38–0.47 → 0.36–0.40 s, peak 2.8 → 2.7 MiB; the
A/V file's Clusters are the same 1445 (every key frame behind one
audio Block), the audio file has 71 583 Clusters instead of 71 298.

What was wrong:

- **Seeks walked the file when the audio had no key frame.** A file
  whose audio Blocks were stored without the `KEY` bit (what this muxer
  wrote for unflagged packets) gave a seek on the audio track nothing
  to land on: each one searched Cluster after Cluster for a key frame.
  Audio Blocks are key frames now, on both sides.
- **The muxer's index was assembled through a map of small lists**: one
  heap list per timestamp, two temporary buffers per entry, and the
  finished element copied once more — 400 bytes of memory per CuePoint
  at the peak. The records are written out in order through two reused
  buffers into the one buffer that goes to the file (about 90 bytes per
  CuePoint, of which 56 are the record). The bytes are the same.
- **The demuxer kept room for four `CueTrackPositions` per CuePoint**
  (the first push of a growing list) where nearly every CuePoint has
  one: 416 bytes instead of 104.
- Per packet, the muxer compared the stream's codec name against three
  strings; the answers are worked out once per stream.

## Bounds on hostile input

- **Sizes before allocation.** Every element body is read through a
  reader bounded by the bytes the input has; a Block payload is checked
  against the input length (measured, and re-measured only when the
  declared end lies past the last measure) before its buffer is
  allocated, so a declared size of 2^40 costs an error and no memory.
- **Sizes against the parent.** A Block declared to run past its bounded
  Cluster or its BlockGroup is refused before it is read or stepped
  over; it can neither take the following elements as payload nor leave
  the reader beyond them. On the resilient path the same holds for
  every element the packet walk steps over: one that claims to run past
  its Cluster or the Segment is damage, and the walk resynchronises on
  the next Cluster instead of following the size out of the file (which
  used to end the stream without a word).
- **Checksums.** A `CRC-32` check never holds the element: the body is
  hashed in 64 KiB pieces. A Cluster declared to run past the Segment
  is not checked, and the bytes re-read for Cluster checks are budgeted
  at twice the Segment's size, so Clusters forged to overlap cannot
  have the same bytes hashed once per Cluster header.
- **Depth.** The two recursive elements are capped (`SimpleTag` 16
  levels, `ChapterAtom` 64); nothing else recurses.
- **Counts.** What grows with the number of elements rather than with
  the bytes being handed out is capped: 65 536 Cluster records and
  per-Cluster CRC checks, 4 194 304 CuePoints, 65 536 Seek entries,
  16 MiB of retained `EncryptedBlock` payload, 4096 retained damage
  events (`damage_events_total()` keeps counting), 4096 audit findings.
  A stream that never ends, or one made of nothing but empty Clusters,
  therefore reads in constant memory.
- **Resynchronisation.** After damage the resilient reader scans
  forward for the next vetted Top-Level element (in practice the next
  Cluster ID) from one byte past the failure and never before the last
  accepted recovery point. The scan takes 512 bytes first and doubles
  while it finds nothing, so dense damage — a recovery point every few
  bytes — is not paid for a full chunk at a time: on inputs made of
  nothing but Cluster IDs followed by junk, in three variations, the
  whole demux reads less than four times the input, and four times the
  damage costs four times the reading (`tests/io_paths.rs`). A Block
  whose element is whole but whose contents do not parse costs that
  Block only.
- **Seek work.** A Cues-less seek is capped at 96 probes; the key-frame
  search after any seek at 65 536 elements over at most 72 passes.

`tests/io_paths.rs` pins the forged-size refusal, the record cap on a
70 000-Cluster file and the damage-event cap on 5000 damaged Clusters;
`tests/streaming_shapes.rs` sweeps 6000 generated lace bodies through
both open modes.

## Fuzzing

Two cargo-fuzz targets live in `fuzz/`. `mux_roundtrip` turns its input
into a stream set, a layout (index at the end, at the front in reserved
space, or the live layout), a lacing mode, Cluster budgets and a packet
schedule, muxes it twice (buffered and write-through — the bytes must
match), reads it back through the strict and the resilient demuxer
(every packet's bytes, timestamp and key flag on its stream in write
order, laced or not; no damage events on the muxer's own output),
and then seeks: on every stream with a key frame, `seek_to` must return
the timestamp of the last key frame at or before the target and the
stream's next packet must be that key frame.

The `demux` target feeds arbitrary bytes to the demuxer. It drives
`demux::open`, drains up to 256 packets via `next_packet`, and exercises
the `seek_to` cluster pre-open path — over arbitrary bytes — against the
contract that no call panics, aborts, integer-overflows (in a debug
build), or attempts an attacker-controlled allocation that exceeds what
the input can back. A second pass through `open_typed` additionally
fuzzes the typed-accessor surface — the per-Block `block_additions` /
`block_group_meta` side channels, the `ClusterRecord` `SilentTrackNumber`
lists, and the Chapters / SeekHead trees — with TrackOperation
*application* enabled, asserting every reported `virtual_packet_origin`
is self-consistent (matches the synthesised packet's stream, never a
self-reference, both indices in range). A fourth pass runs the
`webm::scan` conformance walker over the same bytes, asserting its
per-status counters always sum to `elements_scanned` (the seed corpus
also replays through it as a plain `cargo test`). A fifth pass runs
the `schema::validate` whole-document validator, asserting its
violation / informational counters stay consistent with the capped
findings list and that `is_valid()` agrees with the counters (corpus
replay as a plain `cargo test` too). A third pass drives
`open_resilient_typed` with a contract stronger than no-panic: a
resilient `next_packet` may only fail with the clean `Error::Eof` (any
other error class panics the harness), damage-event bookkeeping must
never move backwards, and both seek shapes (Cues index — now
trust-but-verified, so a lying cue exercises the `CueLie` fallback —
plus the Cues-less bisection fallback) run post-drain, followed by a
whole-index `audit_cues` pass asserting its capped findings list stays
consistent with the exact counter and `is_truthful()` agrees — so the
recovery loop's forward-progress guarantee is fuzz-checked. The seed corpus in
`fuzz/corpus/demux/` covers a
minimal valid Matroska file, a minimal valid WebM file, an EBML-header-
only stream, six regression inputs (an EBML size-overflow, a
zero-frame-size fixed-lacing `SimpleBlock`, the 2026-07 fuzz-found
unknown-size-`Colour` add-overflow, and the 2026-08 fuzz-found
hostile-`TimestampScale` seek-conversion overflow, forged
`FileReferral`-size capacity overflow, and forged fixed-8
`CueClusterPosition` seek add-overflow — found within seconds of the
lying-`Cues` seed entering the corpus, fixed by saturating the strict
seek's absolute-offset computation), a lying-`Cues` seed
(`seed_cue_lies.mkv` — one lie of every `CueLieKind` class beside
truthful entries, so mutation reaches the trust-but-verify seek and
`audit_cues` arms from a well-formed start; builder-match + findings
pinned by a test), and two
corrupted-file seeds (mid-file zeroed bytes, 60% truncation). Every corpus seed also replays
through the resilient path as a plain `cargo test`
(`injection_robustness::fuzz_corpus_files_replay_through_resilient_path`).

Run locally with a nightly toolchain:

```sh
cd fuzz
cargo +nightly fuzz run demux            # libFuzzer drives indefinitely
cargo +nightly fuzz run demux -- -max_total_time=60   # bounded
```

CI runs a 30-minute fuzz cycle daily via
`.github/workflows/fuzz.yml` (the OxideAV org-level reusable
`crate-fuzz.yml`).

## License

MIT - see [LICENSE](LICENSE).
