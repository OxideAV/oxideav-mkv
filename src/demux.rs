//! Matroska demuxer.
//!
//! Strategy: read the EBML header, locate the Segment, parse Info + Tracks
//! up front. Then on each `next_packet` call, walk Cluster children one at a
//! time, extracting frames from `SimpleBlock` and `BlockGroup → Block`
//! elements (lacing-aware).

mod geometry;
mod video_config;

use std::io::{Read, Seek, SeekFrom};

use oxideav_core::{
    CodecParameters, CodecResolver, CodecTag, Error, MediaType, Packet, ProbeContext, Result,
    SampleFormat, StreamInfo, TimeBase,
};
use oxideav_core::{Demuxer, ReadSeek};

use crate::codec_id::{
    ACM_CODEC_ID, AcmFormat, VFW_CODEC_ID, from_matroska_track, strip_compat_header,
};
use crate::ebml::{
    VINT_UNKNOWN_SIZE, read_bytes, read_element_header, read_float, read_int, read_string,
    read_uint, read_vint, skip,
};
use crate::ids;

pub fn open(input: Box<dyn ReadSeek>, codecs: &dyn CodecResolver) -> Result<Box<dyn Demuxer>> {
    open_typed(input, codecs).map(|d| Box::new(d) as Box<dyn Demuxer>)
}

/// Concrete-typed variant of [`open`] returning [`MkvDemuxer`] directly,
/// so callers can reach typed accessors like [`MkvDemuxer::tags`] that
/// the [`Demuxer`] trait does not expose. Same parsing contract as
/// [`open`] — the trait-returning wrapper is implemented in terms of
/// this one.
pub fn open_typed(input: Box<dyn ReadSeek>, codecs: &dyn CodecResolver) -> Result<MkvDemuxer> {
    open_typed_impl(input, codecs, false)
}

/// Damage-tolerant variant of [`open`]. RFC 9559 §26 leaves error handling
/// to the Reader ("Matroska Readers decide how to handle the errors whether
/// or not they are recoverable in their code") — where the strict [`open`]
/// fails on the first malformed byte, this path *recovers*:
///
/// * a known-size Segment whose declared size runs past the end of the
///   input is clamped to the actual input length;
/// * a Top-Level master that fails to parse before the first `Cluster`
///   (damaged `Tags`, `Chapters`, `Cues`, ...) is skipped — whatever the
///   parser lifted before the error is kept;
/// * garbage between Top-Level elements is skipped by scanning for the
///   next well-formed Top-Level element ID;
/// * a corrupt element inside the Cluster stream makes `next_packet`
///   resynchronise on the next `Cluster` (RFC 9559 §5.1.3.2 explicitly
///   anticipates resynchronising the offset on damaged streams at the
///   Cluster level) instead of failing the stream;
/// * a truncated final Cluster yields the packets that physically fit and
///   then a clean `Error::Eof`.
///
/// Every recovery is recorded as a [`DamageEvent`] and surfaced through
/// [`MkvDemuxer::damage_events`] (reachable via [`open_resilient_typed`]),
/// so a strict-minded caller can still reject a file that needed recovery.
/// Structural failures that leave nothing to demux — a broken EBML header,
/// an unsupported `DocType`, no parseable `TrackEntry`, no `Cluster` at
/// all — still fail the open.
pub fn open_resilient(
    input: Box<dyn ReadSeek>,
    codecs: &dyn CodecResolver,
) -> Result<Box<dyn Demuxer>> {
    open_resilient_typed(input, codecs).map(|d| Box::new(d) as Box<dyn Demuxer>)
}

/// Concrete-typed variant of [`open_resilient`] returning [`MkvDemuxer`]
/// directly, so callers can inspect [`MkvDemuxer::damage_events`] after
/// the open and between `next_packet` calls.
pub fn open_resilient_typed(
    input: Box<dyn ReadSeek>,
    codecs: &dyn CodecResolver,
) -> Result<MkvDemuxer> {
    open_typed_impl(input, codecs, true)
}

fn open_typed_impl(
    input: Box<dyn ReadSeek>,
    codecs: &dyn CodecResolver,
    resilient: bool,
) -> Result<MkvDemuxer> {
    // Every read, seek and position query below goes through a window
    // of the input held in memory (see `bufio`).
    let mut input = Box::new(crate::bufio::BufInput::new(input));
    // Validate EBML header.
    let hdr = read_element_header(&mut *input)?;
    if hdr.id != ids::EBML_HEADER {
        return Err(Error::invalid(format!(
            "MKV: expected EBML header at start, got id 0x{:X}",
            hdr.id
        )));
    }
    // EBML header fields (RFC 8794 §11.2). `DocType` defaults to "matroska"
    // only as a guard; a real file always carries it. The other fields carry
    // their RFC 8794 spec defaults so an absent element materialises the right
    // value: EBMLVersion / EBMLReadVersion (§11.2.2 / §11.2.3) default `1`,
    // EBMLMaxIDLength (§11.2.4) default `4`, EBMLMaxSizeLength (§11.2.5)
    // default `8`, DocTypeVersion / DocTypeReadVersion (§11.2.6 / §11.2.8)
    // default `1`.
    let mut ebml_version: u64 = 1;
    let mut ebml_read_version: u64 = 1;
    let mut ebml_max_id_length: u64 = 4;
    let mut ebml_max_size_length: u64 = 8;
    let mut doc_type = String::from("matroska");
    let mut doc_type_version: u64 = 1;
    let mut doc_type_read_version: u64 = 1;
    // DocTypeExtension masters (RFC 8794 §11.2.9), in document order.
    let mut doc_type_extensions: Vec<DocTypeExtension> = Vec::new();
    let ebml_end = input.stream_position()?.saturating_add(hdr.size);
    while input.stream_position()? < ebml_end {
        let e = read_element_header(&mut *input)?;
        match e.id {
            ids::EBML_VERSION => {
                ebml_version = read_uint(&mut *input, e.size as usize)?;
            }
            ids::EBML_READ_VERSION => {
                ebml_read_version = read_uint(&mut *input, e.size as usize)?;
            }
            ids::EBML_MAX_ID_LENGTH => {
                ebml_max_id_length = read_uint(&mut *input, e.size as usize)?;
            }
            ids::EBML_MAX_SIZE_LENGTH => {
                ebml_max_size_length = read_uint(&mut *input, e.size as usize)?;
            }
            ids::EBML_DOC_TYPE => {
                doc_type = read_string(&mut *input, e.size as usize)?;
            }
            ids::EBML_DOC_TYPE_VERSION => {
                doc_type_version = read_uint(&mut *input, e.size as usize)?;
            }
            ids::EBML_DOC_TYPE_READ_VERSION => {
                doc_type_read_version = read_uint(&mut *input, e.size as usize)?;
            }
            ids::DOC_TYPE_EXTENSION => {
                let ext_end = input.stream_position()?.saturating_add(e.size);
                if let Some(ext) = parse_doc_type_extension(&mut *input, ext_end)? {
                    doc_type_extensions.push(ext);
                }
            }
            _ => skip(&mut *input, e.size)?,
        }
    }
    if doc_type != "matroska" && doc_type != "webm" {
        return Err(Error::unsupported(format!(
            "MKV: unsupported DocType '{doc_type}'"
        )));
    }
    let ebml_header = EbmlHeader {
        ebml_version,
        ebml_read_version,
        ebml_max_id_length,
        ebml_max_size_length,
        doc_type: doc_type.clone(),
        doc_type_version,
        doc_type_read_version,
        doc_type_extensions,
    };

    // Find Segment.
    let seg = read_element_header(&mut *input)?;
    if seg.id != ids::SEGMENT {
        return Err(Error::invalid(format!(
            "MKV: expected Segment after EBML header, got id 0x{:X}",
            seg.id
        )));
    }
    let segment_data_start = input.stream_position()?;
    // Damage events recorded during a resilient open (empty in strict
    // mode), handed to the demuxer so `damage_events()` reports open-time
    // recoveries alongside the stream-time ones.
    let mut damage_events: Vec<DamageEvent> = Vec::new();
    let mut damage_events_total: u64 = 0;
    let segment_data_end = if seg.size == VINT_UNKNOWN_SIZE {
        // Unknown segment size — use file end.
        let cur = input.stream_position()?;
        let end = input.seek(SeekFrom::End(0))?;
        input.seek(SeekFrom::Start(cur))?;
        end
    } else {
        let declared_end = segment_data_start.saturating_add(seg.size);
        if resilient {
            // A truncated file often keeps its original Segment size —
            // clamp the walk to the bytes that physically exist so the
            // recoverable prefix still demuxes.
            let cur = input.stream_position()?;
            let file_end = input.seek(SeekFrom::End(0))?;
            input.seek(SeekFrom::Start(cur))?;
            if declared_end > file_end {
                push_open_damage(
                    &mut damage_events,
                    &mut damage_events_total,
                    DamageEvent {
                        kind: DamageKind::SegmentTruncated,
                        offset: file_end,
                        resumed_at: None,
                        bytes_skipped: declared_end - file_end,
                    },
                );
                file_end
            } else {
                declared_end
            }
        } else {
            declared_end
        }
    };

    // Walk segment children, recording where Tracks/Info/Cluster live.
    let mut info = SegmentInfo::default();
    let mut tracks: Vec<TrackEntry> = Vec::new();
    let mut first_cluster_offset: Option<u64> = None;
    let mut metadata: Vec<(String, String)> = Vec::new();
    let mut cues: Vec<CueEntry> = Vec::new();
    // Typed `Cues > CuePoint` tree (RFC 9559 §5.1.5.1), surfaced via
    // `MkvDemuxer::cue_points` — populated alongside the denormalised
    // `cues` seek index, preserving the full per-CuePoint sub-element set
    // (durations, block numbers, codec state, references) the seek path
    // collapses.
    let mut cue_points: Vec<CuePoint> = Vec::new();
    // Chapter / attachment / edition UID maps populated during the segment
    // walk, then consulted when we resolve `Tags.Targets` UIDs at the very
    // end. Tags can appear before *or* after Tracks/Chapters/Attachments per
    // RFC 9559, so we defer resolution until the whole segment has been
    // walked. Map values are 1-indexed to match the public `chapter:N:*` /
    // `attachment:N:*` metadata keys.
    let mut chapter_uid_to_index: std::collections::HashMap<u64, u32> =
        std::collections::HashMap::new();
    let mut attachment_uid_to_index: std::collections::HashMap<u64, u32> =
        std::collections::HashMap::new();
    let mut edition_uid_to_index: std::collections::HashMap<u64, u32> =
        std::collections::HashMap::new();
    let mut pending_tags: Vec<RawTag> = Vec::new();
    // Typed `Chapters` tree (RFC 9559 §5.1.7), surfaced via
    // `MkvDemuxer::chapters` — populated by `parse_chapters_typed` alongside
    // the flat metadata view.
    let mut editions: Vec<Edition> = Vec::new();
    // Typed `Attachments\AttachedFile` list (RFC 9559 §5.1.6), surfaced via
    // `MkvDemuxer::attachments` — populated by `parse_attachments` alongside
    // the flat `attachment:N:*` metadata view. Each entry remembers the
    // on-disk byte range of its `FileData` payload so callers can pull the
    // bytes on demand via `MkvDemuxer::attachment_data` without paying for
    // them at open time.
    let mut attachments: Vec<Attachment> = Vec::new();
    // Typed `SeekHead\Seek` index (RFC 9559 §5.1.1), surfaced via
    // `MkvDemuxer::seek_entries`. Besides the inspection / re-mux
    // surface, the open path follows these entries (§6.3) to Top-Level
    // masters stored after the Cluster run — see the chase block below.
    // `maxOccurs: 2` SeekHeads accumulate their entries onto this one
    // list in document order.
    let mut seek_entries: Vec<SeekEntry> = Vec::new();
    // Per-element CRC-32 validation results (RFC 8794 §11.3.1, RFC 9559
    // §6.2). Populated as each Top-Level master with a leading CRC-32
    // child is walked; surfaced via `MkvDemuxer::crc_status`.
    let mut crc_status: Vec<CrcStatus> = Vec::new();
    // Where the packet walk starts when the Segment holds no Cluster yet
    // and the pre-Cluster walk stopped short of the Segment end.
    let mut park_at: Option<u64> = None;

    while input.stream_position()? < segment_data_end {
        let walk_pos = input.stream_position()?;
        let e = match read_element_header(&mut *input) {
            Ok(e) => e,
            Err(err) => {
                if !resilient {
                    // A capture still being written (unknown-size
                    // Segment) may stop inside the header of its next
                    // Top-Level element: that is where the data ends so
                    // far, and the packet walk resumes from there once
                    // more has been written.
                    if seg.size == VINT_UNKNOWN_SIZE && is_short_read(&err) {
                        input.seek(SeekFrom::Start(walk_pos))?;
                        park_at = Some(walk_pos);
                        break;
                    }
                    return Err(err);
                }
                // Garbage where a Top-Level element header should be —
                // scan forward for the next recognisable Top-Level element
                // ID and resume the walk there (RFC 9559 §26 leaves the
                // recovery strategy to the Reader).
                match scan_top_level_element(
                    &mut *input,
                    walk_pos.saturating_add(1),
                    segment_data_end,
                )? {
                    Some(off) => {
                        push_open_damage(
                            &mut damage_events,
                            &mut damage_events_total,
                            DamageEvent {
                                kind: DamageKind::GarbageData,
                                offset: walk_pos,
                                resumed_at: Some(off),
                                bytes_skipped: off - walk_pos,
                            },
                        );
                        input.seek(SeekFrom::Start(off))?;
                        continue;
                    }
                    None => {
                        push_open_damage(
                            &mut damage_events,
                            &mut damage_events_total,
                            DamageEvent {
                                kind: DamageKind::UnrecoverableTail,
                                offset: walk_pos,
                                resumed_at: None,
                                bytes_skipped: segment_data_end.saturating_sub(walk_pos),
                            },
                        );
                        break;
                    }
                }
            }
        };
        let body_start = input.stream_position()?;
        let body_end_known = if e.size == VINT_UNKNOWN_SIZE {
            None
        } else {
            Some(body_start.saturating_add(e.size))
        };
        if e.id == ids::CLUSTER {
            if first_cluster_offset.is_none() {
                first_cluster_offset = Some(body_start - e.header_len as u64);
            }
            input.seek(SeekFrom::Start(body_start - e.header_len as u64))?;
            break;
        }
        // Parse the Top-Level master. In resilient mode the whole parse is
        // fallible-but-recoverable: whatever the parser lifted before an
        // error is kept, the rest of the element is skipped, and the walk
        // resumes at the next Top-Level element.
        let parse_result: Result<()> = (|| {
            // Validate a leading CRC-32 child against the rest of the
            // element when the element size is known (CRC needs a bounded
            // body). The helper rewinds the reader to `body_start` so the
            // parse below is unaffected.
            if let Some(end) = body_end_known
                && matches!(
                    e.id,
                    ids::INFO
                        | ids::TRACKS
                        | ids::TAGS
                        | ids::CUES
                        | ids::CHAPTERS
                        | ids::ATTACHMENTS
                        | ids::SEEK_HEAD
                )
                && let Some(s) = validate_top_level_crc(&mut *input, e.id, body_start, end)?
            {
                crc_status.push(s);
            }
            match e.id {
                ids::INFO => {
                    let end = body_end_known.unwrap_or(segment_data_end);
                    parse_info(&mut *input, end, &mut info, &mut metadata)?;
                }
                ids::TRACKS => {
                    let end = body_end_known.unwrap_or(segment_data_end);
                    parse_tracks(&mut *input, end, &mut tracks)?;
                }
                ids::TAGS => {
                    let end = body_end_known.unwrap_or(segment_data_end);
                    parse_tags(&mut *input, end, &mut pending_tags)?;
                }
                ids::CUES => {
                    let end = body_end_known.unwrap_or(segment_data_end);
                    parse_cues(&mut *input, end, &mut cues, &mut cue_points)?;
                }
                ids::CHAPTERS => {
                    let end = body_end_known.unwrap_or(segment_data_end);
                    parse_chapters_typed(
                        &mut *input,
                        end,
                        &mut metadata,
                        &mut chapter_uid_to_index,
                        &mut edition_uid_to_index,
                        &mut editions,
                    )?;
                }
                ids::ATTACHMENTS => {
                    let end = body_end_known.unwrap_or(segment_data_end);
                    parse_attachments(
                        &mut *input,
                        end,
                        &mut metadata,
                        &mut attachment_uid_to_index,
                        &mut attachments,
                    )?;
                }
                ids::SEEK_HEAD => {
                    let end = body_end_known.unwrap_or(segment_data_end);
                    parse_seek_head(&mut *input, end, &mut seek_entries)?;
                }
                // Legacy SignatureSlot (0x1B538667, staged
                // legacy-element-ids.md): a removed *global* element
                // whose 4-byte ID sits in the Top-Level ID class, so a
                // top-level dispatcher must be prepared to see it.
                // Recognised and skipped as known-legacy — never parsed
                // (the container assigns it no semantics) and never
                // emitted (its ID is formally unassigned in the IANA
                // registry).
                ids::SIGNATURE_SLOT => {
                    if let Some(end) = body_end_known {
                        input.seek(SeekFrom::Start(end))?;
                    } else {
                        return Err(Error::unsupported(
                            "MKV: unknown-size element other than Cluster",
                        ));
                    }
                }
                _ => {
                    if let Some(end) = body_end_known {
                        input.seek(SeekFrom::Start(end))?;
                    } else {
                        return Err(Error::unsupported(
                            "MKV: unknown-size element other than Cluster",
                        ));
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = parse_result {
            if !resilient {
                return Err(err);
            }
            // The master is damaged. Keep whatever was lifted before the
            // error, then resume the walk: at the element's declared end
            // when it is sane, otherwise at the next Top-Level element ID
            // the scanner can find.
            let resume = match body_end_known {
                Some(end) if end <= segment_data_end => Some(end),
                _ => scan_top_level_element(
                    &mut *input,
                    body_start.saturating_add(1),
                    segment_data_end,
                )?,
            };
            match resume {
                Some(off) => {
                    push_open_damage(
                        &mut damage_events,
                        &mut damage_events_total,
                        DamageEvent {
                            kind: DamageKind::DamagedMaster(e.id),
                            offset: walk_pos,
                            resumed_at: Some(off),
                            bytes_skipped: off.saturating_sub(walk_pos),
                        },
                    );
                    input.seek(SeekFrom::Start(off))?;
                }
                None => {
                    push_open_damage(
                        &mut damage_events,
                        &mut damage_events_total,
                        DamageEvent {
                            kind: DamageKind::UnrecoverableTail,
                            offset: walk_pos,
                            resumed_at: None,
                            bytes_skipped: segment_data_end.saturating_sub(walk_pos),
                        },
                    );
                    break;
                }
            }
        }
    }

    // RFC 9559 §6.3: "It is possible to walk through all Top-Level
    // Elements" via the SeekHead — the common single-pass-mux layout
    // stores Tags / Chapters / Attachments / Cues *after* the Cluster
    // run, where the pre-Cluster walk above never reaches them. Follow
    // each SeekHead entry that references a not-yet-parsed master at a
    // position past the walk-break point, parse it with the normal
    // parser, and restore the reader. Best-effort and trust-but-verify:
    // a SeekPosition whose target doesn't carry the promised element ID
    // (or whose parse fails) is ignored wholesale — nothing partial is
    // merged, so a hostile SeekHead can't corrupt the surfaced state.
    if first_cluster_offset.is_some() {
        let resume_pos = input.stream_position()?;
        let mut chase: Vec<(u32, u64)> = Vec::new();
        for se in &seek_entries {
            let Some(id) = se.seek_id() else { continue };
            if !se.has_position() {
                continue;
            }
            let wanted = match id {
                ids::CUES => cues.is_empty(),
                ids::TAGS => pending_tags.is_empty(),
                ids::CHAPTERS => editions.is_empty(),
                ids::ATTACHMENTS => attachments.is_empty(),
                _ => false,
            };
            let abs = segment_data_start.saturating_add(se.seek_position());
            if wanted
                && abs >= resume_pos
                && abs < segment_data_end
                && !chase.iter().any(|(i, _)| *i == id)
            {
                chase.push((id, abs));
            }
        }
        for (id, abs) in chase {
            let _ = follow_seek_target(
                &mut *input,
                id,
                abs,
                segment_data_end,
                &mut crc_status,
                &mut cues,
                &mut cue_points,
                &mut pending_tags,
                &mut metadata,
                &mut chapter_uid_to_index,
                &mut edition_uid_to_index,
                &mut editions,
                &mut attachment_uid_to_index,
                &mut attachments,
            );
        }
        input.seek(SeekFrom::Start(resume_pos))?;
    }

    // A `Cues` element that is neither stored before the first Cluster
    // nor referenced by a SeekHead (RFC 9559 §6.4 SHOULD — violated by
    // `mkvmerge --no-cues`-style outputs, which carry no Cues at all, and
    // by writers that drop the SeekHead entry) is NOT hunted for here:
    // walking the Cluster run element by element to find it costs one
    // positioned read per Cluster, which a byte-range transport bills as
    // one request per Cluster across the whole file. Seeking without
    // Cues bisects the Cluster run instead (`MkvDemuxer::seek_to`), and a
    // caller with cheap local I/O that wants the index anyway can opt in
    // through `MkvDemuxer::scan_for_cues`.

    // Sort cues by (track, time) for stable lookup. The lists live as
    // long as the demuxer: give back what their growth over-allocated.
    cues.sort_by(|a, b| a.track.cmp(&b.track).then(a.time.cmp(&b.time)));

    if tracks.is_empty() {
        return Err(Error::invalid("MKV: no tracks found"));
    }

    // Use 1ms timebase if not specified (default Matroska timecode_scale = 1_000_000 ns).
    let timecode_scale_ns = if info.timecode_scale == 0 {
        1_000_000
    } else {
        info.timecode_scale
    };
    // For simplicity expose every stream with the segment time base = scale/1e9 seconds per tick.
    // 1 tick = timecode_scale_ns nanoseconds. So time base = timecode_scale_ns / 1_000_000_000.
    let time_base = TimeBase::new(timecode_scale_ns as i64, 1_000_000_000);

    // Build public StreamInfo list, preserving the input track-number → output index mapping.
    let mut streams: Vec<StreamInfo> = Vec::new();
    let mut track_index_by_number: std::collections::HashMap<u64, u32> =
        std::collections::HashMap::new();
    for t in &tracks {
        let idx = streams.len() as u32;
        track_index_by_number.insert(t.number, idx);
        // Ask the CodecResolver registry first (codec crates can claim
        // Matroska CodecID strings). Fall back to the static `from_matroska`
        // table when no crate owns this id — keeps PCM, legacy MS/VFW
        // FourCC tracks, WebM-specific VP tags, etc. working unchanged.
        let tag = CodecTag::matroska(t.codec_id_string.clone());
        let mut ctx = ProbeContext::new(&tag);
        if !t.codec_private.is_empty() {
            ctx = ctx.header(&t.codec_private);
        }
        if t.bit_depth > 0 {
            ctx = ctx.bits(t.bit_depth as u16);
        }
        if t.channels > 0 {
            ctx = ctx.channels(t.channels as u16);
        }
        let sr = t.sample_rate.round() as u32;
        if sr > 0 {
            ctx = ctx.sample_rate(sr);
        }
        if t.width > 0 {
            ctx = ctx.width(t.width as u32);
        }
        if t.height > 0 {
            ctx = ctx.height(t.height as u32);
        }
        let mut codec_id = codecs.resolve_tag(&ctx);
        // V_MS/VFW/FOURCC tunnels a BITMAPINFOHEADER in CodecPrivate. The
        // registry has no "Matroska" tag for this case (every codec claims
        // the inner FourCC directly — that's how AVI resolves the same
        // stream). Extract the FourCC from CodecPrivate bytes 16..20 and
        // retry via the Fourcc tag path.
        if codec_id.is_none()
            && t.codec_id_string == VFW_CODEC_ID
            && let Some(fcc) = crate::codec_id::vfw_fourcc(&t.codec_private)
        {
            let fcc_tag = CodecTag::fourcc(&fcc);
            let mut fcc_ctx = ProbeContext::new(&fcc_tag).header(&t.codec_private);
            if t.width > 0 {
                fcc_ctx = fcc_ctx.width(t.width as u32);
            }
            if t.height > 0 {
                fcc_ctx = fcc_ctx.height(t.height as u32);
            }
            codec_id = codecs.resolve_tag(&fcc_ctx);
        }
        // A_MS/ACM tunnels a WAVEFORMATEX(TENSIBLE): codec crates claim
        // the `wFormatTag` (the AVI / WAV resolution path), so retry
        // with the effective tag (the SubFormat's legacy tag for an
        // EXTENSIBLE header).
        let acm = if t.codec_id_string == ACM_CODEC_ID {
            AcmFormat::parse(&t.codec_private)
        } else {
            None
        };
        if codec_id.is_none()
            && let Some(f) = &acm
        {
            let wf_tag = CodecTag::wave_format(f.effective_tag);
            let mut wf_ctx = ProbeContext::new(&wf_tag)
                .header(&t.codec_private)
                .bits(f.bits_per_sample)
                .channels(f.channels)
                .sample_rate(f.samples_per_sec);
            if f.channels == 0 && t.channels > 0 {
                wf_ctx = wf_ctx.channels(t.channels as u16);
            }
            codec_id = codecs.resolve_tag(&wf_ctx);
        }
        let codec_id = codec_id.unwrap_or_else(|| {
            from_matroska_track(&t.codec_id_string, &t.codec_private, t.bit_depth)
        });
        let mut params = match t.track_type {
            ids::TRACK_TYPE_VIDEO => CodecParameters::video(codec_id.clone()),
            ids::TRACK_TYPE_AUDIO => CodecParameters::audio(codec_id.clone()),
            ids::TRACK_TYPE_SUBTITLE => CodecParameters::subtitle(codec_id.clone()),
            _ => {
                // Unknown TrackType (button, control, etc.) — fall back to
                // an opaque Data stream so the demuxer doesn't reject the
                // file outright.
                let mut p = CodecParameters::audio(codec_id.clone());
                p.media_type = MediaType::Data;
                p
            }
        };
        // Codec-specific CodecPrivate normalisation:
        //   * `V_MS/VFW/FOURCC`: the outer 40-byte BITMAPINFOHEADER wraps
        //     real codec extradata — strip it so decoders see their own
        //     config record.
        //   * `A_FLAC`: the CodecPrivate sometimes has a leading `"fLaC"`
        //     magic; our FLAC decoder expects metadata blocks only.
        //   * `A_MS/ACM`: the WAVEFORMATEX header (and the EXTENSIBLE
        //     extension) wraps the codec's `cbSize` bytes.
        let stripped = strip_compat_header(&t.codec_id_string, &t.codec_private);
        // The Win32 header that was in front of it stays reachable, so
        // a remux can put it back (`nBlockAlign`, `biBitCount`, ...).
        if let Some(head) = crate::codec_id::compat_header(&t.codec_id_string, &t.codec_private) {
            params.options.insert(
                crate::codec_id::COMPAT_HEADER_OPTION,
                crate::codec_id::hex_encode(&head),
            );
        }
        if t.codec_id_string == "V_UNCOMPRESSED"
            && let Some(fourcc) = t
                .uncompressed_fourcc_raw
                .as_deref()
                .filter(|f| f.len() == 4)
        {
            params.options.insert(
                crate::codec_id::UNCOMPRESSED_FOURCC_OPTION,
                crate::codec_id::hex_encode(fourcc),
            );
        }
        params.extradata = match codec_id.as_str() {
            "flac" if stripped.starts_with(b"fLaC") => stripped[4..].to_vec(),
            _ => stripped,
        };
        // Stamp the compatibility-mode wire identity (the FourCC / the
        // wFormatTag as written), the way the AVI demuxer does, so a
        // consumer can tell which tunnelled codec an unclaimed track is.
        if t.codec_id_string == VFW_CODEC_ID
            && let Some(fcc) = crate::codec_id::vfw_fourcc(&t.codec_private)
        {
            params.tag = Some(CodecTag::fourcc(&fcc));
        } else if let Some(f) = &acm {
            params.tag = Some(CodecTag::wave_format(f.format_tag));
        } else if crate::codec_id::keeps_codec_id_tag(&t.codec_id_string) {
            // CodecIDs that say more than the codec id does (the WebM
            // WebVTT Block layout and kind, the MPEG-4 Part 2 profile)
            // stay readable, and a remux writes them back.
            params.tag = Some(CodecTag::matroska(t.codec_id_string.clone()));
        }
        if t.track_type == ids::TRACK_TYPE_AUDIO {
            params.sample_rate = Some(t.sample_rate.round() as u32);
            params.channels = Some(t.channels as u16);
            // An ACM track's WAVEFORMATEX is the codec's own view of the
            // stream; it fills whatever the Audio element left at its
            // default and gives the nominal bit rate.
            if let Some(f) = &acm {
                if params.sample_rate == Some(0) && f.samples_per_sec > 0 {
                    params.sample_rate = Some(f.samples_per_sec);
                }
                if params.channels == Some(0) && f.channels > 0 {
                    params.channels = Some(f.channels);
                }
                if f.avg_bytes_per_sec > 0 {
                    params.bit_rate = Some(f.avg_bytes_per_sec as u64 * 8);
                }
            }
            if codec_id.as_str() == "aac" {
                let osf = t
                    .audio_raw
                    .and_then(|a| a.output_sampling_frequency)
                    .map(|f| f.round() as u32);
                // Legacy profile CodecIDs carry no CodecPrivate: build the
                // AudioSpecificConfig they imply (SBR output rate from
                // OutputSamplingFrequency, else twice the core rate).
                if params.extradata.is_empty()
                    && let Some((aot, sbr)) =
                        crate::aac::legacy_codec_id_profile(&t.codec_id_string)
                {
                    let core = t.sample_rate.round() as u32;
                    let out = osf.filter(|&o| o != core).unwrap_or(core * 2);
                    if let Some(asc) =
                        crate::aac::legacy_asc(aot, sbr, core, out, t.channels as u16)
                    {
                        params.extradata = asc;
                    }
                }
                // SamplingFrequency is the AAC *core* rate; the decoded
                // output of an SBR stream runs at OutputSamplingFrequency
                // (RFC 9559 §5.1.4.1.29.2), or at the SBR rate the ASC
                // declares. Report the rate the decoder emits.
                let asc_sbr = crate::aac::asc_rates(&params.extradata).and_then(|r| r.sbr_rate);
                if let Some(rate) = osf.or(asc_sbr) {
                    params.sample_rate = Some(rate);
                }
            }
            params.sample_format = match (params.codec_id.as_str(), t.bit_depth) {
                ("pcm_u8", _) => Some(SampleFormat::U8),
                ("pcm_s24le" | "pcm_s24be", _) => Some(SampleFormat::S24),
                ("pcm_s32le" | "pcm_s32be", _) => Some(SampleFormat::S32),
                ("pcm_f64le", _) => Some(SampleFormat::F64),
                ("pcm_s16le", _) => Some(SampleFormat::S16),
                ("pcm_s16be", _) => Some(SampleFormat::S16),
                ("pcm_f32le", _) => Some(SampleFormat::F32),
                ("flac", 8) => Some(SampleFormat::U8),
                ("flac", 16) => Some(SampleFormat::S16),
                ("flac", 24) => Some(SampleFormat::S24),
                ("flac", 32) => Some(SampleFormat::S32),
                _ => None,
            };
        }
        if t.track_type == ids::TRACK_TYPE_VIDEO {
            params.width = Some(t.width as u32);
            params.height = Some(t.height as u32);
            // The decoded-picture layout, from the avcC / hvcC / VP9
            // feature / av1C CodecPrivate (the `Colour` element as a
            // fallback), so consumers can plan pixel-format
            // conversions before decoding.
            let colour_layout = t.colour_raw.as_ref().map(|c| video_config::ColourLayout {
                bits_per_channel: c.bits_per_channel,
                chroma_subsampling_horz: c.chroma_subsampling_horz,
                chroma_subsampling_vert: c.chroma_subsampling_vert,
            });
            params.pixel_format = video_config::pixel_format_for_track(
                params.codec_id.as_str(),
                &params.extradata,
                colour_layout,
            );
            // RFC 9559 §5.1.4.1.28.27..30: the `Colour` code points are
            // the ITU-T H.273 ones; `Range` 1 / 2 are limited / full.
            if let Some(c) = &t.colour_raw {
                params.color_signal = colour_signal(c);
            }
            // `DefaultDuration` (RFC 9559 §5.1.4.1.13) is the
            // nanoseconds per frame of a constant-rate track.
            if let Some(dd) = t.timing_raw.default_duration {
                params.frame_rate = video_config::frame_rate_from_default_duration(dd);
            }
            // The picture size the decoder emits: the SPS's cropping
            // window wins over a `PixelWidth` / `PixelHeight` that
            // declares the coded (macroblock-aligned) size.
            if let Some((w, h)) = video_config::cropped_dimensions_from_config(
                params.codec_id.as_str(),
                &params.extradata,
            ) {
                params.width = Some(w);
                params.height = Some(h);
            }
            // Crop, display size, interlacing and rotation: relative to
            // the size settled just above.
            params.geometry = geometry::video_geometry(t, params.width, params.height);
        }
        // RFC 9559 §5.1.4.1.19 / §5.1.4.1.20: surface the per-track language
        // when the file carried one. `LanguageBCP47` supersedes `Language`
        // ("any Language elements ... MUST be ignored" when BCP-47 is present),
        // so prefer it. We deliberately do NOT synthesise the spec default
        // "eng" here — callers iterating streams keep the "absent" signal so
        // re-muxing doesn't add a language element that wasn't in the source.
        if let Some(lang) = t.language_bcp47.clone().or_else(|| t.language.clone()) {
            params.language = Some(lang);
        }
        streams.push(StreamInfo {
            index: idx,
            time_base,
            duration: if info.duration > 0.0 {
                Some(info.duration as i64)
            } else {
                None
            },
            start_time: Some(0),
            params,
        });
    }

    // Resolve `Tags.Targets.Tag*UID` references now that the full segment
    // has been walked. Tags appearing before Tracks in segment order are
    // valid per RFC 9559, so this has to happen after the loop above.
    let track_uid_to_index: std::collections::HashMap<u64, u32> = tracks
        .iter()
        .enumerate()
        .filter(|(_, t)| t.uid != 0)
        .map(|(i, t)| (t.uid, i as u32))
        .collect();
    let mut typed_tags: Vec<Tag> = Vec::new();
    let metadata_len_before_tags = metadata.len();
    resolve_tags(
        pending_tags,
        &track_uid_to_index,
        &chapter_uid_to_index,
        &attachment_uid_to_index,
        &edition_uid_to_index,
        &mut metadata,
        &mut typed_tags,
    );
    // Remember exactly which flat-metadata entries the Tags element
    // contributed, so a mid-stream `Tags` (RFC 9559 §23.2 live tagging:
    // "the new Tags element MUST reset the previously encountered Tags
    // elements and use the new values instead") can swap them without
    // touching Info- / Chapters- / Attachments-derived entries.
    let tag_metadata_entries: Vec<(String, String)> = metadata[metadata_len_before_tags..].to_vec();

    // Priming and pre-roll (RFC 9559 §5.1.4.1.25 / §5.1.4.1.26) in the
    // flat metadata view, for consumers behind the `Demuxer` trait:
    // `CodecDelay` is how much decoded output at the start of the track
    // is not to be presented, `SeekPreRoll` how much has to be decoded
    // after a seek before output is valid. Only values the file states
    // (and that are not zero) are listed.
    //
    // The priming is also the typed `params.gapless` record, the form
    // every container states it in.
    for (t, stream) in tracks.iter().zip(streams.iter_mut()) {
        let idx = stream.index;
        if let Some(delay) = t.codec_timing_raw.0.filter(|&d| d > 0) {
            metadata.push((format!("track:{idx}:codec_delay_ns"), delay.to_string()));
            if let Some(samples) = stream
                .params
                .sample_rate
                .filter(|&r| r > 0)
                .map(|r| ns_to_samples(delay, r))
            {
                metadata.push((format!("track:{idx}:priming_samples"), samples.to_string()));
                if stream.params.media_type == MediaType::Audio {
                    stream.params.gapless.priming = u32::try_from(samples).ok();
                }
            }
        }
        if let Some(pre_roll) = t.codec_timing_raw.1.filter(|&d| d > 0) {
            metadata.push((
                format!("track:{idx}:seek_pre_roll_ns"),
                pre_roll.to_string(),
            ));
        }
    }

    // Resolve each track's `TrackOperation` (RFC 9559 §5.1.4.1.30): map the
    // raw `TrackPlaneUID` / `TrackJoinUID` references onto stream indices via
    // the same `TrackUID -> index` table the tag resolver uses. Indexed by
    // stream index so the typed accessor is a direct lookup.
    let resolve_ref = |uid: u64| TrackRef {
        track_uid: uid,
        stream_index: track_uid_to_index.get(&uid).copied(),
    };
    let track_operations: Vec<Option<TrackOperation>> = tracks
        .iter()
        .map(|t| {
            t.track_operation.as_ref().map(|raw| TrackOperation {
                planes: raw
                    .planes
                    .iter()
                    .map(|&(uid, ty)| TrackPlane {
                        track: resolve_ref(uid),
                        plane_type: TrackPlaneType::from_raw(ty),
                    })
                    .collect(),
                join_tracks: raw.join_uids.iter().map(|&uid| resolve_ref(uid)).collect(),
            })
        })
        .collect();

    // Invert `track_operations` into the per-source consumer map that
    // drives TrackOperation application (RFC 9559 §18.8) — computed up
    // front so enabling application is a pure flag flip.
    let virtual_consumers = build_virtual_consumers(&track_operations);

    // Per-stream `ContentEncodings` (RFC 9559 §5.1.4.1.31), indexed by
    // stream index. No UID resolution needed — encodings are self-contained.
    let content_encodings: Vec<Option<ContentEncodings>> =
        tracks.iter().map(|t| t.content_encodings.clone()).collect();

    // Per-stream `BlockAdditionMapping`s (RFC 9559 §5.1.4.1.17), indexed by
    // stream index. Each entry is one mapping master in on-disk order;
    // tracks with no `BlockAdditionMapping` child get an empty `Vec`.
    let block_addition_mappings: Vec<Vec<BlockAdditionMapping>> = tracks
        .iter()
        .map(|t| t.block_addition_mappings.clone())
        .collect();

    // Per-stream `TrackTranslate` lists (RFC 9559 §5.1.4.1.27), indexed by
    // stream index. Empty for tracks with no chapter-codec mapping (the
    // common case).
    let track_translates: Vec<Vec<TrackTranslate>> =
        tracks.iter().map(|t| t.track_translates.clone()).collect();

    // Per-stream reclaimed Appendix-A `TrackLegacy` records (RFC 9559
    // Appendix A.19..A.23 + A.28..A.32), indexed by stream index. `None` for
    // a track that carried none of the legacy elements (the common case for a
    // modern file), so a `Some(_)` always holds at least one populated field.
    let track_legacy: Vec<Option<TrackLegacy>> = tracks
        .iter()
        .map(|t| {
            if t.legacy.is_empty() {
                None
            } else {
                Some(t.legacy.clone())
            }
        })
        .collect();

    // Per-stream `MaxBlockAdditionID` (RFC 9559 §5.1.4.1.16), indexed by
    // stream index. The spec default `0` ("there is no BlockAdditions for
    // this track") is already materialised on the raw record.
    let max_block_addition_ids: Vec<u64> = tracks.iter().map(|t| t.max_block_addition_id).collect();

    // Per-stream `TrackAudienceFlags` (RFC 9559 §5.1.4.1.6..§5.1.4.1.11),
    // indexed by stream index. The spec defaults are materialised here, on
    // the typed builder, so the raw `audience_flags_raw` tuple on
    // `TrackEntry` stays a pure on-disk projection: `FlagForced`
    // (§5.1.4.1.6) defaults to `0` (false) when the on-disk element was
    // absent, while the five `minver: 4` flags carry no spec default and
    // stay `None` on absence — `Some(false)` exclusively means "the writer
    // emitted an explicit 0." Every track surfaces a record (not
    // `Option<...>`) since the audience-flag elements live on `TrackEntry`
    // directly with `minOccurs: 1` for `FlagForced`; tracks with no
    // children fold to `TrackAudienceFlags::default()`.
    let track_audience_flags: Vec<TrackAudienceFlags> = tracks
        .iter()
        .map(|t| {
            let raw = t.audience_flags_raw;
            TrackAudienceFlags {
                forced: raw.forced.map(audience_flag_to_bool).unwrap_or(false),
                hearing_impaired: raw.hearing_impaired.map(audience_flag_to_bool),
                visual_impaired: raw.visual_impaired.map(audience_flag_to_bool),
                text_descriptions: raw.text_descriptions.map(audience_flag_to_bool),
                original: raw.original.map(audience_flag_to_bool),
                commentary: raw.commentary.map(audience_flag_to_bool),
            }
        })
        .collect();

    // Per-stream `TrackAudio` (RFC 9559 §5.1.4.1.29.1..§5.1.4.1.29.4),
    // indexed by stream index. The §5.1.4.1.29.1 / §5.1.4.1.29.3 spec
    // defaults (SamplingFrequency = 0x1.f4p+12 / 8000.0, Channels = 1) are
    // materialised here on the typed surface so an `Audio` master with no
    // explicit children still surfaces a meaningful record.
    // `OutputSamplingFrequency` (§5.1.4.1.29.2) keeps its `Option` so
    // [`TrackAudio::output_sampling_frequency_explicit`] preserves the
    // on-disk presence; the typed [`TrackAudio::output_sampling_frequency`]
    // accessor folds the Table 19 derived default. `BitDepth`
    // (§5.1.4.1.29.4) has no spec default and stays `Option<u64>` on the
    // typed surface. Tracks with no `Audio` master surface `None`.
    let track_audio: Vec<Option<TrackAudio>> = tracks
        .iter()
        .map(|t| {
            t.audio_raw.map(|raw| TrackAudio {
                sampling_frequency: raw.sampling_frequency.unwrap_or(8000.0),
                output_sampling_frequency_explicit: raw.output_sampling_frequency,
                channels: raw.channels.unwrap_or(1),
                bit_depth: raw.bit_depth,
                emphasis_explicit: raw.emphasis,
            })
        })
        .collect();

    // Per-stream `TrackTiming` (RFC 9559 §5.1.4.1.13..§5.1.4.1.15), indexed by
    // stream index. A record surfaces for every track (the three elements sit
    // on `TrackEntry` directly, not in a gating master). `DefaultDuration` and
    // `DefaultDecodedFieldDuration` carry no spec default and stay `Option`;
    // `TrackTimestampScale`'s `1.0` default is folded in on the typed surface
    // (`track_timestamp_scale`), with the on-disk presence preserved via
    // `track_timestamp_scale_explicit`.
    let track_timing: Vec<TrackTiming> = tracks
        .iter()
        .map(|t| TrackTiming {
            default_duration: t.timing_raw.default_duration,
            default_decoded_field_duration: t.timing_raw.default_decoded_field_duration,
            track_timestamp_scale_explicit: t.timing_raw.track_timestamp_scale,
        })
        .collect();

    // Per-stream `TrackCodecTiming` (RFC 9559 §5.1.4.1.25 + §5.1.4.1.26),
    // indexed by stream index. A record surfaces for every track (the two
    // elements sit on `TrackEntry` directly, not in a gating master). Both
    // carry the spec default `0`, folded in on the typed surface
    // (`codec_delay` / `seek_pre_roll`); the on-disk presence is preserved
    // via the `*_explicit` accessors so a re-muxer doesn't materialise an
    // element the source omitted.
    let track_codec_timing: Vec<TrackCodecTiming> = tracks
        .iter()
        .map(|t| TrackCodecTiming {
            codec_delay_explicit: t.codec_timing_raw.0,
            seek_pre_roll_explicit: t.codec_timing_raw.1,
        })
        .collect();

    // Per-stream `TrackIdentity` (RFC 9559 §5.1.4.1.18 / .19 / .20 / .23 / .4 /
    // .5 / .12 / .24), indexed by stream index. A record surfaces for every
    // track (every element sits on `TrackEntry` directly, no gating master).
    // String / link fields stay `Option` (no spec default); the three flag
    // defaults (`1`) are folded in on the typed surface, with the on-disk
    // presence preserved via the `*_explicit` accessors.
    let track_identity: Vec<TrackIdentity> = tracks
        .iter()
        .map(|t| TrackIdentity {
            name: t.name.clone(),
            codec_name: t.codec_name.clone(),
            language: t.language.clone(),
            language_bcp47: t.language_bcp47.clone(),
            flag_enabled: t.flag_enabled,
            flag_default: t.flag_default,
            flag_lacing: t.flag_lacing,
            attachment_links: t.attachment_links.clone(),
        })
        .collect();

    // Per-stream `VideoInterlacing` (RFC 9559 §5.1.4.1.28.1 + §5.1.4.1.28.2),
    // indexed by stream index. `None` for non-video tracks and for video
    // tracks whose `TrackEntry` had no `Video` master; for everything else
    // the spec defaults (FlagInterlaced=0, FieldOrder=2) are materialised
    // by `parse_video`.
    let video_interlacings: Vec<Option<VideoInterlacing>> = tracks
        .iter()
        .map(|t| {
            t.interlacing_raw.map(|(flag, fo)| VideoInterlacing {
                flag: FlagInterlaced::from_raw(flag),
                field_order_raw: fo,
            })
        })
        .collect();

    // Per-stream `VideoGeometry` (RFC 9559 §5.1.4.1.28.8..§5.1.4.1.28.14),
    // indexed by stream index. `None` for tracks with no `Video` master.
    // PixelCrop defaults (§5.1.4.1.28.8..11) are materialised as `0` by
    // `parse_video`; the typed surface materialises the §5.1.4.1.28.12 /
    // §5.1.4.1.28.13 derived defaults for DisplayWidth / DisplayHeight
    // (`PixelWidth - crop_left - crop_right` and `PixelHeight - crop_top -
    // crop_bottom`) only when DisplayUnit is `0` (pixels) and the file
    // omitted the explicit element, per the spec note "If the DisplayUnit
    // of the same TrackEntry is 0, then the default value ...; else, there
    // is no default value".
    // Per-stream `VideoColour` (RFC 9559 §5.1.4.1.28.16), indexed by stream
    // index. `None` for non-video tracks and for video tracks whose `Video`
    // master carried no `Colour` child. When the `Colour` master was present
    // but a particular child was absent, `parse_video` materialises the spec
    // default in `RawColour` (`2` for matrix/transfer/primaries, `0` for the
    // chroma siting / range / bits-per-channel) — see the per-field doc on
    // [`VideoColour`].
    let video_colours: Vec<Option<VideoColour>> = tracks
        .iter()
        .map(|t| {
            t.colour_raw.as_ref().map(|c| VideoColour {
                matrix_coefficients: MatrixCoefficients::from_raw(c.matrix_coefficients),
                bits_per_channel: c.bits_per_channel,
                chroma_subsampling_horz: c.chroma_subsampling_horz,
                chroma_subsampling_vert: c.chroma_subsampling_vert,
                cb_subsampling_horz: c.cb_subsampling_horz,
                cb_subsampling_vert: c.cb_subsampling_vert,
                chroma_siting_horz: ChromaSitingHorz::from_raw(c.chroma_siting_horz),
                chroma_siting_vert: ChromaSitingVert::from_raw(c.chroma_siting_vert),
                range: ColourRange::from_raw(c.range),
                transfer_characteristics: TransferCharacteristics::from_raw(
                    c.transfer_characteristics,
                ),
                primaries: Primaries::from_raw(c.primaries),
                max_cll: c.max_cll,
                max_fall: c.max_fall,
                mastering_metadata: c.mastering_metadata,
            })
        })
        .collect();

    // Per-stream `StereoMode` (RFC 9559 §5.1.4.1.28.3), indexed by stream
    // index. `None` when the track has no `Video` master; the spec default
    // `0` (mono) is already materialised in `parse_video` so a `Video`
    // master with no explicit `StereoMode` decodes as `Some(StereoMode::Mono)`.
    let video_stereo_modes: Vec<Option<StereoMode>> = tracks
        .iter()
        .map(|t| t.stereo_mode_raw.map(StereoMode::from_raw))
        .collect();

    // Per-stream `OldStereoMode` (RFC 9559 §5.1.4.1.28.5, id `0x53B9`), indexed
    // by stream index. `None` unless the legacy element was physically on disk
    // — `parse_video` does not materialise a default for it, since a modern
    // file legitimately has no `OldStereoMode`. Kept separate from
    // `video_stereo_modes` because the two value spaces are incompatible
    // (§18.10).
    let video_old_stereo_modes: Vec<Option<OldStereoMode>> = tracks
        .iter()
        .map(|t| t.old_stereo_mode_raw.map(OldStereoMode::from_raw))
        .collect();

    // Per-stream `Projection` (RFC 9559 §5.1.4.1.28.41), indexed by stream
    // index. `None` for non-video tracks and for video tracks whose `Video`
    // master carried no `Projection` child. `parse_video` materialises the
    // spec defaults inside `RawProjection` (ProjectionType `0` rectangular,
    // pose components `0.0`) — so an empty `Projection` master decodes to a
    // fully-typed identity projection.
    let video_projections: Vec<Option<Projection>> = tracks
        .iter()
        .map(|t| {
            t.projection_raw.as_ref().map(|p| Projection {
                projection_type: ProjectionType::from_raw(p.projection_type_raw),
                private: p.private.clone(),
                pose_yaw: p.pose_yaw,
                pose_pitch: p.pose_pitch,
                pose_roll: p.pose_roll,
            })
        })
        .collect();

    // Per-stream `AlphaMode` (RFC 9559 §5.1.4.1.28.4), indexed by stream
    // index. `None` for tracks with no `Video` master; the spec default `0`
    // ([`AlphaMode::None`]) is materialised inside `parse_video` so an empty
    // `Video` master decodes as `Some(AlphaMode::None)`.
    let video_alpha_modes: Vec<Option<AlphaMode>> = tracks
        .iter()
        .map(|t| t.alpha_mode_raw.map(AlphaMode::from_raw))
        .collect();

    // Per-stream `AspectRatioType` (RFC 9559 Appendix A.24 "Reclaimed"),
    // indexed by stream index. `None` whenever the file did not carry the
    // element — the reclaimed appendix specifies no default, so absence is
    // never synthesised.
    let video_aspect_ratio_types: Vec<Option<u64>> =
        tracks.iter().map(|t| t.aspect_ratio_type_raw).collect();

    // Per-stream `UncompressedFourCC` (RFC 9559 §5.1.4.1.28.15), indexed by
    // stream index. `None` whenever the file did not carry the element
    // (§5.1.4.1.28.15 Table 11 makes it mandatory only when
    // `CodecID == "V_UNCOMPRESSED"` and there is no spec default).
    let video_uncompressed_fourccs: Vec<Option<UncompressedFourCC>> = tracks
        .iter()
        .map(|t| {
            t.uncompressed_fourcc_raw
                .as_ref()
                .map(|raw| UncompressedFourCC { bytes: raw.clone() })
        })
        .collect();

    let video_geometries: Vec<Option<VideoGeometry>> = tracks
        .iter()
        .map(|t| {
            t.geometry_raw
                .map(|(top, bottom, left, right, dw_raw, dh_raw, unit_raw)| {
                    let unit = DisplayUnit::from_raw(unit_raw);
                    let display_width = if dw_raw != 0 {
                        // Explicit DisplayWidth (range "not 0") overrides the
                        // derivation in every DisplayUnit mode.
                        Some(dw_raw)
                    } else if matches!(unit, DisplayUnit::Pixels) {
                        // Derived pixel-mode default: PixelWidth - crop_left
                        // - crop_right, only when it does not underflow
                        // (a malformed file with crops bigger than the encoded
                        // width produces `None` instead of an underflowed
                        // value).
                        t.width.checked_sub(left).and_then(|v| v.checked_sub(right))
                    } else {
                        None
                    };
                    let display_height = if dh_raw != 0 {
                        Some(dh_raw)
                    } else if matches!(unit, DisplayUnit::Pixels) {
                        t.height
                            .checked_sub(top)
                            .and_then(|v| v.checked_sub(bottom))
                    } else {
                        None
                    };
                    VideoGeometry {
                        pixel_crop_top: top,
                        pixel_crop_bottom: bottom,
                        pixel_crop_left: left,
                        pixel_crop_right: right,
                        display_width,
                        display_height,
                        display_unit: unit,
                        display_width_explicit: (dw_raw != 0).then_some(dw_raw),
                        display_height_explicit: (dh_raw != 0).then_some(dh_raw),
                    }
                })
        })
        .collect();

    // Per-stream Header-Stripping prefix (RFC 9559 §5.1.4.1.31.6 algo 3): the
    // bytes to prepend to each de-laced frame to undo a Block-scoped
    // Header-Stripping chain. Empty when there's nothing to undo or the chain
    // contains a step the container can't reverse — see
    // `compute_header_strip_prefix`.
    let header_strip_prefixes: Vec<Vec<u8>> = content_encodings
        .iter()
        .map(|ce| {
            ce.as_ref()
                .and_then(compute_header_strip_prefix)
                .unwrap_or_default()
        })
        .collect();

    // Position at the first Cluster. The schema gives `Cluster` no
    // `minOccurs`, so a Segment with zero Clusters — a metadata-only
    // file carrying just Info / Tracks / Chapters / Tags / Attachments —
    // is legal: open succeeds, `next_packet` reports a clean `Error::Eof`
    // (the reader is parked at the Segment end), and `seek_to` fails
    // with `Error::Unsupported` since there is nothing to land on.
    input.seek(SeekFrom::Start(
        first_cluster_offset.or(park_at).unwrap_or(segment_data_end),
    ))?;

    // Segment\Info\Duration is in Matroska timecode ticks (timecode_scale ns
    // per tick), stored as a float. Translate to microseconds.
    let duration_micros: i64 = if info.duration > 0.0 {
        (info.duration * (timecode_scale_ns as f64) / 1_000.0) as i64
    } else {
        0
    };

    // Build reverse map: stream index → MKV TrackNumber.
    let mut track_number_by_index: Vec<u64> = vec![0; streams.len()];
    for (num, &idx) in &track_index_by_number {
        track_number_by_index[idx as usize] = *num;
    }

    let mut demuxer = MkvDemuxer {
        input,
        ebml_header,
        streams,
        track_index_by_number,
        track_number_by_index,
        segment_data_start,
        segment_data_end,
        cluster_state: ClusterState::Idle,
        out_queue: std::collections::VecDeque::new(),
        time_base,
        metadata,
        duration_micros,
        segment_duration_ticks: (info.duration.is_finite() && info.duration > 0.0)
            .then_some(info.duration as u64),
        cues,
        cue_points,
        timecode_scale_ns,
        segment_linking: info.linking,
        tags: typed_tags,
        editions,
        attachments,
        seek_entries,
        crc_status,
        validated_cluster_starts: std::collections::HashSet::new(),
        track_operations,
        apply_track_operations: false,
        virtual_consumers,
        last_virtual_origin: None,
        content_encodings,
        header_strip_prefixes,
        prores_streams: tracks
            .iter()
            .map(|t| t.codec_id_string == "V_PRORES")
            .collect(),
        video_interlacings,
        video_geometries,
        video_colours,
        video_stereo_modes,
        video_old_stereo_modes,
        video_projections,
        video_alpha_modes,
        video_aspect_ratio_types,
        video_uncompressed_fourccs,
        block_addition_mappings,
        track_translates,
        track_legacy,
        max_block_addition_ids,
        last_block_additions: None,
        last_block_group_meta: None,
        track_audience_flags,
        track_audio,
        track_timing,
        track_codec_timing,
        track_identity,
        cluster_records: Vec::new(),
        cluster_record_by_offset: std::collections::HashMap::new(),
        resilient,
        damage_events,
        resync_floor: 0,
        first_cluster_offset,
        last_seek_strategy: None,
        segment_unknown_size: seg.size == VINT_UNKNOWN_SIZE,
        track_uid_to_index,
        chapter_uid_to_index,
        attachment_uid_to_index,
        edition_uid_to_index,
        tag_metadata_entries,
        segment_index: 0,
        segments: vec![SegmentRecord {
            document_offset: 0,
            data_offset: segment_data_start,
            unknown_size: seg.size == VINT_UNKNOWN_SIZE,
            timestamp_scale_ns: timecode_scale_ns,
            start_ns: 0,
            duration_ns: (info.duration.is_finite() && info.duration > 0.0)
                .then_some((info.duration * timecode_scale_ns as f64) as u64),
            track_map: tracks
                .iter()
                .enumerate()
                .map(|(i, t)| (t.number, Some(i as u32)))
                .collect(),
        }],
        chain: None,
        first_segment: None,
        chain_refused_at: None,
        stream_track_identity: tracks
            .iter()
            .map(|t| (t.codec_id_string.clone(), t.track_type))
            .collect(),
        default_duration_ns: tracks
            .iter()
            .map(|t| t.timing_raw.default_duration.filter(|&d| d > 0))
            .collect(),
        max_end_out: 0,
        stream_params_generation: 0,
        incomplete_tail: None,
        cut_reported: false,
        cluster_map: std::collections::BTreeMap::new(),
        walk_cluster: None,
        walk_log: Vec::new(),
        walk_contiguous: false,
        codec_delay_ticks: tracks
            .iter()
            .map(|t| {
                let ns = t.codec_timing_raw.0.unwrap_or(0);
                let scale = timecode_scale_ns.max(1);
                i64::try_from(ns.saturating_add(scale / 2) / scale).unwrap_or(0)
            })
            .collect(),
        timestamps_as_written: false,
        seek_precision: SeekPrecision::default(),
        active_streams: None,
        damage_events_total,
        encrypted_bytes_kept: 0,
        crc_bytes_checked: 0,
    };
    demuxer.layouts_from_first_frames();
    Ok(demuxer)
}

/// How far into the Cluster stream [`MkvDemuxer::layouts_from_first_frames`]
/// reads (bytes past the first Cluster) before giving up.
const FIRST_FRAME_PEEK_BYTES: u64 = 4 << 20;

/// How the most recent [`Demuxer::seek_to`] located the Cluster it landed
/// on — see [`MkvDemuxer::seek_strategy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SeekStrategy {
    /// A `Cues` lookup (RFC 9559 §22): one jump to the
    /// `CueClusterPosition` of the last `CuePoint` at or before the target.
    Cues,
    /// No usable `Cues`: a byte-offset search over the Cluster run. Each
    /// probe reads one bounded window inside the unexplored byte range,
    /// resynchronises on the next vetted `Cluster` header inside it and
    /// reads that Cluster's `Timestamp`. The probe point is interpolated
    /// from the bracketing Timestamps (the Segment `Duration` standing in
    /// for the Segment end until a later Cluster is seen), falling back
    /// to the midpoint whenever an interpolated probe fails to halve the
    /// range — a handful of positioned reads on a steady-bitrate file,
    /// never more than ~2·log2(clusters), instead of one per Cluster.
    Bisection,
    /// No usable `Cues` and the bisection premise failed — a vetted
    /// Cluster whose `Timestamp` was out of storage order, or the probe
    /// budget ran out: the linear Cluster-`Timestamp` walk from the first
    /// Cluster found the landing instead.
    LinearScan,
}

/// What kind of damage a resilient demux recovered from — see
/// [`DamageEvent`] and [`MkvDemuxer::damage_events`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum DamageKind {
    /// A Top-Level master element (id given) failed to parse during the
    /// open-time Segment walk. Whatever the parser lifted before the
    /// error was kept; the rest of the element was skipped.
    DamagedMaster(u32),
    /// Bytes that should have held an element could not be parsed at all
    /// — the walk scanned forward and resumed at the next recognisable
    /// Top-Level element ID.
    GarbageData,
    /// A `SimpleBlock` or `BlockGroup` whose element was whole but whose
    /// contents do not parse (a lace whose sizes overrun the Block, a
    /// truncated Block header, a malformed child). Only that Block was
    /// dropped; the walk went on with the next element of the Cluster.
    DamagedBlock,
    /// A corrupt element inside the Cluster stream made `next_packet`
    /// resynchronise on a later Top-Level element (usually the next
    /// `Cluster` — the resynchronisation unit RFC 9559 §5.1.3.2
    /// anticipates for damaged streams). Packets between the damage and
    /// the resume offset are lost.
    ClusterStream,
    /// The Segment's declared size ran past the physical end of the
    /// input (a truncated file that kept its original headers). The walk
    /// was clamped to the bytes that exist; `bytes_skipped` is the
    /// number of declared-but-missing bytes.
    SegmentTruncated,
    /// Damage with no recovery point after it: no further Top-Level
    /// element could be found between the damage and the Segment end.
    /// The tail is dropped and the stream ends cleanly.
    UnrecoverableTail,
    /// A `Cues` entry selected by `seek_to` lied: its
    /// `CueClusterPosition` (RFC 9559 §5.1.5.1.2.2 — "the Segment
    /// Position of the Cluster containing the associated Block") did not
    /// land on a parseable `Cluster` header inside the Segment, or the
    /// landed Cluster's `Timestamp` proved the promised `CueTime`
    /// impossible (RFC 9559 §11.2 bounds a Block's distance from its
    /// Cluster's `Timestamp` at 32768 Track Ticks). The classic
    /// real-world shape is a stale index — a file edited or truncated
    /// after the `Cues` element was written. The resilient seek fell
    /// back to the linear Cluster-`Timestamp` scan instead of feeding
    /// `next_packet` garbage (packet loss through resynchronisation) or
    /// silently overshooting the target; `offset` is the lying target
    /// offset, `resumed_at` the Cluster the fallback landed on (`None`
    /// when the scan found nothing either), and `bytes_skipped` is `0`
    /// (nothing was given up — the seek re-resolved through a different
    /// index). See also [`MkvDemuxer::audit_cues`] for the whole-index
    /// audit of the same trust classes.
    CueLie,
}

/// One recovery performed by a resilient demux ([`open_resilient`] /
/// [`open_resilient_typed`]).
///
/// RFC 9559 §26 deliberately leaves error handling to the Reader; this
/// record is how our Reader reports what it decided. `offset` is the
/// absolute input offset where the damage was detected, `resumed_at` the
/// offset parsing resumed at (`None` when the tail was unrecoverable),
/// and `bytes_skipped` how much input the recovery gave up on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DamageEvent {
    kind: DamageKind,
    offset: u64,
    resumed_at: Option<u64>,
    bytes_skipped: u64,
}

impl DamageEvent {
    /// What kind of damage was recovered from.
    pub fn kind(&self) -> DamageKind {
        self.kind
    }

    /// Absolute input offset where the damage was detected.
    pub fn offset(&self) -> u64 {
        self.offset
    }

    /// Absolute input offset where parsing resumed — `None` when no
    /// recovery point existed and the rest of the Segment was dropped.
    pub fn resumed_at(&self) -> Option<u64> {
        self.resumed_at
    }

    /// Number of input bytes the recovery skipped over (or dropped, for
    /// an unrecoverable tail / truncated Segment).
    pub fn bytes_skipped(&self) -> u64 {
        self.bytes_skipped
    }
}

/// How a `Cues` entry lied — see [`CueAuditFinding`] and
/// [`MkvDemuxer::audit_cues`].
///
/// RFC 9559 makes the index pure metadata: every `CueClusterPosition` /
/// `CueTime` / `CueRelativePosition` / `CueBlockNumber` claim is
/// restated information about bytes that exist elsewhere in the
/// Segment, so each claim can be checked against the Segment itself.
/// The audit distinguishes the ways a claim can fail to hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CueLieKind {
    /// The `CueTrack` (RFC 9559 §5.1.5.1.2.1) names a track number no
    /// `TrackEntry` in this Segment declares — the classic remnant of a
    /// re-mux that dropped a track without re-indexing. `seek_to` never
    /// consults such an entry (it filters by track), so this is
    /// diagnostic only.
    UnknownTrack,
    /// The `CueClusterPosition` target (`segment_data_start +` Segment
    /// Position, RFC 9559 Section 16) sits at or past the Segment data
    /// end — for a truncated file, the referenced Cluster is simply
    /// gone.
    TargetOutOfSegment,
    /// The target offset is inside the Segment but no `Cluster` element
    /// header parses there (garbage bytes, the middle of another
    /// element, or a different Top-Level element entirely).
    TargetNotCluster,
    /// The target *is* a `Cluster` header, but its declared (bounded)
    /// body runs past the Segment data end — the index told the truth
    /// when it was written and the file lost its tail afterwards. A
    /// seek landing here still yields the packets that physically fit
    /// (resilient mode), so this is the mildest finding class.
    ClusterTruncated,
    /// The landed Cluster's `Timestamp` (§5.1.3.1) proves the promised
    /// `CueTime` impossible: RFC 9559 §11.2 stores Block timestamps as
    /// 16-bit signed Track-Tick offsets from the Cluster `Timestamp`
    /// (absolute = `Timestamp + rel × TrackTimestampScale`, `rel >=
    /// -32768`), so a Cluster whose `Timestamp` exceeds `CueTime +
    /// 32768 × TrackTimestampScale` cannot contain the promised Block.
    /// The audit uses `max(TrackTimestampScale, 1.0)` as the scale so a
    /// sub-1.0 scale can only make the check more lenient — zero false
    /// positives on spec-legal files. [`CueAuditFinding::detail`]
    /// carries the landed Cluster `Timestamp`.
    TimestampImpossible,
    /// The `CueRelativePosition` (§5.1.5.1.2.3) does not resolve to a
    /// `SimpleBlock` / `BlockGroup` header inside the target Cluster's
    /// body — it points past the body end, at unparseable bytes, or at
    /// some other element. `seek_to` already degrades this to a
    /// cluster-start walk, so the entry still seeks, just without the
    /// promised precision.
    RelativePositionInvalid,
    /// The `CueBlockNumber` (§5.1.5.1.2.5, 1-based, spec range "not 0")
    /// exceeds the number of `SimpleBlock` / `BlockGroup` children the
    /// target Cluster actually holds (or is the spec-illegal `0`).
    /// [`CueAuditFinding::detail`] carries the number of Blocks found.
    /// Like [`RelativePositionInvalid`](Self::RelativePositionInvalid),
    /// `seek_to` degrades this to a cluster-start walk.
    BlockNumberOutOfRange,
}

/// One lie found by [`MkvDemuxer::audit_cues`]: a single `Cues` claim
/// that the Segment's actual bytes contradict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CueAuditFinding {
    kind: CueLieKind,
    entry_index: usize,
    track: u64,
    cue_time: u64,
    cluster_offset: u64,
    target_offset: u64,
    detail: Option<u64>,
}

impl CueAuditFinding {
    /// Which trust class failed.
    pub fn kind(&self) -> CueLieKind {
        self.kind
    }

    /// 0-based index of the entry in the audited seek table (the same
    /// denormalised per-`CueTrackPositions` order `seek_to` consults —
    /// one row per `CueTrackPositions`, sorted by (track, time)).
    pub fn entry_index(&self) -> usize {
        self.entry_index
    }

    /// The entry's `CueTrack` value (a Matroska track number).
    pub fn track(&self) -> u64 {
        self.track
    }

    /// The entry's `CueTime` in Segment Ticks (the file's
    /// `TimestampScale`).
    pub fn cue_time(&self) -> u64 {
        self.cue_time
    }

    /// The entry's `CueClusterPosition` as stored — a Segment Position
    /// (RFC 9559 Section 16), relative to the first Segment-data byte.
    pub fn cluster_offset(&self) -> u64 {
        self.cluster_offset
    }

    /// The absolute input offset the `CueClusterPosition` resolves to
    /// (`segment_data_start + cluster_offset`, saturating).
    pub fn target_offset(&self) -> u64 {
        self.target_offset
    }

    /// Kind-specific evidence: the landed Cluster `Timestamp` for
    /// [`CueLieKind::TimestampImpossible`], the number of Blocks
    /// actually found for [`CueLieKind::BlockNumberOutOfRange`], `None`
    /// otherwise.
    pub fn detail(&self) -> Option<u64> {
        self.detail
    }
}

/// Report from [`MkvDemuxer::audit_cues`] — the whole-index audit of
/// every claim the `Cues` element makes about the Segment.
#[derive(Clone, Debug, Default)]
pub struct CueAuditReport {
    entries_checked: u64,
    findings: Vec<CueAuditFinding>,
    findings_total: u64,
}

impl CueAuditReport {
    /// How many seek-table entries were audited — one per
    /// `CueTrackPositions` (the same denormalised rows `seek_to`
    /// consults).
    pub fn entries_checked(&self) -> u64 {
        self.entries_checked
    }

    /// The recorded findings, in entry order, capped at 4096 rows on a
    /// hostile index; [`findings_total`](Self::findings_total) keeps the
    /// exact count either way.
    pub fn findings(&self) -> &[CueAuditFinding] {
        &self.findings
    }

    /// Exact number of lies found, uncapped.
    pub fn findings_total(&self) -> u64 {
        self.findings_total
    }

    /// `true` exactly when every audited claim held — the index can be
    /// trusted for seeking (offsets land on Clusters, times are
    /// consistent, fine-grained positions resolve to Blocks).
    pub fn is_truthful(&self) -> bool {
        self.findings_total == 0
    }
}

/// Findings cap for [`CueAuditReport`] — same bound the `webm::scan` /
/// `schema::validate` reports use, so a hostile index can't make the
/// audit allocate without bound.
const MAX_CUE_AUDIT_FINDINGS: usize = 4096;

/// How a `SeekHead` entry lied — see [`SeekAuditFinding`] and
/// [`MkvDemuxer::audit_seek_head`].
///
/// Like the `Cues`, the MetaSeek index is pure metadata: every
/// `SeekID` / `SeekPosition` pair (RFC 9559 §5.1.1.1) restates where a
/// Top-Level Element lives, so each claim can be checked against the
/// Segment itself. The stale shape is an index left behind by an edit
/// that moved elements; the hostile shape is a forged one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SeekLieKind {
    /// The `Seek` master omitted its `minOccurs: 1` `SeekPosition`
    /// child (§5.1.1.1.2). Parse time already surfaces this via
    /// [`SeekEntry::has_position`]` == false`; the audit counts it so
    /// the whole-index verdict covers it.
    MissingPosition,
    /// The `SeekID` payload isn't a decodable 1..=4-octet EBML ID
    /// (§5.1.1.1.1 — [`SeekEntry::seek_id`] returns `None`), so the
    /// claim cannot even be compared against the target.
    MalformedId,
    /// The `SeekPosition` target (`segment_data_start +` Segment
    /// Position, Section 16) sits at or past the Segment data end.
    TargetOutOfSegment,
    /// The target is inside the Segment but no element header parses
    /// there, or the header carries a different ID than the `SeekID`
    /// promised. [`SeekAuditFinding::found_id`] carries the ID that
    /// actually parsed (when one did).
    TargetMismatch,
}

/// One lie found by [`MkvDemuxer::audit_seek_head`]: a single MetaSeek
/// claim the Segment's actual bytes contradict.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeekAuditFinding {
    kind: SeekLieKind,
    entry_index: usize,
    seek_id: Option<u32>,
    seek_position: u64,
    target_offset: u64,
    found_id: Option<u32>,
}

impl SeekAuditFinding {
    /// Which trust class failed.
    pub fn kind(&self) -> SeekLieKind {
        self.kind
    }

    /// 0-based index into [`MkvDemuxer::seek_entries`] (document order,
    /// both SeekHeads of a two-`SeekHead` layout accumulated).
    pub fn entry_index(&self) -> usize {
        self.entry_index
    }

    /// The promised element ID ([`SeekEntry::seek_id`]) — `None` when
    /// the on-disk `SeekID` payload wasn't a 1..=4-octet ID.
    pub fn seek_id(&self) -> Option<u32> {
        self.seek_id
    }

    /// The entry's `SeekPosition` as stored (Segment Position).
    pub fn seek_position(&self) -> u64 {
        self.seek_position
    }

    /// The absolute input offset the `SeekPosition` resolves to.
    pub fn target_offset(&self) -> u64 {
        self.target_offset
    }

    /// For [`SeekLieKind::TargetMismatch`]: the element ID that
    /// actually parsed at the target (`None` when nothing parsed).
    pub fn found_id(&self) -> Option<u32> {
        self.found_id
    }
}

/// Report from [`MkvDemuxer::audit_seek_head`] — the whole-index audit
/// of every claim the MetaSeek (`SeekHead`) element makes.
#[derive(Clone, Debug, Default)]
pub struct SeekHeadAuditReport {
    entries_checked: u64,
    findings: Vec<SeekAuditFinding>,
    findings_total: u64,
}

impl SeekHeadAuditReport {
    /// How many `Seek` entries were audited — the full
    /// [`MkvDemuxer::seek_entries`] slice.
    pub fn entries_checked(&self) -> u64 {
        self.entries_checked
    }

    /// The recorded findings, in entry order, capped at 4096 rows;
    /// [`findings_total`](Self::findings_total) keeps the exact count.
    pub fn findings(&self) -> &[SeekAuditFinding] {
        &self.findings
    }

    /// Exact number of lies found, uncapped.
    pub fn findings_total(&self) -> u64 {
        self.findings_total
    }

    /// `true` exactly when every audited claim held — each `SeekID` /
    /// `SeekPosition` pair lands on an element header carrying exactly
    /// the promised ID.
    pub fn is_truthful(&self) -> bool {
        self.findings_total == 0
    }
}

/// What [`MkvDemuxer::probe_cue_target`] found at a `CueClusterPosition`
/// target offset.
#[derive(Clone, Copy)]
enum CueProbe {
    /// Target at or past the Segment data end.
    OutOfSegment,
    /// No `Cluster` element header parses at the target.
    NotCluster,
    /// A `Cluster` header parses at the target.
    Cluster {
        /// Absolute offset of the first body byte (after id+size).
        body_start: u64,
        /// Declared body end (`body_start + size`, unclamped) — `None`
        /// for an unknown-size Cluster.
        declared_end: Option<u64>,
        /// The Cluster's `Timestamp`, when one was found among the
        /// leading children (§5.1.3.1 — SHOULD be first; `CRC-32` /
        /// `Position` / `PrevSize` / `SilentTracks` tolerated in
        /// front).
        timestamp: Option<u64>,
    },
}

/// The 4-byte Top-Level element IDs a resync scan re-anchors on. Every
/// direct child of `Segment` defined by RFC 9559 uses a 4-byte ID, which
/// is what makes byte-level scanning viable: a single flags byte can't
/// fake one. The legacy `SignatureSlot` (staged `legacy-element-ids.md`;
/// a removed *global* element whose 4-byte ID sits in the same class) is
/// a valid re-anchor too: the walk recognises and skips it, so anchoring
/// on one recovers more bytes than scanning past it.
const TOP_LEVEL_IDS: [u32; 9] = [
    ids::CLUSTER,
    ids::CUES,
    ids::TRACKS,
    ids::INFO,
    ids::TAGS,
    ids::CHAPTERS,
    ids::ATTACHMENTS,
    ids::SEEK_HEAD,
    ids::SIGNATURE_SLOT,
];

/// Child-element IDs that legitimately start a `Cluster` body. Used to
/// validate a scanned `Cluster` candidate: after the id+size header, the
/// first child must itself parse and carry one of these IDs (RFC 9559
/// §5.1.3.1 usage note — `Timestamp` SHOULD be the first child, or the
/// second after a `CRC-32`; the rest covers writers that put `Position` /
/// `PrevSize` / a block first anyway).
const CLUSTER_FIRST_CHILD_IDS: [u32; 8] = [
    ids::TIMECODE,
    ids::CRC32,
    ids::POSITION,
    ids::PREV_SIZE,
    ids::SILENT_TRACKS,
    ids::SIMPLE_BLOCK,
    ids::BLOCK_GROUP,
    ids::ENCRYPTED_BLOCK,
];

/// Scan `[from, end)` for the next plausible Top-Level element and return
/// the absolute offset of its ID byte, or `None` when the range holds no
/// recovery point.
///
/// This is the damaged-stream resynchronisation primitive: all RFC 9559
/// Top-Level elements carry 4-byte EBML IDs (class-D), so scanning for
/// the ID byte pattern and then vetting the candidate is reliable in
/// practice. A candidate is accepted when:
///
/// * its element header parses,
/// * its size is bounded and its body ends inside `end` — or, for
///   `Cluster` only, the size is the unknown-size VINT (RFC 9559 permits
///   `unknownsizeallowed` on Segment and Cluster alone) or the bounded
///   body overruns `end` (a truncated final Cluster still yields its
///   parseable prefix; the caller clamps),
/// * for `Cluster`, the first child element also parses and carries a
///   known Cluster-child ID (see [`CLUSTER_FIRST_CHILD_IDS`]) — this
///   rejects most payload bytes that coincidentally spell the Cluster ID.
///
/// The reader position on return is unspecified; the caller seeks.
fn scan_top_level_element(r: &mut dyn ReadSeek, from: u64, end: u64) -> Result<Option<u64>> {
    // The scan looks at a little first and doubles what it takes each
    // time it finds nothing: in a stretch of dense damage the next
    // recovery point is usually a few bytes on, and a scan that pulled a
    // full-size chunk for each one would read the input thousands of
    // times over.
    const FIRST_CHUNK: usize = 512;
    const MAX_CHUNK: usize = 64 * 1024;
    if from >= end {
        return Ok(None);
    }
    let mut base = from;
    let mut chunk = FIRST_CHUNK;
    let mut buf = vec![0u8; chunk];
    // 3-byte carry so a candidate ID straddling two chunks is still seen.
    let mut carry: Vec<u8> = Vec::new();
    while base < end {
        buf.resize(chunk, 0);
        let want = ((end - base) as usize).min(chunk - carry.len());
        r.seek(SeekFrom::Start(base))?;
        let mut filled = 0usize;
        while filled < want {
            match r.read(&mut buf[carry.len() + filled..carry.len() + want]) {
                Ok(0) => break,
                Ok(n) => filled += n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if filled == 0 {
            return Ok(None);
        }
        // The chunk was read into `buf[carry.len()..]`; lay the carry from
        // the previous chunk in front of it so a 4-byte ID straddling the
        // boundary is still matched.
        let window_start = base - carry.len() as u64;
        for (i, b) in carry.iter().enumerate() {
            buf[i] = *b;
        }
        let window_len = carry.len() + filled;
        for i in 0..window_len.saturating_sub(3) {
            let id = u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
            if !TOP_LEVEL_IDS.contains(&id) {
                continue;
            }
            let candidate = window_start + i as u64;
            if let Some(hit) = vet_top_level_candidate(r, candidate, end)? {
                return Ok(Some(hit));
            }
        }
        // Next chunk; keep the last 3 bytes as carry.
        let keep = window_len.min(3);
        carry = buf[window_len - keep..window_len].to_vec();
        base = window_start + window_len as u64;
        chunk = (chunk * 2).min(MAX_CHUNK);
    }
    Ok(None)
}

/// Vet one scanned Top-Level candidate at `candidate` (see
/// [`scan_top_level_element`] for the acceptance rules). Returns
/// `Some(candidate)` on acceptance.
fn vet_top_level_candidate(r: &mut dyn ReadSeek, candidate: u64, end: u64) -> Result<Option<u64>> {
    r.seek(SeekFrom::Start(candidate))?;
    let hdr = match read_element_header(&mut *r) {
        Ok(h) => h,
        Err(_) => return Ok(None),
    };
    let body_start = match r.stream_position() {
        Ok(p) => p,
        Err(_) => return Ok(None),
    };
    if hdr.id == ids::CLUSTER {
        // Unknown-size is legal on Cluster; a bounded body overrunning
        // `end` is accepted too (truncated final Cluster — the caller
        // clamps the walk). Vet the first child.
        let first_child = match read_element_header(&mut *r) {
            Ok(c) => c,
            Err(_) => return Ok(None),
        };
        if CLUSTER_FIRST_CHILD_IDS.contains(&first_child.id) {
            return Ok(Some(candidate));
        }
        return Ok(None);
    }
    // Non-Cluster masters must be bounded and fit.
    if hdr.size == VINT_UNKNOWN_SIZE {
        return Ok(None);
    }
    if body_start.saturating_add(hdr.size) > end {
        return Ok(None);
    }
    Ok(Some(candidate))
}

/// Window one bisection probe reads at its start offset. Big enough to
/// hold a whole typical Cluster header plus leading children, small
/// enough that a probe costs one modest byte-range request.
const PROBE_CHUNK: usize = 64 * 1024;
/// Ceiling the probe window grows to (doubling per read) while a window
/// held no vetted Cluster header — a Cluster at the RFC 9559 §25.1
/// recommended ceiling (5 MB) is crossed in a handful of reads.
const PROBE_CHUNK_MAX: usize = 1024 * 1024;
/// Hard cap on bisection probes per seek: 2^40 bytes of Cluster run halve
/// to a window in 24 steps; the margin absorbs gaps and false candidates.
const BISECT_MAX_PROBES: u32 = 96;
/// Bytes carried from one probe window into the next so a candidate
/// whose header and leading children straddle the boundary is vetted
/// with context instead of a second read.
const PROBE_CARRY: usize = 64;

/// Child-element IDs the bisection vet accepts in a `Cluster` body: the
/// RFC 9559 §5.1.3 children, the reclaimed `EncryptedBlock` (Appendix
/// A.15) and legacy direct `Block` children the stream walk tolerates,
/// `SilentTracks` (Appendix A.1), `CRC-32` and `Void`.
const CLUSTER_CHILD_IDS: [u32; 12] = [
    ids::TIMECODE,
    ids::CRC32,
    ids::POSITION,
    ids::PREV_SIZE,
    ids::SILENT_TRACKS,
    ids::SIMPLE_BLOCK,
    ids::BLOCK_GROUP,
    ids::ENCRYPTED_BLOCK,
    ids::VOID,
    ids::BLOCK,
    ids::BLOCK_DURATION,
    ids::REFERENCE_BLOCK,
];

/// Number of leading Cluster children the in-window vet walks.
const PROBE_VET_CHILDREN: usize = 8;

/// Most Clusters the Cues-less seek remembers (about 3 MiB of map).
const MAX_CLUSTER_MAP: usize = 65_536;

/// A Cluster the demuxer has seen: where it is, and the (Timestamp,
/// offset) of the next Cluster when the two were found back to back.
#[derive(Clone, Copy, Debug)]
struct KnownCluster {
    at: ClusterProbe,
    successor: Option<(u64, u64)>,
}

/// One confirmed `Cluster` located by a bisection probe.
#[derive(Clone, Copy, Debug)]
struct ClusterProbe {
    /// Absolute offset of the Cluster's Element ID byte.
    offset: u64,
    /// The Cluster's `Timestamp` (Segment Ticks).
    timestamp: u64,
    /// Absolute offset of the first byte after the Cluster (clamped to the
    /// Segment end) when its size is known; `None` for an unknown-size
    /// Cluster, whose end only the next Top-Level element defines.
    next: Option<u64>,
}

enum WindowVet {
    Accept(ClusterProbe),
    Reject,
    /// The window ended before the vet could reach the `Timestamp`.
    NeedMore,
}

/// Vet a `Cluster` candidate whose Element ID starts at `buf[0]` (absolute
/// offset `abs`) using only the bytes in `buf`. Accepted when the header
/// parses, the body is bounded by `end` (an overrun is tolerated only
/// when `tolerate_overrun`, the resilient reader's truncated final
/// Cluster), every leading child seen (up to [`PROBE_VET_CHILDREN`])
/// parses with a known Cluster-child ID and a body inside the Cluster,
/// and a `Timestamp` precedes the first block — the RFC 9559 §5.1.3.1
/// usage note (first child, or second after a `CRC-32`) widened to the
/// `Position` / `PrevSize` / `SilentTracks` / `Void` prefixes the stream
/// walk tolerates. Payload bytes that spell the Cluster ID fail one of
/// these checks with overwhelming probability; the boundary check in
/// [`probe_cluster_from`] catches the remainder.
fn vet_cluster_in_window(buf: &[u8], abs: u64, end: u64, tolerate_overrun: bool) -> WindowVet {
    // A window that reaches the end of the data cannot be extended: a
    // header or value cut short there is a rejection, not a NeedMore.
    let window_is_final = abs.saturating_add(buf.len() as u64) >= end;
    let cut_short = || {
        if window_is_final {
            WindowVet::Reject
        } else {
            WindowVet::NeedMore
        }
    };
    let mut cur = std::io::Cursor::new(buf);
    let hdr = match read_element_header(&mut cur) {
        Ok(h) if h.id == ids::CLUSTER => h,
        Ok(_) => return WindowVet::Reject,
        // Longest header: 4-byte ID + 8-byte size.
        Err(_) if buf.len() < 12 => return cut_short(),
        Err(_) => return WindowVet::Reject,
    };
    let body_start = abs.saturating_add(hdr.header_len as u64);
    let (limit, next) = if hdr.size == VINT_UNKNOWN_SIZE {
        (end, None)
    } else {
        let declared = body_start.saturating_add(hdr.size);
        if declared > end {
            if !tolerate_overrun {
                return WindowVet::Reject;
            }
            (end, Some(end))
        } else {
            (declared, Some(declared))
        }
    };
    let mut pos = body_start;
    let mut timestamp: Option<u64> = None;
    let mut children = 0usize;
    while pos < limit && children < PROBE_VET_CHILDREN {
        let rel = (pos - abs) as usize;
        if rel >= buf.len() {
            break;
        }
        let mut c = std::io::Cursor::new(&buf[rel..]);
        let child = match read_element_header(&mut c) {
            Ok(h) => h,
            // A child header cut by the window's end: not a verdict
            // unless the window is the data's end.
            Err(_) if buf.len() - rel < 12 => return cut_short(),
            Err(_) => return WindowVet::Reject,
        };
        if child.size == VINT_UNKNOWN_SIZE || !CLUSTER_CHILD_IDS.contains(&child.id) {
            return WindowVet::Reject;
        }
        let child_body = pos.saturating_add(child.header_len as u64);
        let child_end = child_body.saturating_add(child.size);
        if child_end > limit {
            return WindowVet::Reject;
        }
        match child.id {
            ids::TIMECODE => {
                if child.size == 0 || child.size > 8 {
                    return WindowVet::Reject;
                }
                let v_rel = (child_body - abs) as usize;
                let v_end = v_rel + child.size as usize;
                if v_end > buf.len() {
                    return cut_short();
                }
                let mut v = 0u64;
                for &b in &buf[v_rel..v_end] {
                    v = (v << 8) | b as u64;
                }
                timestamp = Some(v);
                break;
            }
            ids::SIMPLE_BLOCK | ids::BLOCK_GROUP | ids::ENCRYPTED_BLOCK | ids::BLOCK => {
                // A block before any Timestamp: not a Cluster the seek
                // could land on (the stream walk needs the Timestamp
                // first too).
                return WindowVet::Reject;
            }
            _ => {}
        }
        pos = child_end;
        children += 1;
    }
    match timestamp {
        Some(ts) => WindowVet::Accept(ClusterProbe {
            offset: abs,
            timestamp: ts,
            next,
        }),
        None if pos >= limit => WindowVet::Reject,
        None => cut_short(),
    }
}

/// Fill `buf` from `r` (retrying `Interrupted`), returning the number of
/// bytes read; stops early at end of input.
fn read_fully(r: &mut dyn ReadSeek, buf: &mut [u8]) -> usize {
    let mut filled = 0usize;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    filled
}

/// Re-vet a candidate at `abs` with a full window read at the candidate
/// itself (the window that found it ended before its `Timestamp`).
fn vet_cluster_via_reader(
    r: &mut dyn ReadSeek,
    abs: u64,
    end: u64,
    tolerate_overrun: bool,
) -> Result<Option<ClusterProbe>> {
    let want = (end.saturating_sub(abs) as usize).min(PROBE_CHUNK);
    let mut buf = vec![0u8; want];
    r.seek(SeekFrom::Start(abs))?;
    let n = read_fully(r, &mut buf);
    buf.truncate(n);
    Ok(
        match vet_cluster_in_window(&buf, abs, end, tolerate_overrun) {
            WindowVet::Accept(p) => Some(p),
            _ => None,
        },
    )
}

/// Is the element right after `c` a Top-Level element (or `Void`), the
/// way a real Cluster's successor must be? Payload bytes impersonating a
/// Cluster header are followed by more payload. Checked from `window`
/// (absolute start `window_start`) when the successor's header lies in
/// it, otherwise with one positioned read. An unknown-size candidate has
/// no declared end to check and is taken at face value — the
/// conservative verdict (the stream walk after landing resynchronises on
/// garbage the same way it does for any damaged unknown-size run).
fn confirm_cluster_boundary(
    r: &mut dyn ReadSeek,
    c: ClusterProbe,
    end: u64,
    window: &[u8],
    window_start: u64,
) -> Result<bool> {
    let Some(next) = c.next else {
        return Ok(true);
    };
    if next >= end {
        return Ok(true);
    }
    let successor_ok = |h: Result<crate::ebml::ElementHeader>| match h {
        Ok(h) => TOP_LEVEL_IDS.contains(&h.id) || h.id == ids::VOID,
        Err(_) => false,
    };
    if next >= window_start {
        let rel = (next - window_start) as usize;
        if rel + 12 <= window.len() {
            let mut cur = std::io::Cursor::new(&window[rel..]);
            return Ok(successor_ok(read_element_header(&mut cur)));
        }
    }
    r.seek(SeekFrom::Start(next))?;
    Ok(successor_ok(read_element_header(&mut *r)))
}

/// Bisection probe: the first confirmed `Cluster` whose Element ID starts
/// in `[from, scan_end)`, or `None` when the range holds none. Bodies
/// are bounded by `end` (the Segment end), not by `scan_end`: a Cluster
/// that starts inside the range and runs past it is a hit. Reads
/// `[from, …)` in windows ([`PROBE_CHUNK`], doubling to
/// [`PROBE_CHUNK_MAX`] while nothing vets), scanning each for the 4-byte
/// Cluster ID and vetting candidates in place
/// ([`vet_cluster_in_window`]); a candidate too close to the window's
/// end is deferred to the next window (which starts [`PROBE_CARRY`]
/// bytes early) or, when there is no next window, re-read at itself. A
/// vetted candidate is then confirmed by its boundary
/// ([`confirm_cluster_boundary`]) unless it starts exactly at
/// `trusted_at` — the byte right after a Cluster the caller already
/// trusts, where the element found is that Cluster's successor by
/// construction. One positioned read per window, at most one more for
/// the boundary.
///
/// The reader position on return is unspecified; the caller seeks.
fn probe_cluster_from(
    r: &mut dyn ReadSeek,
    from: u64,
    scan_end: u64,
    end: u64,
    tolerate_overrun: bool,
    trusted_at: Option<u64>,
) -> Result<Option<ClusterProbe>> {
    let scan_end = scan_end.min(end);
    if from >= scan_end {
        return Ok(None);
    }
    let cluster_id = ids::CLUSTER.to_be_bytes();
    let mut chunk = PROBE_CHUNK;
    let mut base = from;
    let mut carry: Vec<u8> = Vec::new();
    let mut buf: Vec<u8> = Vec::new();
    while base < scan_end {
        let want = ((end - base) as usize).min(chunk);
        buf.clear();
        buf.extend_from_slice(&carry);
        buf.resize(carry.len() + want, 0);
        r.seek(SeekFrom::Start(base))?;
        let carry_len = carry.len();
        let filled = read_fully(r, &mut buf[carry_len..]);
        if filled == 0 {
            return Ok(None);
        }
        buf.truncate(carry_len + filled);
        let window_start = base - carry_len as u64;
        let window_end = window_start + buf.len() as u64;
        let has_next_window = window_end < scan_end;
        let mut i = 0usize;
        while i + 4 <= buf.len() {
            let abs = window_start + i as u64;
            if abs >= scan_end {
                return Ok(None);
            }
            if buf[i..i + 4] != cluster_id {
                i += 1;
                continue;
            }
            if has_next_window && buf.len() - i <= PROBE_CARRY {
                // Vet it with context from the next window instead.
                break;
            }
            let vetted = match vet_cluster_in_window(&buf[i..], abs, end, tolerate_overrun) {
                WindowVet::Accept(p) => Some(p),
                WindowVet::Reject => None,
                WindowVet::NeedMore => vet_cluster_via_reader(r, abs, end, tolerate_overrun)?,
            };
            if let Some(p) = vetted
                && (trusted_at == Some(abs)
                    || confirm_cluster_boundary(r, p, end, &buf, window_start)?)
            {
                return Ok(Some(p));
            }
            i += 1;
        }
        let keep = buf.len().min(PROBE_CARRY);
        carry = buf[buf.len() - keep..].to_vec();
        base = window_end;
        chunk = (chunk * 2).min(PROBE_CHUNK_MAX);
    }
    Ok(None)
}

/// What follows a Cluster, as [`walk_to_successor`] found it.
enum Successor {
    /// The next Cluster.
    Cluster(ClusterProbe),
    /// Nothing before the limit: the Cluster is the last one there.
    Nothing,
    /// The walk met something it could not step over.
    Unknown,
}

/// Most elements [`walk_to_successor`] steps over.
const SUCCESSOR_WALK_BUDGET: usize = 65_536;

/// Find the Cluster after `lo` by stepping over `lo`'s children — each
/// one a header read and a hop over its body — instead of searching
/// `lo`'s bytes for a Cluster ID. For an unknown-size Cluster that is
/// the difference between a few hundred small reads and reading the
/// whole Cluster. Top-Level elements between the two Clusters are
/// stepped over as well. `limit` bounds the walk (a Cluster starting at
/// or past it is not looked at).
fn walk_to_successor(
    r: &mut dyn ReadSeek,
    lo: ClusterProbe,
    limit: u64,
    end: u64,
    tolerate_overrun: bool,
) -> Result<Successor> {
    r.seek(SeekFrom::Start(lo.offset))?;
    let Ok(head) = read_element_header(&mut *r) else {
        return Ok(Successor::Unknown);
    };
    if head.id != ids::CLUSTER {
        return Ok(Successor::Unknown);
    }
    let mut pos = r.stream_position()?;
    if head.size != VINT_UNKNOWN_SIZE {
        pos = pos.saturating_add(head.size);
    }
    for _ in 0..SUCCESSOR_WALK_BUDGET {
        if pos >= limit.min(end) {
            return Ok(Successor::Nothing);
        }
        r.seek(SeekFrom::Start(pos))?;
        let Ok(e) = read_element_header(&mut *r) else {
            return Ok(Successor::Unknown);
        };
        if e.id == ids::CLUSTER {
            return Ok(
                match vet_cluster_via_reader(r, pos, end, tolerate_overrun)? {
                    Some(c) => Successor::Cluster(c),
                    None => Successor::Unknown,
                },
            );
        }
        if e.size == VINT_UNKNOWN_SIZE {
            return Ok(Successor::Unknown);
        }
        let body = r.stream_position()?;
        match body.checked_add(e.size) {
            Some(next) if next <= end => pos = next,
            _ => return Ok(Successor::Unknown),
        }
    }
    Ok(Successor::Unknown)
}

/// Byte offset at which an interpolated Cues-less seek probe starts.
///
/// The estimate is the point of `[lo_off, hi_off)` whose share of the
/// range equals the target's share of `[lo_ts, hi_ts]` (Cluster bytes
/// taken as roughly proportional to Cluster time). The Cluster holding
/// the target starts *before* the byte the estimate names, and a probe
/// returns the first Cluster at or after its start, so the probe is
/// pulled back by `back_off` (one Cluster length, as sampled from the
/// lower bracket) to land on the wanted Cluster rather than its
/// successor. Clamped into the range; `hi_ts` must exceed `lo_ts`.
fn interpolation_offset(
    lo_off: u64,
    hi_off: u64,
    lo_ts: u64,
    hi_ts: u64,
    target: u64,
    back_off: u64,
) -> u64 {
    let span = (hi_off - lo_off) as u128;
    let num = (target.clamp(lo_ts, hi_ts) - lo_ts) as u128;
    let den = (hi_ts - lo_ts) as u128;
    let estimate = lo_off + (span * num / den) as u64;
    estimate
        .saturating_sub(back_off)
        .min(hi_off.saturating_sub(1))
        .max(lo_off)
}

#[derive(Default)]
struct SegmentInfo {
    timecode_scale: u64,
    duration: f64,
    /// Linked-Segment Info elements (RFC 9559 §5.1.2.1..§5.1.2.8),
    /// surfaced via [`MkvDemuxer::segment_linking`].
    linking: SegmentLinking,
}

/// Result of validating the `CRC-32` element (RFC 8794 §11.3.1) on one
/// Top-Level master element of the Segment.
///
/// In Matroska, every Top-Level master element SHOULD carry a `CRC-32`
/// child as its first element (RFC 9559 §6.2). The demuxer checks the
/// elements it parses up front (Info, Tracks, Tags, Cues, Chapters,
/// Attachments, SeekHead) **and** each Cluster as it first opens it,
/// recording whether the stored CRC matched the IEEE CRC-32 of the rest
/// of the element's data. Elements with no `CRC-32` child are not
/// represented here — absence of a status means "no CRC to check,"
/// which the spec explicitly permits.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct CrcStatus {
    /// EBML element ID of the Top-Level master that carried the `CRC-32`
    /// child (e.g. [`ids::TRACKS`], [`ids::INFO`]).
    pub element_id: u32,
    /// CRC-32 value stored in the file (little-endian decoded).
    pub stored: u32,
    /// CRC-32 the demuxer computed over the element's remaining data.
    pub computed: u32,
}

impl CrcStatus {
    /// True when the stored CRC matched the recomputed one — i.e. the
    /// element's data is intact per its own checksum.
    pub fn is_valid(&self) -> bool {
        self.stored == self.computed
    }
}

/// Per-Cluster typed record (RFC 9559 §5.1.3.2 — `Position`, §5.1.3.3 —
/// `PrevSize`). Captured as the demuxer first opens each Cluster through
/// [`Demuxer::next_packet`] or [`Demuxer::seek_to`]; absent fields stay
/// `None` because both `Position` and `PrevSize` are optional children
/// (`maxOccurs: 1`, no `minOccurs`).
///
/// Surfaced through [`MkvDemuxer::cluster_records`] as the demuxer walks
/// the Segment, ordered by first-encounter time. A given Cluster is
/// recorded at most once even when a back-then-forward seek revisits it —
/// the `body_offset` field is the dedup key.
///
/// `Position` is the Segment Position (Section 16) of the Cluster — the
/// distance from the first octet of the Cluster's id to the byte right
/// after the Segment's id+size header. It MUST equal `0` in live streams,
/// where the Cluster's own offset isn't determined ahead of time. The
/// `body_offset` field is the absolute file offset of the Cluster's body
/// (the byte right after its id+size header); consumers can subtract the
/// Cluster's header length from `body_offset - segment_data_start` to
/// recover the expected `Position` value and verify it against the
/// recorded one.
///
/// `PrevSize` is the size of the previous Cluster element in octets —
/// useful for backward playback. RFC 9559 §5.1.3.3 doesn't constrain how
/// "size" is measured (id + size header + data, vs. data only), but in
/// practice writers report the full element size, matching what a
/// reverse walker would consume to step back across the previous
/// Cluster.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ClusterRecord {
    /// Absolute file offset of the Cluster's body (the byte right after
    /// its id+size header). Stable across re-seeks; used as the dedup
    /// key when the demuxer revisits the same Cluster.
    pub body_offset: u64,
    /// `Position` element value (RFC 9559 §5.1.3.2) if the Cluster
    /// carried one. `None` when absent — common, since `Position` is
    /// optional and many writers omit it. A value of `Some(0)` is the
    /// spec convention for live streams.
    pub position: Option<u64>,
    /// `PrevSize` element value (RFC 9559 §5.1.3.3) if the Cluster
    /// carried one. `None` when absent — common on the very first
    /// Cluster of a Segment (no previous Cluster to size), and on
    /// writers that don't bother emitting it.
    pub prev_size: Option<u64>,
    /// `SilentTracks > SilentTrackNumber` values (RFC 9559 Appendix A.1 /
    /// A.2, ids `0x5854` / `0x58D7`) carried by this Cluster, in on-disk
    /// order. The list of track numbers "not used in that part of the
    /// stream" — useful when overlay tracks are present. Empty when the
    /// Cluster has no `SilentTracks` child (the overwhelmingly common
    /// case — the element is deprecated, `maxver: 0`, but historical
    /// Writers emit it). A track marked silent here MAY become active
    /// again in a later Cluster (A.2).
    pub silent_track_numbers: Vec<u64>,
    /// `EncryptedBlock` payloads (RFC 9559 Appendix A.15, id `0xAF`) carried
    /// directly by this Cluster, in on-disk order. Each entry is the raw,
    /// still-Transformed (encrypted and/or signed) block body — structurally
    /// like a `SimpleBlock` but with its contents opaque to the container.
    /// Empty for the overwhelmingly common case (the element is reclaimed
    /// and effectively never written by modern Writers); surfaced verbatim
    /// so a reader handling its own decryption, or a re-muxer copying a
    /// legacy stream, can recover the bytes. The container performs no
    /// decryption and exposes no track binding — `EncryptedBlock` carries no
    /// usable track-number header once Transformed.
    pub encrypted_blocks: Vec<Vec<u8>>,
}

/// One `SeekHead > Seek` entry (RFC 9559 §5.1.1.1) — the MetaSeek index
/// row that points a single Top-Level Element to its Segment Position.
///
/// The `SeekHead` element (RFC 9559 §5.1.1, also known as MetaSeek) is an
/// index of Top-Level Element locations within the Segment. A reader can
/// walk it to jump straight to `Cues` / `Tracks` / `Tags` / `Chapters` /
/// `Attachments` / a second `SeekHead` without scanning the whole file
/// (RFC 9559 §4.5, §6.3). The in-tree demuxer does not *need* the
/// `SeekHead` to navigate — it walks the Segment children directly and
/// uses the `Cues` index for time seeks — so this is a pure inspection /
/// re-mux surface, surfaced through [`MkvDemuxer::seek_entries`].
///
/// Each `Seek` carries exactly one [`SeekID`] (§5.1.1.1.1, a 4-byte binary
/// EBML ID of a Top-Level Element) and exactly one [`SeekPosition`]
/// (§5.1.1.1.2, the Segment Position — Section 16 — of that element). The
/// raw `SeekID` bytes are surfaced verbatim via [`seek_id_bytes`] because
/// a writer MAY reference an element this build doesn't recognise; the
/// decoded [`seek_id`] convenience reads the same bytes as a big-endian
/// `u32` EBML ID for the common case of a known element.
///
/// [`SeekID`]: SeekEntry::seek_id_bytes
/// [`SeekPosition`]: SeekEntry::seek_position
/// [`seek_id_bytes`]: SeekEntry::seek_id_bytes
/// [`seek_id`]: SeekEntry::seek_id
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SeekEntry {
    /// Raw `SeekID` bytes (RFC 9559 §5.1.1.1.1, id `0x53AB`) — the binary
    /// EBML ID of the referenced Top-Level Element, normally 4 bytes but
    /// surfaced verbatim (a writer MAY emit a shorter / longer encoding, or
    /// reference an element this build doesn't recognise).
    seek_id_bytes: Vec<u8>,
    /// `SeekPosition` value (RFC 9559 §5.1.1.1.2, id `0x53AC`) — the
    /// Segment Position (Section 16: byte offset relative to the start of
    /// the first Segment Data byte) of the referenced element. Add the
    /// Segment's data-start offset to convert to an absolute file offset.
    seek_position: u64,
    /// 1 if the file carried an explicit `SeekPosition` child, 0 otherwise.
    /// `SeekPosition` is `minOccurs: 1`, so a missing one is malformed; we
    /// surface the entry anyway (with `seek_position == 0`) for inspection
    /// rather than dropping it.
    has_position: bool,
}

impl SeekEntry {
    /// Raw `SeekID` bytes (RFC 9559 §5.1.1.1.1) — the binary EBML ID of the
    /// referenced Top-Level Element, surfaced verbatim. Normally 4 bytes.
    pub fn seek_id_bytes(&self) -> &[u8] {
        &self.seek_id_bytes
    }

    /// The `SeekID` decoded as a big-endian EBML element ID (RFC 9559
    /// §5.1.1.1.1). Returns `None` when the on-disk `SeekID` payload isn't
    /// 1..=4 bytes (so the entry can't be a standard 32-bit-class EBML ID)
    /// — the raw bytes stay available via [`seek_id_bytes`]. Compare against
    /// [`crate::ids`] constants (e.g. `ids::CUES`, `ids::TRACKS`) to route a
    /// recognised reference.
    ///
    /// [`seek_id_bytes`]: SeekEntry::seek_id_bytes
    pub fn seek_id(&self) -> Option<u32> {
        let b = &self.seek_id_bytes;
        if b.is_empty() || b.len() > 4 {
            return None;
        }
        let mut v = 0u32;
        for &byte in b {
            v = (v << 8) | byte as u32;
        }
        Some(v)
    }

    /// `SeekPosition` (RFC 9559 §5.1.1.1.2) — the Segment Position
    /// (Section 16) of the referenced element: a byte offset relative to
    /// the first byte of Segment Data, *not* an absolute file offset. Add
    /// the Segment's data-start to get an absolute offset. A malformed
    /// entry that omitted the mandatory child surfaces `0` here; use
    /// [`has_position`] to distinguish.
    ///
    /// [`has_position`]: SeekEntry::has_position
    pub fn seek_position(&self) -> u64 {
        self.seek_position
    }

    /// Whether the entry carried an explicit `SeekPosition` child. `false`
    /// only for a malformed `Seek` missing the `minOccurs: 1` element.
    pub fn has_position(&self) -> bool {
        self.has_position
    }
}

/// Linked-Segment metadata from a Segment's `Info` element (RFC 9559
/// §5.1.2.1..§5.1.2.8 + Section 17).
///
/// A Linked Segment is a set of Segments that a player treats as one
/// logical presentation. Two mechanisms exist: *Hard Linking*, where each
/// Segment names the previous / next Segment by UID ([`prev_uuid`] /
/// [`next_uuid`], §17.1); and a shared [`families`] UID that groups all
/// Segments of a Linked Segment regardless of order. The `*_filename`
/// fields carry display-only filenames — the spec is explicit that the
/// UIDs, not the filenames, are authoritative for identifying neighbours
/// (§5.1.2.4, §5.1.2.6).
///
/// All fields are absent (`None` / empty) on the common standalone
/// Segment that participates in no linking. This is a pure container
/// surface: it records the UIDs and filenames verbatim and performs no
/// cross-file resolution.
///
/// [`prev_uuid`]: SegmentLinking::prev_uuid
/// [`next_uuid`]: SegmentLinking::next_uuid
/// [`families`]: SegmentLinking::families
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct SegmentLinking {
    /// `SegmentUUID` (RFC 9559 §5.1.2.1, id `0x73A4`) — the 128-bit UID
    /// identifying this Segment among others. Verbatim bytes (normally
    /// exactly 16). `None` when the Segment carried none; REQUIRED only
    /// when the Segment is part of a Linked Segment.
    pub segment_uuid: Option<Vec<u8>>,
    /// `SegmentFilename` (RFC 9559 §5.1.2.2, id `0x7384`) — a filename
    /// corresponding to this Segment. Display convenience only.
    pub segment_filename: Option<String>,
    /// `PrevUUID` (RFC 9559 §5.1.2.3, id `0x3CB923`) — UID of the previous
    /// Segment in a Hard-Linked chain. `None` on the first Segment of a
    /// chain (and on standalone Segments). MUST NOT equal
    /// [`Self::segment_uuid`].
    pub prev_uuid: Option<Vec<u8>>,
    /// `PrevFilename` (RFC 9559 §5.1.2.4, id `0x3C83AB`) — display filename
    /// of the previous Linked Segment. [`Self::prev_uuid`] is authoritative.
    pub prev_filename: Option<String>,
    /// `NextUUID` (RFC 9559 §5.1.2.5, id `0x3EB923`) — UID of the next
    /// Segment in a Hard-Linked chain. `None` on the last Segment of a
    /// chain (and on standalone Segments). MUST NOT equal
    /// [`Self::segment_uuid`].
    pub next_uuid: Option<Vec<u8>>,
    /// `NextFilename` (RFC 9559 §5.1.2.6, id `0x3E83BB`) — display filename
    /// of the next Linked Segment. [`Self::next_uuid`] is authoritative.
    pub next_filename: Option<String>,
    /// `SegmentFamily` (RFC 9559 §5.1.2.7, id `0x4444`) — UID(s) all
    /// Segments of a Linked Segment share. The element is unbounded, so a
    /// Segment may belong to several families; each entry is a 128-bit UID
    /// (normally 16 bytes). Empty when the Segment declares none.
    pub families: Vec<Vec<u8>>,
    /// `ChapterTranslate` (RFC 9559 §5.1.2.8, id `0x6924`) masters, in
    /// document order. Each maps this Segment's UID to the internal segment
    /// value a Chapter Codec uses. Empty when the Segment carries none.
    pub chapter_translates: Vec<ChapterTranslate>,
}

impl SegmentLinking {
    /// True when none of the linked-Segment elements were present — the
    /// common standalone-Segment case. Callers can skip the whole surface
    /// with a single check.
    pub fn is_empty(&self) -> bool {
        self.segment_uuid.is_none()
            && self.segment_filename.is_none()
            && self.prev_uuid.is_none()
            && self.prev_filename.is_none()
            && self.next_uuid.is_none()
            && self.next_filename.is_none()
            && self.families.is_empty()
            && self.chapter_translates.is_empty()
    }

    /// True when this Segment is Hard-Linked to a neighbour — it names a
    /// previous and/or next Segment by UID (RFC 9559 §17.1).
    pub fn is_hard_linked(&self) -> bool {
        self.prev_uuid.is_some() || self.next_uuid.is_some()
    }
}

/// One `Segment\Info\ChapterTranslate` master (RFC 9559 §5.1.2.8): the
/// mapping between this Segment and the internal segment value a Chapter
/// Codec addresses. This lets a file be remuxed (acquiring a new
/// SegmentUUID) without rewriting the opaque chapter-codec command data —
/// only the mapping changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChapterTranslate {
    /// `ChapterTranslateID` (RFC 9559 §5.1.2.8.1, id `0x69A5`,
    /// `minOccurs: 1`) — the binary value representing this Segment in the
    /// chapter-codec data. Its format depends on
    /// [`Self::codec`] (see RFC 9559 §5.1.7.1.4.15). Empty only on a
    /// malformed master missing the mandatory child.
    pub id: Vec<u8>,
    /// `ChapterTranslateCodec` (RFC 9559 §5.1.2.8.2, id `0x69BF`,
    /// `minOccurs: 1`) — the chapter codec the mapping applies to; the same
    /// value space as `ChapProcessCodecID` (Table 31: `0` = Matroska
    /// Script, `1` = DVD-menu).
    pub codec: u64,
    /// `ChapterTranslateEditionUID` (RFC 9559 §5.1.2.8.3, id `0x69FC`,
    /// unbounded) — the chapter editions this mapping applies to. Empty
    /// means it applies to *all* editions using [`Self::codec`]
    /// (§5.1.2.8.3).
    pub edition_uids: Vec<u64>,
}

/// One `Segment\Tracks\TrackEntry\TrackTranslate` master (RFC 9559
/// §5.1.4.1.27): the mapping between a `TrackEntry` and the track value a
/// Chapter Codec addresses. A Chapter Codec (DVD-menu, Matroska Script) may
/// need to reference a specific track but does not know how Matroska
/// identifies tracks; this mapping lets a file be remuxed (acquiring new
/// `TrackNumber` / `TrackUID` values) without rewriting the opaque
/// chapter-codec command data — only the mapping changes.
///
/// The `TrackEntry`-level twin of [`ChapterTranslate`] (the Segment-level
/// mapping), surfaced per stream via [`MkvDemuxer::track_translates`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackTranslate {
    /// `TrackTranslateTrackID` (RFC 9559 §5.1.4.1.27.1, id `0x66A5`,
    /// `minOccurs: 1`) — the binary value the chapter codec uses to name
    /// this `TrackEntry`. Its format depends on [`Self::codec`] (the
    /// `ChapProcessCodecID`, see RFC 9559 §5.1.7.1.4.15) and is **not** a
    /// Matroska `TrackUID` / `TrackNumber`; the container surfaces it
    /// verbatim and never interprets it. Empty only on a malformed master
    /// missing the mandatory child.
    pub track_id: Vec<u8>,
    /// `TrackTranslateCodec` (RFC 9559 §5.1.4.1.27.2, id `0x66BF`,
    /// `minOccurs: 1`) — the chapter codec the mapping applies to; the same
    /// value space as `ChapProcessCodecID` (Table 31: `0` = Matroska
    /// Script, `1` = DVD-menu).
    pub codec: u64,
    /// `TrackTranslateEditionUID` (RFC 9559 §5.1.4.1.27.3, id `0x66FC`,
    /// unbounded) — the chapter editions this mapping applies to. Empty
    /// means it applies to *all* editions found in the Segment using
    /// [`Self::codec`] (§5.1.4.1.27.3 usage note).
    pub edition_uids: Vec<u64>,
}

/// The reclaimed Appendix-A `TrackEntry`-level legacy elements (RFC 9559
/// Appendix A.19..A.23 + A.28..A.32), surfaced per stream via
/// [`MkvDemuxer::track_legacy`].
///
/// These are historical Matroska `TrackEntry` children the RFC 9559 core
/// body no longer documents, but whose Element IDs remain reserved in the
/// registry (Section 27.x) and which historical Writers still emit. The
/// container surfaces them verbatim so a faithful re-mux round-trips them;
/// none is interpreted. Every field carries no spec default or range — the
/// Appendix gives only type / id / path / documentation — so absence is
/// always observable (`None` / empty `Vec`).
///
/// Two distinct families share this record:
///
/// * **Codec-description metadata** (A.19..A.22): `codec_settings`
///   (`CodecSettings`, utf-8), `codec_info_urls` (`CodecInfoURL`, string),
///   `codec_download_urls` (`CodecDownloadURL`, string), and `decode_all`
///   (`CodecDecodeAll`, uinteger — `1` if the codec can decode damaged data).
/// * **`TrackOverlay`** (A.23) — the overlay-track fallback list, *ordered*
///   per the appendix note ("The order of multiple TrackOverlay matters; the
///   first one is the one that should be used").
/// * **DivXTrickTrack pairing** (A.28..A.32): the Smooth FF/RW companion
///   references — `trick_track_uid`, `trick_track_segment_uid`,
///   `trick_track_flag`, `trick_master_track_uid`,
///   `trick_master_track_segment_uid`.
///
/// [`TrackLegacy::is_empty`] reports the all-absent state — the overwhelmingly
/// common case for a modern file, in which case the typed accessor returns
/// `None` rather than a hollow record.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct TrackLegacy {
    /// `CodecSettings` (RFC 9559 Appendix A.19, id `0x3A9697`, utf-8) — a
    /// string describing the encoding settings used. `None` when absent.
    pub codec_settings: Option<String>,
    /// `CodecInfoURL` (RFC 9559 Appendix A.20, id `0x3B4040`, string) — URLs
    /// with information about the codec used, in on-disk order. The appendix
    /// does not bound the occurrence count, so this is a `Vec`; the common
    /// case is empty (no element) or a single entry.
    pub codec_info_urls: Vec<String>,
    /// `CodecDownloadURL` (RFC 9559 Appendix A.21, id `0x26B240`, string) —
    /// URLs to download the codec, in on-disk order (see
    /// [`Self::codec_info_urls`] for the multiplicity rationale).
    pub codec_download_urls: Vec<String>,
    /// `CodecDecodeAll` (RFC 9559 Appendix A.22, id `0xAA`, uinteger) — `1`
    /// if the codec can decode potentially damaged data. Surfaced verbatim
    /// (`None` when absent); see [`TrackLegacy::can_decode_damaged`] for the
    /// boolean predicate.
    pub decode_all: Option<u64>,
    /// `MinCache` (RFC 9559 Appendix A.16, id `0x6DE7`, uinteger) — the
    /// minimum number of frames a player should be able to cache during
    /// playback (`0` = the reference pseudo-cache system is not used).
    /// Surfaced verbatim (`None` when absent); a present `0` is distinct from
    /// absence.
    pub min_cache: Option<u64>,
    /// `MaxCache` (RFC 9559 Appendix A.17, id `0x6DF8`, uinteger) — the
    /// maximum cache size necessary to store referenced frames and the
    /// current frame (`0` = no cache needed). Surfaced verbatim (`None` when
    /// absent).
    pub max_cache: Option<u64>,
    /// `TrackOffset` (RFC 9559 Appendix A.18, id `0x537F`, signed integer) —
    /// a value, in Matroska Ticks (nanoseconds), to add to the Block's
    /// Timestamp to adjust the track's playback offset. Surfaced verbatim
    /// (`None` when absent); the container does not apply it.
    pub track_offset: Option<i64>,
    /// `GammaValue` (RFC 9559 Appendix A.25, id `0x2FB523`, float) — the
    /// gamma value, nested in the `Video` master. `None` when absent.
    pub gamma_value: Option<f64>,
    /// `FrameRate` (RFC 9559 Appendix A.26, id `0x2383E3`, float) —
    /// informational frames-per-second for a constant-frame-rate track,
    /// nested in the `Video` master. The appendix marks it informational and
    /// not for VFR; surfaced verbatim (`None` when absent), never used for
    /// timing by the container.
    pub frame_rate: Option<f64>,
    /// `ChannelPositions` (RFC 9559 Appendix A.27, id `0x7D7B`, binary) — a
    /// table of horizontal angles for each successive channel, nested in the
    /// `Audio` master. Surfaced verbatim (`None` when absent).
    pub channel_positions: Option<Vec<u8>>,
    /// `TrackOverlay` (RFC 9559 Appendix A.23, id `0x6FAB`, uinteger) — the
    /// `TrackNumber`(s) of tracks to play instead of this one when this track
    /// has a gap on `SilentTracks`. **Order is load-bearing** per the appendix:
    /// the first entry is preferred, then the second, etc. Surfaced in on-disk
    /// order so the preference chain is preserved.
    pub track_overlays: Vec<u64>,
    /// `TrickTrackUID` (RFC 9559 Appendix A.28, id `0xC0`, uinteger) — the
    /// `TrackUID` of the Smooth FF/RW companion track in the paired EBML
    /// structure. `None` when absent.
    pub trick_track_uid: Option<u64>,
    /// `TrickTrackSegmentUID` (RFC 9559 Appendix A.29, id `0xC1`, binary) —
    /// the `SegmentUUID` of the Segment containing [`Self::trick_track_uid`].
    /// Surfaced verbatim (`None` when absent); a non-16-byte payload is
    /// preserved as-is for inspection.
    pub trick_track_segment_uid: Option<Vec<u8>>,
    /// `TrickTrackFlag` (RFC 9559 Appendix A.30, id `0xC6`, uinteger) — `1`
    /// if this video track *is* a Smooth FF/RW track. Surfaced verbatim
    /// (`None` when absent); see [`TrackLegacy::is_trick_track`].
    pub trick_track_flag: Option<u64>,
    /// `TrickMasterTrackUID` (RFC 9559 Appendix A.31, id `0xC7`, uinteger) —
    /// the `TrackUID` of the normal-speed video track this Smooth FF/RW track
    /// corresponds to. `None` when absent.
    pub trick_master_track_uid: Option<u64>,
    /// `TrickMasterTrackSegmentUID` (RFC 9559 Appendix A.32, id `0xC4`,
    /// binary) — the `SegmentUUID` of the Segment containing
    /// [`Self::trick_master_track_uid`]. Surfaced verbatim (`None` when
    /// absent).
    pub trick_master_track_segment_uid: Option<Vec<u8>>,
}

impl TrackLegacy {
    /// `true` when every reclaimed legacy element was absent on disk — the
    /// common case for a modern file. The typed accessor returns `None`
    /// rather than an all-absent record, so a `Some(_)` result always carries
    /// at least one populated field.
    pub fn is_empty(&self) -> bool {
        self.codec_settings.is_none()
            && self.codec_info_urls.is_empty()
            && self.codec_download_urls.is_empty()
            && self.decode_all.is_none()
            && self.min_cache.is_none()
            && self.max_cache.is_none()
            && self.track_offset.is_none()
            && self.gamma_value.is_none()
            && self.frame_rate.is_none()
            && self.channel_positions.is_none()
            && self.track_overlays.is_empty()
            && self.trick_track_uid.is_none()
            && self.trick_track_segment_uid.is_none()
            && self.trick_track_flag.is_none()
            && self.trick_master_track_uid.is_none()
            && self.trick_master_track_segment_uid.is_none()
    }

    /// Whether `CodecDecodeAll` (Appendix A.22) was present and non-zero —
    /// the codec can decode potentially damaged data. Returns `false` both
    /// when the element was absent and when it carried an explicit `0`; use
    /// [`Self::decode_all`] directly to tell those apart.
    pub fn can_decode_damaged(&self) -> bool {
        self.decode_all.unwrap_or(0) != 0
    }

    /// Whether `TrickTrackFlag` (Appendix A.30) was present and non-zero —
    /// this track is itself a Smooth FF/RW track. Returns `false` for both
    /// absence and an explicit `0`.
    pub fn is_trick_track(&self) -> bool {
        self.trick_track_flag.unwrap_or(0) != 0
    }
}

/// Check a Top-Level master element for a leading `CRC-32` child and, if
/// present, validate it. `body_start` / `body_end` bracket the element's
/// data (the bytes after its EBML header). On return the reader is left at
/// `body_start` so the caller's normal parse can proceed unchanged.
///
/// Per RFC 8794 §11.3.1 the `CRC-32` element, if used, MUST be the first
/// ordered child of its parent, and its 4-byte value is the IEEE CRC-32 of
/// all the parent's Element Data *except* the `CRC-32` element itself,
/// computed and stored little-endian. So we read the body once, peel off a
/// leading `CRC-32` child if there is one, and CRC the remainder.
///
/// Returns `Ok(None)` when the element has no leading `CRC-32` child (the
/// common, spec-permitted case) and `Ok(Some(status))` when one was found
/// and checked. Any short read leaves the reader rewound and yields
/// `Ok(None)` rather than failing the whole open — a torn checksum should
/// not make an otherwise-readable file un-demuxable.
fn validate_top_level_crc(
    r: &mut dyn ReadSeek,
    element_id: u32,
    body_start: u64,
    body_end: u64,
) -> Result<Option<CrcStatus>> {
    let Some(child) = peek_crc_child(r, body_start, body_end)? else {
        return Ok(None);
    };
    let computed = hash_range(r, child.data_start, body_end);
    // Always rewind for the caller, whatever the outcome.
    r.seek(SeekFrom::Start(body_start))?;
    Ok(Some(CrcStatus {
        element_id,
        stored: child.stored,
        computed: computed?,
    }))
}

/// A leading `CRC-32` child (RFC 8794 §11.3.1) of a master element.
struct CrcChild {
    /// The value stored in it.
    stored: u32,
    /// Where the data it covers starts: the byte after the child.
    data_start: u64,
}

/// Look at the first child of the master whose body is
/// `[body_start, body_end)`: is it a `CRC-32` element? Reads at most 16
/// bytes — a master without one (most Clusters) costs nothing more — and
/// leaves the reader at `body_start`.
fn peek_crc_child(
    r: &mut dyn ReadSeek,
    body_start: u64,
    body_end: u64,
) -> Result<Option<CrcChild>> {
    let len = body_end.saturating_sub(body_start);
    r.seek(SeekFrom::Start(body_start))?;
    // A CRC-32 child is 2 header bytes (id 0xBF + size 0x84) + 4 value
    // bytes. Anything shorter cannot carry one.
    if len < 6 {
        return Ok(None);
    }
    let mut head = [0u8; 16];
    let want = len.min(head.len() as u64) as usize;
    let got = read_fully(r, &mut head[..want]);
    r.seek(SeekFrom::Start(body_start))?;
    let head = &head[..got];
    let mut cur = std::io::Cursor::new(head);
    let Ok((id, _)) = read_vint(&mut cur, true) else {
        return Ok(None);
    };
    if id != ids::CRC32 as u64 {
        return Ok(None);
    }
    // A CRC-32 element is fixed at 4 bytes; a different size is
    // malformed — treat as "no CRC to check" rather than erroring.
    let Ok((4, _)) = read_vint(&mut cur, false) else {
        return Ok(None);
    };
    let at = cur.position() as usize;
    let Some(value) = head.get(at..at + 4) else {
        return Ok(None);
    };
    if at as u64 + 4 > len {
        return Ok(None);
    }
    Ok(Some(CrcChild {
        stored: u32::from_le_bytes([value[0], value[1], value[2], value[3]]),
        data_start: body_start + at as u64 + 4,
    }))
}

/// IEEE CRC-32 of the input bytes `[start, end)`, read in pieces — the
/// range is never held in memory. A range the input cannot supply in
/// full is an error.
fn hash_range(r: &mut dyn ReadSeek, start: u64, end: u64) -> Result<u32> {
    r.seek(SeekFrom::Start(start))?;
    let mut crc = crate::ebml::Crc32::new();
    let mut left = end.saturating_sub(start);
    // Whole-window pieces are read straight from the input (no
    // read-ahead past the range, which the caller is about to leave).
    let mut buf = vec![0u8; 64 * 1024];
    while left > 0 {
        let want = left.min(buf.len() as u64) as usize;
        let got = read_fully(r, &mut buf[..want]);
        crc.update(&buf[..got]);
        left -= got as u64;
        if got < want {
            return Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("EBML: element ends {left} bytes past the input (CRC-32 check)"),
            )));
        }
    }
    Ok(crc.finish())
}

#[derive(Default)]
struct TrackEntry {
    number: u64,
    /// `TrackUID` (RFC 9559 §5.1.4.1.2); needed for resolving
    /// `Tags.Targets.TagTrackUID` references back to a stream index.
    /// Zero means "not present in the file" which is technically illegal
    /// (TrackUID is mandatory) but we tolerate it.
    uid: u64,
    track_type: u64,
    codec_id_string: String,
    codec_private: Vec<u8>,
    sample_rate: f64,
    channels: u64,
    bit_depth: u64,
    width: u64,
    height: u64,
    /// Raw `(FlagInterlaced, FieldOrder)` captured from the `Video` master
    /// (RFC 9559 §5.1.4.1.28.1 / §5.1.4.1.28.2). `None` when the track is
    /// not a video track or the `Video` master was absent. When the `Video`
    /// master existed but neither child was present, the tuple holds the
    /// spec defaults (`0` = undetermined, `2` = undetermined) so the
    /// downstream typed surface materialises them.
    interlacing_raw: Option<(u64, u64)>,
    /// Raw video-geometry quartet captured from the `Video` master (RFC 9559
    /// §5.1.4.1.28.8..§5.1.4.1.28.14): `(PixelCropTop, PixelCropBottom,
    /// PixelCropLeft, PixelCropRight, DisplayWidth-or-0, DisplayHeight-or-0,
    /// DisplayUnit)`. `None` when the track has no `Video` master.
    /// Per §5.1.4.1.28.12 / .13 the spec ranges DisplayWidth /
    /// DisplayHeight as "not 0" — a `0` slot signals "absent from file"
    /// so the typed surface materialises the default (or returns `None`
    /// when there is no spec default).
    geometry_raw: Option<(u64, u64, u64, u64, u64, u64, u64)>,
    /// Raw `TrackOperation` (RFC 9559 §5.1.4.1.30) captured during the
    /// segment walk. Its `TrackPlaneUID` / `TrackJoinUID` references point
    /// at other tracks by `TrackUID`; they're resolved to stream indices
    /// after the full Tracks list is known. `None` when the TrackEntry has
    /// no `TrackOperation` child (the common case for ordinary tracks).
    track_operation: Option<RawTrackOperation>,
    /// `ContentEncodings` (RFC 9559 §5.1.4.1.31) for the track, parsed in
    /// on-disk order. Sorted into decode order (descending
    /// `ContentEncodingOrder`) when surfaced. `None` when the track declares
    /// no encodings (the common, uncompressed/unencrypted case).
    content_encodings: Option<ContentEncodings>,
    /// Raw `Colour` master (RFC 9559 §5.1.4.1.28.16) for the track, captured
    /// during the `Video` walk. `None` when the track is not a video track or
    /// its `Video` master carried no `Colour` child. When the `Colour` master
    /// existed but a particular sub-element was absent the raw record carries
    /// the spec default (e.g. `MatrixCoefficients` defaults to `2`) so the
    /// typed surface can fold defaults uniformly.
    colour_raw: Option<RawColour>,
    /// Raw `StereoMode` (RFC 9559 §5.1.4.1.28.3) captured during the `Video`
    /// walk. `None` when the track has no `Video` master. When the `Video`
    /// master exists but no `StereoMode` child is present, this carries the
    /// spec default `0` (mono) so the typed surface materialises it.
    stereo_mode_raw: Option<u64>,
    /// Raw `OldStereoMode` (RFC 9559 §5.1.4.1.28.5, id `0x53B9`) captured
    /// during the `Video` walk. Unlike `stereo_mode_raw`, the spec default is
    /// **not** materialised — this stays `None` unless the legacy element was
    /// physically on disk, because a modern file legitimately has no
    /// `OldStereoMode` at all. Surfaced verbatim through the separate
    /// [`OldStereoMode`] typed surface.
    old_stereo_mode_raw: Option<u64>,
    /// Raw `Projection` master (RFC 9559 §5.1.4.1.28.41) captured during the
    /// `Video` walk. `None` when the track is not a video track or its
    /// `Video` master carried no `Projection` child. When the `Projection`
    /// master existed but a particular sub-element was absent, the staging
    /// record carries the spec default (`ProjectionType` = `0` rectangular,
    /// pose-components `0.0`) so the typed surface can materialise an
    /// identity projection uniformly.
    projection_raw: Option<RawProjection>,
    /// Raw `AlphaMode` (RFC 9559 §5.1.4.1.28.4) captured during the `Video`
    /// walk. `None` when the track has no `Video` master; otherwise the
    /// spec default `0` is materialised so an empty `Video` master surfaces
    /// `Some(AlphaMode::None)` on the typed side.
    alpha_mode_raw: Option<u64>,
    /// Raw `AspectRatioType` (RFC 9559 Appendix A.24, id `0x54B3` — reclaimed)
    /// captured during the `Video` walk. `None` when the track has no `Video`
    /// master or the element was absent — the reclaimed appendix specifies
    /// no default, so absence does not materialise a synthetic value.
    aspect_ratio_type_raw: Option<u64>,
    /// Raw `UncompressedFourCC` (RFC 9559 §5.1.4.1.28.15) captured during the
    /// `Video` walk. `None` when the track has no `Video` master or the
    /// element was absent. The spec marks the field as a fixed-length 4-byte
    /// binary — a non-4-byte payload is preserved verbatim so callers can
    /// inspect the malformed file; the typed surface's `fourcc()` accessor
    /// returns `None` whenever the byte length isn't exactly 4.
    uncompressed_fourcc_raw: Option<Vec<u8>>,
    /// `Language` (RFC 9559 §5.1.4.1.19) — Matroska-form (ISO 639-2)
    /// tag for the track's primary language. `None` when the element
    /// was absent from the file; the spec default `"eng"` is *not*
    /// materialised here so the typed surface can distinguish
    /// "container said English" from "container said nothing".
    language: Option<String>,
    /// `LanguageBCP47` (RFC 9559 §5.1.4.1.20, `minver: 4`) — the track's
    /// language in [RFC5646] BCP-47 form. `None` when absent. When present,
    /// it supersedes any `Language` element in the same `TrackEntry` per the
    /// spec ("any Language elements ... MUST be ignored").
    language_bcp47: Option<String>,
    /// `Name` (RFC 9559 §5.1.4.1.18) — a human-readable track name. `None`
    /// when absent (the element has no spec default).
    name: Option<String>,
    /// `CodecName` (RFC 9559 §5.1.4.1.23) — a human-readable codec name.
    /// `None` when absent (no spec default).
    codec_name: Option<String>,
    /// `FlagEnabled` (RFC 9559 §5.1.4.1.4, `minver: 2`, default `1`). `None`
    /// when the on-disk element was absent; the `1` default is materialised
    /// on the typed [`TrackIdentity`] surface rather than here.
    flag_enabled: Option<u64>,
    /// `FlagDefault` (RFC 9559 §5.1.4.1.5, default `1`). `None` when absent;
    /// the default is materialised on the typed surface.
    flag_default: Option<u64>,
    /// `FlagLacing` (RFC 9559 §5.1.4.1.12, default `1`). `None` when absent;
    /// the default is materialised on the typed surface.
    flag_lacing: Option<u64>,
    /// `AttachmentLink` values (RFC 9559 §5.1.4.1.24, `maxver: 3`) — the
    /// `FileUID`s of attachments this codec uses, in on-disk order. RFC 9559
    /// prints `maxOccurs: 1`, but errata ID 8615 (Reported, Technical —
    /// transcribed in the staged `post-rfc9559-elements.md` §8) records that
    /// cap as bogus: a `TrackEntry` can carry several, so the element is
    /// modelled as a list. Spec-illegal `0`s (range "not 0") are dropped at
    /// parse time.
    attachment_links: Vec<u64>,
    /// `BlockAdditionMapping` masters (RFC 9559 §5.1.4.1.17) captured during
    /// the `TrackEntry` walk, one entry per master in on-disk order. Empty
    /// when the `TrackEntry` carried no `BlockAdditionMapping` child (the
    /// common case — the element only appears on tracks that use
    /// `BlockAdditional` to extend their on-disk format, e.g. WebM alpha
    /// or HDR dynamic metadata payloads).
    block_addition_mappings: Vec<BlockAdditionMapping>,
    /// `TrackTranslate` masters (RFC 9559 §5.1.4.1.27) captured during the
    /// `TrackEntry` walk, one entry per master in on-disk order. Empty when
    /// the `TrackEntry` carried no `TrackTranslate` child (the common case —
    /// the element only appears on files whose Chapter Codec addresses
    /// specific tracks, e.g. DVD-menu chapters).
    track_translates: Vec<TrackTranslate>,
    /// Reclaimed Appendix-A `TrackEntry`-level legacy elements (RFC 9559
    /// Appendix A.19..A.23 + A.28..A.32) captured during the `TrackEntry`
    /// walk. The accumulator is surfaced through the typed [`TrackLegacy`]
    /// record (or `None` when [`TrackLegacy::is_empty`]). Each field is a
    /// pure on-disk projection — no spec default is materialised, since the
    /// appendix specifies none.
    legacy: TrackLegacy,
    /// `MaxBlockAdditionID` (RFC 9559 §5.1.4.1.16) — the maximum
    /// `BlockAddID` value any of the track's Blocks may carry. The spec
    /// default `0` ("there is no BlockAdditions for this track") is
    /// materialised here directly, since absence and an explicit `0`
    /// decode identically.
    max_block_addition_id: u64,
    /// Raw audience-flag uintegers captured from the `TrackEntry` walk
    /// (RFC 9559 §5.1.4.1.6..§5.1.4.1.11). Each is `None` when the on-disk
    /// element was absent. `FlagForced` (§5.1.4.1.6) is the only one with
    /// a spec default (0); the typed surface materialises that default
    /// uniformly when building [`TrackAudienceFlags`]. The other five
    /// (`minver: 4`) carry no spec default, so absence stays observable as
    /// `None` on the typed surface.
    audience_flags_raw: RawAudienceFlags,
    /// Raw `Audio` sub-master payload (RFC 9559 §5.1.4.1.29) captured during
    /// the `TrackEntry` walk. `None` when the `TrackEntry` had no `Audio`
    /// master at all (the normal case for video / subtitle / button tracks).
    /// When present, each child's on-disk presence is preserved as an
    /// `Option` so the typed surface can distinguish "writer was silent" —
    /// in which case the spec defaults (`SamplingFrequency` `0x1.f4p+12` =
    /// 8000.0, `Channels` 1, `OutputSamplingFrequency` derived from
    /// `SamplingFrequency`, no default for `BitDepth`) — from "writer
    /// emitted the element."
    audio_raw: Option<RawTrackAudio>,
    /// Raw `(DefaultDuration, DefaultDecodedFieldDuration, TrackTimestampScale)`
    /// staging captured during the `TrackEntry` walk (RFC 9559
    /// §5.1.4.1.13..§5.1.4.1.15). Each slot is `None` when the on-disk
    /// element was absent; spec defaults are *not* materialised here so the
    /// typed [`TrackTiming`] builder can distinguish "writer was silent" from
    /// an explicit value. The first two are nanosecond `uinteger`s with a
    /// "not 0" range and no default; the third is a `float` with default `1.0`.
    timing_raw: RawTrackTiming,
    /// Raw `(CodecDelay, SeekPreRoll)` staging captured during the
    /// `TrackEntry` walk (RFC 9559 §5.1.4.1.25 / §5.1.4.1.26). Each slot is
    /// `None` when the on-disk element was absent; the spec default `0` is
    /// *not* materialised here so the typed [`TrackCodecTiming`] builder can
    /// distinguish "writer was silent" from an explicit `0`. Both are
    /// nanosecond (Matroska Tick) `uinteger`s.
    codec_timing_raw: (Option<u64>, Option<u64>),
}

/// Parser-private staging form for the three `TrackEntry` timing elements
/// (RFC 9559 §5.1.4.1.13..§5.1.4.1.15). Each `Option` preserves the on-disk
/// presence; the spec default for `TrackTimestampScale` (`1.0`) is folded in
/// on the typed [`TrackTiming`] builder rather than here, so the staging
/// record stays a pure on-disk projection.
#[derive(Clone, Copy, Debug, Default)]
struct RawTrackTiming {
    default_duration: Option<u64>,
    default_decoded_field_duration: Option<u64>,
    track_timestamp_scale: Option<f64>,
}

/// Parser-private staging form for the six per-track audience flags
/// (RFC 9559 §5.1.4.1.6..§5.1.4.1.11). `None` means "no on-disk element";
/// `Some(v)` carries the raw uinteger payload the writer emitted.
/// Spec defaults are *not* materialised here — they're folded in on the
/// typed [`TrackAudienceFlags`] builder so the staging record stays a
/// pure on-disk projection.
#[derive(Clone, Copy, Debug, Default)]
struct RawAudienceFlags {
    forced: Option<u64>,
    hearing_impaired: Option<u64>,
    visual_impaired: Option<u64>,
    text_descriptions: Option<u64>,
    original: Option<u64>,
    commentary: Option<u64>,
}

/// Parser-private staging form for the `Audio` sub-master (RFC 9559
/// §5.1.4.1.29.1..§5.1.4.1.29.4). Each `Option` preserves the on-disk
/// presence so the typed [`TrackAudio`] builder can fold the spec defaults
/// asymmetrically — `SamplingFrequency` and `Channels` materialise their
/// defaults uniformly (mandatory `minOccurs: 1` children), while
/// `OutputSamplingFrequency` reports its derived default (= `SamplingFrequency`)
/// when absent without losing the "writer was silent" distinction.
#[derive(Clone, Copy, Debug, Default)]
struct RawTrackAudio {
    sampling_frequency: Option<f64>,
    output_sampling_frequency: Option<f64>,
    channels: Option<u64>,
    bit_depth: Option<u64>,
    /// Matroska v5 `Emphasis` (staged post-rfc9559-elements.md), kept as
    /// the raw on-disk integer so the typed surface can distinguish an
    /// explicit `0` from the materialised default.
    emphasis: Option<u64>,
}

/// The [`ColorSignal`](oxideav_core::ColorSignal) a `Colour` master
/// states. Code points outside `u8` and the reserved / unspecified
/// `Range` values leave that part unspecified.
fn colour_signal(c: &RawColour) -> oxideav_core::ColorSignal {
    use oxideav_core::{ColorPrimaries, ColorRange, MatrixCoefficients, TransferCharacteristics};
    let code = |v: u64| u8::try_from(v).unwrap_or(2);
    oxideav_core::ColorSignal::new(
        match c.range {
            ids::COLOUR_RANGE_BROADCAST => ColorRange::Limited,
            ids::COLOUR_RANGE_FULL => ColorRange::Full,
            _ => ColorRange::Unspecified,
        },
        ColorPrimaries(code(c.primaries)),
        TransferCharacteristics(code(c.transfer_characteristics)),
        MatrixCoefficients(code(c.matrix_coefficients)),
    )
}

/// Parser-private staging form of `Colour` — only the bits that have a
/// non-`Option` typed surface (each gets its spec default materialised here)
/// are stored as bare integers; everything that surfaces as `Option<…>` keeps
/// its `Option` so the typed builder can tell "absent" from "explicit
/// default".
#[derive(Default)]
struct RawColour {
    matrix_coefficients: u64,
    bits_per_channel: u64,
    chroma_subsampling_horz: Option<u64>,
    chroma_subsampling_vert: Option<u64>,
    cb_subsampling_horz: Option<u64>,
    cb_subsampling_vert: Option<u64>,
    chroma_siting_horz: u64,
    chroma_siting_vert: u64,
    range: u64,
    transfer_characteristics: u64,
    primaries: u64,
    max_cll: Option<u64>,
    max_fall: Option<u64>,
    mastering_metadata: Option<MasteringMetadata>,
}

/// Parser-private staging form of `Projection` (RFC 9559 §5.1.4.1.28.41).
/// Sub-element defaults are materialised here so the typed surface only has
/// to map the raw `ProjectionType` integer onto its enum. `private` stays
/// `Option` so the typed surface can distinguish "absent" (the only legal
/// state when `projection_type_raw == 0` per §5.1.4.1.28.43) from "explicit
/// empty payload".
#[derive(Default)]
struct RawProjection {
    projection_type_raw: u64,
    private: Option<Vec<u8>>,
    pose_yaw: f64,
    pose_pitch: f64,
    pose_roll: f64,
}

/// Parser-private staging form of `TrackOperation` — the plane / join
/// references are still raw `TrackUID`s here. Resolved into the public
/// [`TrackOperation`] (with `TrackUID` -> stream-index mapping) once the
/// whole Tracks list has been parsed.
#[derive(Default)]
struct RawTrackOperation {
    /// `(TrackPlaneUID, TrackPlaneType)` pairs from `TrackCombinePlanes`
    /// (RFC 9559 §5.1.4.1.30.1). A `TrackPlane` with no `TrackPlaneUID`
    /// is illegal (minOccurs=1) and dropped.
    planes: Vec<(u64, u64)>,
    /// `TrackJoinUID`s from `TrackJoinBlocks` (RFC 9559 §5.1.4.1.30.5).
    join_uids: Vec<u64>,
}

fn parse_info(
    r: &mut dyn ReadSeek,
    end: u64,
    out: &mut SegmentInfo,
    metadata: &mut Vec<(String, String)>,
) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TIMECODE_SCALE => out.timecode_scale = read_uint(r, e.size as usize)?,
            ids::DURATION => out.duration = read_float(r, e.size as usize)?,
            ids::TITLE => {
                let s = read_string(r, e.size as usize)?;
                if !s.is_empty() {
                    metadata.push(("title".into(), s));
                }
            }
            ids::MUXING_APP => {
                let s = read_string(r, e.size as usize)?;
                if !s.is_empty() {
                    metadata.push(("muxer".into(), s));
                }
            }
            ids::WRITING_APP => {
                let s = read_string(r, e.size as usize)?;
                if !s.is_empty() {
                    metadata.push(("encoder".into(), s));
                }
            }
            ids::DATE_UTC => {
                // 8-byte signed integer: nanoseconds since 2001-01-01 00:00:00 UTC.
                if e.size == 8 {
                    let ns = read_uint(r, 8)? as i64;
                    let secs_since_2001 = ns / 1_000_000_000;
                    let unix_2001: i64 = 978_307_200;
                    let unix = unix_2001 + secs_since_2001;
                    metadata.push(("date".into(), format_iso8601(unix)));
                } else {
                    skip(r, e.size)?;
                }
            }
            // Linked-Segment Info (RFC 9559 §5.1.2.1..§5.1.2.8). The three
            // UID-bearing elements (SegmentUUID / PrevUUID / NextUUID /
            // SegmentFamily) are 16-byte binaries; we keep them verbatim
            // rather than forcing them through a fixed-size array so a
            // malformed off-length value round-trips for inspection instead
            // of being silently truncated.
            ids::SEGMENT_UID => {
                out.linking.segment_uuid = Some(read_bytes(r, e.size as usize)?);
            }
            ids::PREV_UID => {
                out.linking.prev_uuid = Some(read_bytes(r, e.size as usize)?);
            }
            ids::NEXT_UID => {
                out.linking.next_uuid = Some(read_bytes(r, e.size as usize)?);
            }
            ids::SEGMENT_FAMILY => {
                // Unbounded (no maxOccurs): a Segment can belong to several
                // families. Each is a separate 16-byte UID.
                out.linking.families.push(read_bytes(r, e.size as usize)?);
            }
            ids::SEGMENT_FILENAME => {
                out.linking.segment_filename = Some(read_string(r, e.size as usize)?);
            }
            ids::PREV_FILENAME => {
                out.linking.prev_filename = Some(read_string(r, e.size as usize)?);
            }
            ids::NEXT_FILENAME => {
                out.linking.next_filename = Some(read_string(r, e.size as usize)?);
            }
            ids::CHAPTER_TRANSLATE => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                let translate = parse_chapter_translate(r, body_end)?;
                out.linking.chapter_translates.push(translate);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse one `Segment\Info\ChapterTranslate` master (RFC 9559 §5.1.2.8).
/// `ChapterTranslateID` (binary, `minOccurs: 1`) and `ChapterTranslateCodec`
/// (uinteger, `minOccurs: 1`) are mandatory; `ChapterTranslateEditionUID`
/// (uinteger, unbounded) is optional and lists the chapter editions the
/// mapping applies to — an empty list means "all editions using the given
/// codec" per §5.1.2.8.3.
fn parse_chapter_translate(r: &mut dyn ReadSeek, end: u64) -> Result<ChapterTranslate> {
    let mut out = ChapterTranslate::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CHAPTER_TRANSLATE_ID => out.id = read_bytes(r, e.size as usize)?,
            ids::CHAPTER_TRANSLATE_CODEC => out.codec = read_uint(r, e.size as usize)?,
            ids::CHAPTER_TRANSLATE_EDITION_UID => {
                out.edition_uids.push(read_uint(r, e.size as usize)?);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(out)
}

/// Parse one `Segment\Tracks\TrackEntry\TrackTranslate` master (RFC 9559
/// §5.1.4.1.27). `TrackTranslateTrackID` (binary, `minOccurs: 1`) and
/// `TrackTranslateCodec` (uinteger, `minOccurs: 1`) are mandatory;
/// `TrackTranslateEditionUID` (uinteger, unbounded) is optional and lists the
/// chapter editions the mapping applies to — an empty list means "all editions
/// using the given codec" per §5.1.4.1.27.3. The `TrackTranslateTrackID` bytes
/// are surfaced verbatim; their meaning is defined by the chapter codec, not
/// the container.
fn parse_track_translate(r: &mut dyn ReadSeek, end: u64) -> Result<TrackTranslate> {
    let mut out = TrackTranslate::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TRACK_TRANSLATE_TRACK_ID => out.track_id = read_bytes(r, e.size as usize)?,
            ids::TRACK_TRANSLATE_CODEC => out.codec = read_uint(r, e.size as usize)?,
            ids::TRACK_TRANSLATE_EDITION_UID => {
                out.edition_uids.push(read_uint(r, e.size as usize)?);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(out)
}

/// Parse a `SeekHead` master (RFC 9559 §5.1.1), appending each `Seek`
/// child's [`SeekEntry`] to `out`. `maxOccurs: 2` SeekHeads are legal
/// (the first references the second, §6.3), so entries from a second
/// SeekHead simply accumulate onto the same list in document order.
/// Tolerant of unknown children (forward-compat) and of a malformed
/// `Seek` missing one of its mandatory children — such an entry is
/// surfaced (with empty `SeekID` bytes and/or `seek_position == 0`)
/// rather than dropped, so a caller inspecting a damaged file still sees
/// what the writer emitted.
fn parse_seek_head(r: &mut dyn ReadSeek, end: u64, out: &mut Vec<SeekEntry>) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::SEEK if out.len() < MAX_SEEK_ENTRIES => {
                let seek_end = r.stream_position()?.saturating_add(e.size);
                out.push(parse_seek(r, seek_end)?);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse a single `SeekHead > Seek` master (RFC 9559 §5.1.1.1) into a
/// [`SeekEntry`].
fn parse_seek(r: &mut dyn ReadSeek, end: u64) -> Result<SeekEntry> {
    let mut out = SeekEntry::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::SEEK_ID => out.seek_id_bytes = read_bytes(r, e.size as usize)?,
            ids::SEEK_POSITION => {
                out.seek_position = read_uint(r, e.size as usize)?;
                out.has_position = true;
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(out)
}

/// A `Tags.Tag` element captured during the segment walk, before its
/// `Targets.Tag*UID` references have been resolved against the corresponding
/// tracks / chapters / attachments. Each tag emits one or more `SimpleTag`
/// entries, all of which share the same `Targets` scope.
///
/// We keep this as a parser-private staging type and translate it into the
/// public [`Tag`] / [`Targets`] / [`SimpleTag`] family during `resolve_tags`
/// — that pass also drops tags whose UID is non-zero but doesn't point at
/// any element in this Segment, per RFC 9559 §5.1.8.1.1.3..§5.1.8.1.1.6.
struct RawTag {
    /// Zero, one, or many TrackUID references. RFC 9559 §5.1.8.1.1.3 marks
    /// `TagTrackUID` with no maxOccurs cap, so multiple per-Targets is
    /// legal — typically used to scope a tag like ARTIST to a chosen set
    /// of audio tracks within a multi-track Segment.
    track_uids: Vec<u64>,
    edition_uids: Vec<u64>,
    chapter_uids: Vec<u64>,
    attachment_uids: Vec<u64>,
    /// `TagBlockAddIDValue` values (Matroska v5, staged
    /// `post-rfc9559-elements.md`), verbatim in on-disk order. Unlike the
    /// four UID lists these are *not* resolved / filtered here — the
    /// referential rule only bites in the both-non-zero cell of the joint
    /// matrix and is a writer obligation; the typed surface keeps the
    /// on-disk values.
    block_add_id_values: Vec<u64>,
    /// Optional `TargetTypeValue` (RFC 9559 §5.1.8.1.1.1, default 50) and
    /// `TargetType` informational string (§5.1.8.1.1.2). Both are kept as
    /// captured — the typed [`Targets`] surface lets consumers decide
    /// whether to filter on them.
    target_type_value: Option<u64>,
    target_type: Option<String>,
    /// Parsed `SimpleTag` children, including language / default / binary
    /// fields that the legacy `(name, value)` summary throws away.
    simple_tags: Vec<RawSimpleTag>,
}

/// Mirror of a `SimpleTag` element (RFC 9559 §5.1.8.1.2) as parsed from
/// the file. Translates 1:1 to the public [`SimpleTag`] via `From`.
#[derive(Default)]
struct RawSimpleTag {
    name: String,
    value: SimpleTagValue,
    /// `TagLanguage` (RFC 9559 §5.1.8.1.2.2) — three-letter Matroska code,
    /// default `"und"`.
    language: String,
    /// `TagLanguageBCP47` (RFC 9559 §5.1.8.1.2.3) — RFC 5646 tag. When
    /// present, `language` MUST be ignored per the spec; we keep both and
    /// let consumers pick.
    language_bcp47: Option<String>,
    /// `TagDefault` (RFC 9559 §5.1.8.1.2.4) — default 1.
    default: bool,
    /// Nested `SimpleTag` children (RFC 9559 §5.1.8.1.2 is `recursive:
    /// True`). Empty for the common flat case. Parsed up to
    /// [`MAX_SIMPLE_TAG_DEPTH`] levels deep — deeper nesting is dropped
    /// rather than risk stack exhaustion on a hostile file.
    children: Vec<RawSimpleTag>,
}

/// Maximum recursion depth for nested `SimpleTag` elements. RFC 9559
/// §5.1.8.1.2 permits arbitrary nesting via the `recursive: True` marker,
/// but a hostile file could pile thousands of nested headers in a few KB
/// and blow the parser's stack. We cap at the same depth as the
/// `ChapterAtom` walker — real files nest one or two levels at most.
const MAX_SIMPLE_TAG_DEPTH: u32 = 16;

fn parse_tags(r: &mut dyn ReadSeek, end: u64, out: &mut Vec<RawTag>) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TAG => {
                let tag_end = r.stream_position()?.saturating_add(e.size);
                let mut t = RawTag {
                    track_uids: Vec::new(),
                    edition_uids: Vec::new(),
                    chapter_uids: Vec::new(),
                    attachment_uids: Vec::new(),
                    block_add_id_values: Vec::new(),
                    target_type_value: None,
                    target_type: None,
                    simple_tags: Vec::new(),
                };
                parse_tag(r, tag_end, &mut t)?;
                if !t.simple_tags.is_empty() {
                    out.push(t);
                }
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

fn parse_tag(r: &mut dyn ReadSeek, end: u64, t: &mut RawTag) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TARGETS => {
                let tg_end = r.stream_position()?.saturating_add(e.size);
                parse_targets(r, tg_end, t)?;
            }
            ids::SIMPLE_TAG => {
                let st_end = r.stream_position()?.saturating_add(e.size);
                let mut s = RawSimpleTag {
                    name: String::new(),
                    value: SimpleTagValue::None,
                    language: String::from("und"),
                    language_bcp47: None,
                    default: true,
                    children: Vec::new(),
                };
                parse_simple_tag(r, st_end, &mut s, MAX_SIMPLE_TAG_DEPTH)?;
                // Drop SimpleTags with no name — they're malformed per
                // RFC 9559 §5.1.8.1.2.1 (TagName has minOccurs 1).
                if !s.name.is_empty() {
                    t.simple_tags.push(s);
                }
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

fn parse_targets(r: &mut dyn ReadSeek, end: u64, t: &mut RawTag) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TAG_TRACK_UID => {
                let v = read_uint(r, e.size as usize)?;
                t.track_uids.push(v);
            }
            ids::TAG_EDITION_UID => {
                let v = read_uint(r, e.size as usize)?;
                t.edition_uids.push(v);
            }
            ids::TAG_CHAPTER_UID => {
                let v = read_uint(r, e.size as usize)?;
                t.chapter_uids.push(v);
            }
            ids::TAG_ATTACHMENT_UID => {
                let v = read_uint(r, e.size as usize)?;
                t.attachment_uids.push(v);
            }
            // TagBlockAddIDValue (Matroska v5, staged
            // post-rfc9559-elements.md): repeatable uinteger, default 0
            // (the wildcard). Kept verbatim — the joint TagTrackUID
            // matrix is resolved on the typed surface
            // (`Targets::applies_to_block_addition`), not at parse time.
            ids::TAG_BLOCK_ADD_ID_VALUE => {
                let v = read_uint(r, e.size as usize)?;
                t.block_add_id_values.push(v);
            }
            ids::TARGET_TYPE_VALUE => {
                t.target_type_value = Some(read_uint(r, e.size as usize)?);
            }
            ids::TARGET_TYPE => {
                let s = read_string(r, e.size as usize)?;
                if !s.is_empty() {
                    t.target_type = Some(s);
                }
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

fn parse_simple_tag(
    r: &mut dyn ReadSeek,
    end: u64,
    s: &mut RawSimpleTag,
    depth: u32,
) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TAG_NAME => s.name = read_string(r, e.size as usize)?,
            ids::SIMPLE_TAG => {
                // RFC 9559 §5.1.8.1.2 is `recursive: True` — a SimpleTag
                // MAY carry child SimpleTags. Parse them up to the depth
                // cap; deeper nesting (or a name-less child, per the
                // §5.1.8.1.2.1 minOccurs rule) is dropped so a hostile
                // file can't exhaust the stack or surface a malformed
                // descriptor.
                let child_end = r.stream_position()?.saturating_add(e.size);
                if depth == 0 {
                    skip(r, e.size)?;
                    continue;
                }
                let mut child = RawSimpleTag {
                    name: String::new(),
                    value: SimpleTagValue::None,
                    language: String::from("und"),
                    language_bcp47: None,
                    default: true,
                    children: Vec::new(),
                };
                parse_simple_tag(r, child_end, &mut child, depth - 1)?;
                if !child.name.is_empty() {
                    s.children.push(child);
                }
            }
            ids::TAG_STRING => {
                let v = read_string(r, e.size as usize)?;
                // RFC 9559 §5.1.8.1.2.5/§5.1.8.1.2.6 say TagString and
                // TagBinary are mutually exclusive within one SimpleTag;
                // if a producer violates this, the last one wins.
                s.value = SimpleTagValue::String(v);
            }
            ids::TAG_BINARY => {
                let v = read_bytes(r, e.size as usize)?;
                s.value = SimpleTagValue::Binary(v);
            }
            ids::TAG_LANGUAGE => {
                let v = read_string(r, e.size as usize)?;
                if !v.is_empty() {
                    s.language = v;
                }
            }
            ids::TAG_LANGUAGE_BCP47 => {
                let v = read_string(r, e.size as usize)?;
                if !v.is_empty() {
                    s.language_bcp47 = Some(v);
                }
            }
            // `TagDefault` (§5.1.8.1.2.4) and its reclaimed mis-encoded
            // variant `TagDefaultBogus` (Appendix A.43) both carry the same
            // boolean default flag; treat the bogus id as a synonym so a
            // SimpleTag written by a Writer that emitted the wrong id still
            // surfaces its default flag.
            ids::TAG_DEFAULT | ids::TAG_DEFAULT_BOGUS => {
                let v = read_uint(r, e.size as usize)?;
                s.default = v != 0;
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Resolve every captured tag's `Targets` UIDs against the per-segment
/// track / chapter / attachment / edition index tables, then emit two
/// parallel surfaces:
///
/// 1. The legacy flattened `metadata` view, where each `SimpleTag` becomes
///    one `(key, value)` entry with the scope encoded in the key:
///    * Global (all UIDs zero):                          `<name>`
///    * Track UID matched stream index N (zero-indexed): `tag:track:<N>:<name>`
///    * Chapter UID matched chapter index N (1-indexed): `tag:chapter:<N>:<name>`
///    * Attachment UID matched index N (1-indexed):     `tag:attachment:<N>:<name>`
///    * Edition UID matched edition index N (1-indexed): `tag:edition:<N>:<name>`
/// 2. The typed `tags_out` vector — one [`Tag`] per *Tag* element in the
///    file, retaining `TargetType` / `TargetTypeValue` / language / default
///    / multi-UID scoping that the flat view discards. Each UID inside a
///    `Tag` is resolved to a [`TargetUid`] pointing at its 0-indexed
///    stream or 1-indexed chapter/attachment/edition slot.
///
/// A `Tag` whose `Targets` master contains *only* unresolved non-zero UIDs
/// (i.e. every reference points outside the Segment) is dropped from
/// **both** surfaces — RFC 9559 §5.1.8.1.1.3 mandates "MUST match the
/// TrackUID value of a track found in this Segment", so unresolved
/// references are non-conformant and we don't try to salvage them. The
/// same logic applies to all four `Tag*UID` flavours. Within a `Targets`
/// master that has a *mix* of resolvable and dangling UIDs, only the
/// resolved ones surface in [`Targets::uids`].
///
/// Names are lower-cased in the flat view to match `parse_info`'s
/// convention but preserved verbatim in [`SimpleTag::name`] for round-trip
/// fidelity.
/// Recursively map a parsed [`RawSimpleTag`] (including its nested
/// `children`, RFC 9559 §5.1.8.1.2 `recursive: True`) onto the public
/// [`SimpleTag`] surface.
fn simple_tag_from_raw(raw: &RawSimpleTag) -> SimpleTag {
    SimpleTag {
        name: raw.name.clone(),
        value: raw.value.clone(),
        language: raw.language.clone(),
        language_bcp47: raw.language_bcp47.clone(),
        default: raw.default,
        children: raw.children.iter().map(simple_tag_from_raw).collect(),
    }
}

#[allow(clippy::too_many_arguments)]
fn resolve_tags(
    raw_tags: Vec<RawTag>,
    track_uid_to_index: &std::collections::HashMap<u64, u32>,
    chapter_uid_to_index: &std::collections::HashMap<u64, u32>,
    attachment_uid_to_index: &std::collections::HashMap<u64, u32>,
    edition_uid_to_index: &std::collections::HashMap<u64, u32>,
    metadata: &mut Vec<(String, String)>,
    tags_out: &mut Vec<Tag>,
) {
    for tag in raw_tags {
        // Translate every non-zero UID to a TargetUid, dropping the ones
        // that don't resolve. A Tag with no UIDs at all is a global tag
        // (RFC 9559 §5.1.8.1.1, "If empty or omitted, then the tag value
        // describes everything in the Segment").
        let mut resolved_uids: Vec<TargetUid> = Vec::new();
        let mut had_any_uid = false;
        for &uid in &tag.track_uids {
            had_any_uid = true;
            if uid == 0 {
                continue; // 0 = "all tracks", carried via the no-UID branch.
            }
            if let Some(&idx) = track_uid_to_index.get(&uid) {
                resolved_uids.push(TargetUid::Track {
                    stream_index: idx,
                    track_uid: uid,
                });
            }
        }
        for &uid in &tag.edition_uids {
            had_any_uid = true;
            if uid == 0 {
                continue;
            }
            if let Some(&idx) = edition_uid_to_index.get(&uid) {
                resolved_uids.push(TargetUid::Edition {
                    edition_index: idx,
                    edition_uid: uid,
                });
            }
        }
        for &uid in &tag.chapter_uids {
            had_any_uid = true;
            if uid == 0 {
                continue;
            }
            if let Some(&idx) = chapter_uid_to_index.get(&uid) {
                resolved_uids.push(TargetUid::Chapter {
                    chapter_index: idx,
                    chapter_uid: uid,
                });
            }
        }
        for &uid in &tag.attachment_uids {
            had_any_uid = true;
            if uid == 0 {
                continue;
            }
            if let Some(&idx) = attachment_uid_to_index.get(&uid) {
                resolved_uids.push(TargetUid::Attachment {
                    attachment_index: idx,
                    attachment_uid: uid,
                });
            }
        }
        // Drop the whole Tag if every UID it carried was non-zero but
        // failed to resolve. RFC 9559 §5.1.8.1.1.3..§5.1.8.1.1.6 use
        // "MUST match" phrasing so dangling references are not just
        // unfortunate — they make the Tag non-conformant.
        if had_any_uid && resolved_uids.is_empty() {
            continue;
        }

        // Build the legacy flat-view key prefix. Precedence is
        // track > edition > chapter > attachment, mirroring the order
        // RFC 9559 §5.1.8.1.1 lists the UID children. Real-world files
        // set at most one UID anyway.
        let prefix: String = if let Some(t) = resolved_uids.iter().find_map(|u| match u {
            TargetUid::Track { stream_index, .. } => Some(*stream_index),
            _ => None,
        }) {
            format!("tag:track:{t}:")
        } else if let Some(e) = resolved_uids.iter().find_map(|u| match u {
            TargetUid::Edition { edition_index, .. } => Some(*edition_index),
            _ => None,
        }) {
            format!("tag:edition:{e}:")
        } else if let Some(c) = resolved_uids.iter().find_map(|u| match u {
            TargetUid::Chapter { chapter_index, .. } => Some(*chapter_index),
            _ => None,
        }) {
            format!("tag:chapter:{c}:")
        } else if let Some(a) = resolved_uids.iter().find_map(|u| match u {
            TargetUid::Attachment {
                attachment_index, ..
            } => Some(*attachment_index),
            _ => None,
        }) {
            format!("tag:attachment:{a}:")
        } else {
            // No resolved UIDs → global scope (all UIDs zero, or no UID
            // children at all).
            String::new()
        };

        // Build the typed surface. Each `SimpleTag` keeps its original
        // case / language / default flag / binary payload — none of which
        // the flat view exposes.
        let mut typed_simple: Vec<SimpleTag> = Vec::with_capacity(tag.simple_tags.len());
        for raw in &tag.simple_tags {
            typed_simple.push(simple_tag_from_raw(raw));
            // Project into the legacy flat view only when the value is a
            // non-empty string. Binary tag values (cover art, etc.) and
            // empty placeholders are skipped to match the pre-typed
            // behaviour where only `(name, str)` pairs surfaced.
            if let SimpleTagValue::String(ref v) = raw.value
                && !raw.name.is_empty()
                && !v.is_empty()
            {
                let key = format!("{prefix}{}", raw.name.to_ascii_lowercase());
                metadata.push((key, v.clone()));
            }
        }

        tags_out.push(Tag {
            targets: Targets {
                target_type_value: tag.target_type_value,
                target_type: tag.target_type.clone(),
                uids: resolved_uids,
                block_add_id_values: tag.block_add_id_values.clone(),
            },
            simple_tags: typed_simple,
        });
    }
}

/// A typed `Tag` element (RFC 9559 §5.1.8.1) with its `Targets` UIDs
/// resolved against the per-Segment track / edition / chapter / attachment
/// tables. Exposed via [`MkvDemuxer::tags`] so consumers can walk per-track
/// and per-chapter metadata without re-parsing the file.
///
/// Companion to the flattened `metadata()` view: every `(key, value)` pair
/// surfaced in metadata corresponds to a [`SimpleTag`] inside one of these
/// `Tag`s, but [`SimpleTag`] additionally preserves language, default
/// flag, original case, and binary payloads that the flat view discards.
#[derive(Clone, Debug, PartialEq, Default)]
#[non_exhaustive]
pub struct Tag {
    /// Scope of this tag — see [`Targets`] for the per-field semantics.
    pub targets: Targets,
    /// One or more `(name, value)` descriptors that share this `Targets`
    /// scope (RFC 9559 §5.1.8.1.2). Order matches the on-disk order.
    pub simple_tags: Vec<SimpleTag>,
}

/// `Targets` master (RFC 9559 §5.1.8.1.1) — the scope of a [`Tag`].
///
/// An empty / omitted `Targets` master is a global scope (`uids` empty,
/// `target_type` / `target_type_value` both `None`). When `uids` is empty
/// but a `target_type` / `target_type_value` is set, the tag is still
/// global as far as scoping is concerned — those fields are purely
/// informational display hints per RFC 9559 §5.1.8.1.1.1 / §5.1.8.1.1.2.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Targets {
    /// `TargetTypeValue` (RFC 9559 §5.1.8.1.1.1). Default per spec is 50
    /// ("ALBUM / OPERA / CONCERT / MOVIE / EPISODE") but we surface
    /// `None` when the element was absent so consumers can distinguish.
    pub target_type_value: Option<u64>,
    /// `TargetType` informational string (RFC 9559 §5.1.8.1.1.2) — e.g.
    /// `"ALBUM"`, `"MOVIE"`, `"TRACK"`. The spec says this MUST match
    /// `target_type_value`'s row in Table 34 if both are present; we
    /// don't enforce — we just surface what the file says.
    pub target_type: Option<String>,
    /// Resolved scope references. Empty means global scope.
    ///
    /// All UIDs are resolved against the Segment's tables: a
    /// [`TargetUid::Track`] only appears here when the file actually
    /// contains a matching `TrackUID`. Dangling references are dropped
    /// per RFC 9559 §5.1.8.1.1.3..§5.1.8.1.1.6.
    pub uids: Vec<TargetUid>,
    /// `TagBlockAddIDValue` values (Matroska v5 element `0x63C7` — staged
    /// `post-rfc9559-elements.md`; no RFC and no IANA registry row define
    /// it, its normative text lives only in the CELLAR schema), verbatim
    /// in on-disk order. Each value is a copy of a `BlockAddIDValue`
    /// (RFC 9559 §5.1.4.1.17.1) used as a *target selector*: it scopes the
    /// Tag to one `BlockAdditionMapping`, exactly the way `TagTrackUID`
    /// holds a copy of a `TrackUID`. It selects the *mapping*, not the
    /// per-frame `BlockAddID` inside a `BlockMore`.
    ///
    /// The element is repeatable with default `0`, and an empty list is
    /// semantically identical to a single `0` (the wildcard). Its scope is
    /// qualified by the sibling `TagTrackUID` — a 2×2 matrix resolved by
    /// [`Targets::applies_to_block_addition`]; resolving the two axes
    /// independently gives wrong answers in two of the four cells.
    /// Since the referent `BlockAddIDValue` is ranged `>= 2`, a value of
    /// `1` can never match a real mapping (it selects nothing — not a
    /// parse error); values are surfaced verbatim either way.
    pub block_add_id_values: Vec<u64>,
}

impl Targets {
    /// Resolve [`Targets::target_type_value`] (RFC 9559 §5.1.8.1.1.1) into
    /// the typed [`TargetLevel`] hierarchy (Table 33 — `COLLECTION` ⊇
    /// `EDITION` ⊇ `ALBUM` ⊇ `PART` ⊇ `TRACK` ⊇ `SUBTRACK` ⊇ `SHOT`).
    ///
    /// Returns `None` when the `TargetTypeValue` element was absent from
    /// the file — distinguishable from `Some(TargetLevel::Album)` (which
    /// would be the spec default `50` materialised by the writer). The
    /// `TargetType` informational string (§5.1.8.1.1.2) is *not* consulted
    /// here: the spec lets a single `TargetTypeValue` row carry several
    /// equivalent `TargetType` labels (e.g. `ALBUM` / `OPERA` / `CONCERT`
    /// / `MOVIE` / `EPISODE` all map to value `50`), so the integer is the
    /// canonical hierarchy key and the string is purely a display hint.
    /// Forward-compat values registered after RFC 9559 (§27.13 leaves the
    /// "Matroska Tags Target Types" registry open) surface as
    /// [`TargetLevel::Other`] rather than being clamped or dropped.
    pub fn target_level(&self) -> Option<TargetLevel> {
        self.target_type_value.map(TargetLevel::from_raw)
    }

    /// `true` when this `Targets` carries at least one non-zero
    /// `TagBlockAddIDValue` — i.e. the Tag is scoped to specific
    /// `BlockAdditionMapping`s rather than applying to all of them. A
    /// zero value (and an absent element) is the wildcard per the staged
    /// v5 usage notes, so it does not count as scoping.
    pub fn block_addition_scoped(&self) -> bool {
        self.block_add_id_values.iter().any(|&v| v != 0)
    }

    /// Joint `TagBlockAddIDValue` × `TagTrackUID` resolution (staged
    /// `post-rfc9559-elements.md` usage notes — the only `Targets` child
    /// whose scope is qualified by a sibling `Targets` child): does this
    /// Tag apply to the `BlockAdditionMapping` with `BlockAddIDValue ==
    /// mapping_value` on the track at `stream_index`?
    ///
    /// The four usage-note cells, using the resolved [`TargetUid::Track`]
    /// entries for the `TagTrackUID` axis (a `0` TagTrackUID and an
    /// absent one are both "all tracks", which the resolver expresses as
    /// *no* Track entry):
    ///
    /// 1. no selector + no track scope → all mappings in the Segment;
    /// 2. no selector + track scope → all mappings in the referenced
    ///    track(s);
    /// 3. selector + no track scope → all mappings with this value
    ///    anywhere in the Segment (an unmatched value selects nothing —
    ///    not an error);
    /// 4. selector + track scope → the mapping in the referenced track
    ///    whose `BlockAddIDValue` matches (the usage notes add a MUST:
    ///    the value has to match a mapping that exists there — a
    ///    validation concern for the writer, not this predicate).
    ///
    /// "No selector" means no non-zero `TagBlockAddIDValue` (the element
    /// defaults to `0`, and an empty list ≡ a single `0`). Pass the
    /// mapping's `BlockAdditionMapping::value` (RFC 9559 §5.1.4.1.17.1)
    /// as `mapping_value`.
    pub fn applies_to_block_addition(&self, stream_index: u32, mapping_value: u64) -> bool {
        let track_scoped: bool = self
            .uids
            .iter()
            .any(|u| matches!(u, TargetUid::Track { .. }));
        let track_matches = !track_scoped
            || self.uids.iter().any(
                |u| matches!(u, TargetUid::Track { stream_index: s, .. } if *s == stream_index),
            );
        let value_matches = !self.block_addition_scoped()
            || self
                .block_add_id_values
                .iter()
                .any(|&v| v != 0 && v == mapping_value);
        track_matches && value_matches
    }
}

/// Hierarchical level a [`Tag`] applies to (RFC 9559 §5.1.8.1.1.1,
/// Table 33). Variants correspond to the `TargetTypeValue` rows whose
/// "lower hierarchical level" comparison rule (§5.1.8.1.1.1 usage notes:
/// "The TargetTypeValue values are meant to be compared. Higher values
/// MUST correspond to a logical level that contains the lower logical
/// level TargetTypeValue values.") underpins how a player walks an
/// album → track → subtrack hierarchy.
///
/// The variant ordering matches the spec ordering (`Shot` < `Subtrack` <
/// `Track` < `Part` < `Album` < `Edition` < `Collection`), so deriving
/// `Ord` mirrors the §5.1.8.1.1.1 containment semantics. Forward-compat
/// values registered after RFC 9559 (§27.13 leaves the registry open)
/// surface as [`TargetLevel::Other`], which sorts after every named
/// level so an unrecognised value doesn't break the comparison rule for
/// the named ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum TargetLevel {
    /// `10` — `SHOT`. The lowest hierarchy found in music or movies.
    Shot,
    /// `20` — `SUBTRACK` / `MOVEMENT` / `SCENE`. Parts of a track for
    /// audio, such as a movement or scene in a movie.
    Subtrack,
    /// `30` — `TRACK` / `SONG` / `CHAPTER`. The common parts of an album
    /// or movie.
    Track,
    /// `40` — `PART` / `SESSION`. When an album or episode has different
    /// logical parts.
    Part,
    /// `50` — `ALBUM` / `OPERA` / `CONCERT` / `MOVIE` / `EPISODE`. The
    /// spec default for `TargetTypeValue`; the most common grouping
    /// level of music and video (e.g. an episode for TV series).
    Album,
    /// `60` — `EDITION` / `ISSUE` / `VOLUME` / `OPUS` / `SEASON` /
    /// `SEQUEL`. A list of lower levels grouped together.
    Edition,
    /// `70` — `COLLECTION`. The highest hierarchical level that tags
    /// can describe.
    Collection,
    /// A value registered after RFC 9559 under the "Matroska Tags
    /// Target Types" registry (§27.13). Carries the raw integer so the
    /// caller can compare across rounds without losing data.
    Other(u64),
}

impl TargetLevel {
    /// Map a raw `TargetTypeValue` (RFC 9559 §5.1.8.1.1.1) onto the
    /// hierarchy enum, preserving unrecognised values via
    /// [`TargetLevel::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            10 => TargetLevel::Shot,
            20 => TargetLevel::Subtrack,
            30 => TargetLevel::Track,
            40 => TargetLevel::Part,
            50 => TargetLevel::Album,
            60 => TargetLevel::Edition,
            70 => TargetLevel::Collection,
            other => TargetLevel::Other(other),
        }
    }

    /// Inverse of [`TargetLevel::from_raw`] — round-trip an enum value
    /// back to its `TargetTypeValue` integer. Useful for re-mux paths
    /// that want to write the level back out.
    pub fn to_raw(self) -> u64 {
        match self {
            TargetLevel::Shot => 10,
            TargetLevel::Subtrack => 20,
            TargetLevel::Track => 30,
            TargetLevel::Part => 40,
            TargetLevel::Album => 50,
            TargetLevel::Edition => 60,
            TargetLevel::Collection => 70,
            TargetLevel::Other(v) => v,
        }
    }

    /// Canonical (first) `TargetType` informational label for the level
    /// (RFC 9559 §5.1.8.1.1.1, Table 33). When several labels share a
    /// `TargetTypeValue` row (e.g. value `50` covers `ALBUM` / `OPERA`
    /// / `CONCERT` / `MOVIE` / `EPISODE`) the leftmost / most common
    /// label is returned. `None` for [`TargetLevel::Other`] — the spec
    /// gives no canonical label for a forward-compat registry entry.
    pub fn canonical_label(self) -> Option<&'static str> {
        match self {
            TargetLevel::Shot => Some("SHOT"),
            TargetLevel::Subtrack => Some("SUBTRACK"),
            TargetLevel::Track => Some("TRACK"),
            TargetLevel::Part => Some("PART"),
            TargetLevel::Album => Some("ALBUM"),
            TargetLevel::Edition => Some("EDITION"),
            TargetLevel::Collection => Some("COLLECTION"),
            TargetLevel::Other(_) => None,
        }
    }
}

/// One resolved entry in [`Targets::uids`]. The `_uid` field preserves
/// the on-disk UID so consumers that want to cross-reference (e.g. emit
/// the same tag back into a re-mux) can do so without re-reading the
/// file; the `_index` field is the 0- or 1-indexed slot the demuxer
/// assigned, matching the indices used in the flat `metadata()` keys.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TargetUid {
    /// Resolved `TagTrackUID` (RFC 9559 §5.1.8.1.1.3). `stream_index` is
    /// 0-indexed, matching [`oxideav_core::StreamInfo::index`].
    Track { stream_index: u32, track_uid: u64 },
    /// Resolved `TagEditionUID` (RFC 9559 §5.1.8.1.1.4). 1-indexed to
    /// match the flat `tag:edition:N:*` key convention.
    Edition {
        edition_index: u32,
        edition_uid: u64,
    },
    /// Resolved `TagChapterUID` (RFC 9559 §5.1.8.1.1.5). 1-indexed.
    Chapter {
        chapter_index: u32,
        chapter_uid: u64,
    },
    /// Resolved `TagAttachmentUID` (RFC 9559 §5.1.8.1.1.6). 1-indexed.
    Attachment {
        attachment_index: u32,
        attachment_uid: u64,
    },
}

/// One `SimpleTag` element (RFC 9559 §5.1.8.1.2). Preserves the on-disk
/// `TagName` case (the flat view lower-cases) plus language metadata and
/// binary-payload tags (e.g. cover-art bytes) that the legacy
/// `(key, value)` view can't represent.
#[derive(Clone, Debug, PartialEq, Default)]
#[non_exhaustive]
pub struct SimpleTag {
    /// `TagName` (RFC 9559 §5.1.8.1.2.1).
    pub name: String,
    /// `TagString` / `TagBinary` payload. Mutually exclusive per the
    /// spec, so we model them as one enum.
    pub value: SimpleTagValue,
    /// `TagLanguage` (RFC 9559 §5.1.8.1.2.2). Defaults to `"und"` per
    /// the spec; we materialise the default rather than leaving it empty
    /// so consumers don't have to special-case the absent element.
    pub language: String,
    /// `TagLanguageBCP47` (RFC 9559 §5.1.8.1.2.3). When present, `language`
    /// MUST be ignored per spec.
    pub language_bcp47: Option<String>,
    /// `TagDefault` (RFC 9559 §5.1.8.1.2.4). Default per spec is true.
    pub default: bool,
    /// Nested `SimpleTag` children (RFC 9559 §5.1.8.1.2 `recursive:
    /// True`). A `SimpleTag` MAY contain child `SimpleTag`s to model
    /// hierarchical metadata (e.g. a `TITLE` carrying a `SORT_WITH`
    /// sub-tag). Empty for the common flat case. Parsed up to a fixed
    /// depth cap; name-less children are dropped per the §5.1.8.1.2.1
    /// `minOccurs: 1` rule. These do not appear in the flat `metadata()`
    /// view (which only ever surfaced top-level descriptors).
    pub children: Vec<SimpleTag>,
}

/// `TagString` vs `TagBinary` payload — mutually exclusive within one
/// `SimpleTag` per RFC 9559 §5.1.8.1.2.5 / §5.1.8.1.2.6.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SimpleTagValue {
    /// `TagString` (RFC 9559 §5.1.8.1.2.5) — UTF-8 text payload.
    String(String),
    /// `TagBinary` (RFC 9559 §5.1.8.1.2.6) — opaque bytes, used for e.g.
    /// embedded cover art that's referenced from a SimpleTag.
    Binary(Vec<u8>),
    /// Neither `TagString` nor `TagBinary` was present. RFC 9559 doesn't
    /// give either of them a mandatory minOccurs, so this case is
    /// reachable for well-formed files.
    #[default]
    None,
}

/// A resolved `TrackOperation` (RFC 9559 §5.1.4.1.30) describing a virtual
/// track that is built by combining other tracks. Surfaced per stream via
/// [`MkvDemuxer::track_operations`].
///
/// Two independent mechanisms can appear (a single virtual track MAY use
/// both):
///
/// * `TrackCombinePlanes` (§5.1.4.1.30.1) — the [`planes`](Self::planes)
///   list names video tracks combined into one stereoscopic 3D track,
///   each tagged with its [`TrackPlaneType`] (left / right eye, background).
/// * `TrackJoinBlocks` (§5.1.4.1.30.5) — the
///   [`join_tracks`](Self::join_tracks) list names tracks whose Blocks are
///   joined into a single timeline.
///
/// Each referenced track is reported as a [`TrackRef`] carrying both the
/// on-disk `TrackUID` and, when that UID matches a track in the same
/// Segment, the resolved 0-indexed stream index. References that don't
/// resolve to a present track keep their `stream_index == None` rather than
/// being dropped — the spec lets a virtual track reference a track that a
/// reader chose not to surface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackOperation {
    /// Resolved `TrackCombinePlanes` planes, in on-disk order. Empty when
    /// the operation has no `TrackCombinePlanes` child.
    pub planes: Vec<TrackPlane>,
    /// Resolved `TrackJoinBlocks` track references, in on-disk order. Empty
    /// when the operation has no `TrackJoinBlocks` child.
    pub join_tracks: Vec<TrackRef>,
}

impl TrackOperation {
    /// True when this operation carries neither planes nor join references —
    /// i.e. an empty `TrackOperation` master. Such a track is not really a
    /// virtual track, but the element is legal so we still surface it.
    pub fn is_empty(&self) -> bool {
        self.planes.is_empty() && self.join_tracks.is_empty()
    }
}

/// One `TrackPlane` (RFC 9559 §5.1.4.1.30.2) inside a
/// [`TrackOperation::planes`] list: a referenced video track plus the role
/// it plays in the combined 3D track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TrackPlane {
    /// The plane's source track, resolved from its `TrackPlaneUID`.
    pub track: TrackRef,
    /// `TrackPlaneType` (RFC 9559 §5.1.4.1.30.4).
    pub plane_type: TrackPlaneType,
}

impl TrackPlane {
    /// Build `TrackPlane` from every field, in declaration order.
    pub fn new(track: TrackRef, plane_type: TrackPlaneType) -> Self {
        Self { track, plane_type }
    }
}

/// `TrackPlaneType` (RFC 9559 §5.1.4.1.30.4, Table 20).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TrackPlaneType {
    /// `0` — left eye.
    LeftEye,
    /// `1` — right eye.
    RightEye,
    /// `2` — background.
    Background,
    /// `3..` — a value registered under the IANA "Matroska Track Plane
    /// Types" registry (RFC 9559 §27.17) that this build doesn't name.
    Other(u64),
}

impl TrackPlaneType {
    /// Map a raw `TrackPlaneType` integer onto the enum, preserving
    /// unrecognised values via [`TrackPlaneType::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::TRACK_PLANE_TYPE_LEFT_EYE => TrackPlaneType::LeftEye,
            ids::TRACK_PLANE_TYPE_RIGHT_EYE => TrackPlaneType::RightEye,
            ids::TRACK_PLANE_TYPE_BACKGROUND => TrackPlaneType::Background,
            other => TrackPlaneType::Other(other),
        }
    }

    /// Inverse of [`TrackPlaneType::from_raw`] — round-trip an enum value
    /// back to its `TrackPlaneType` integer (RFC 9559 §5.1.4.1.30.4,
    /// Table 20). Used by the mux side when writing a `TrackPlane`. The
    /// [`TrackPlaneType::Other`] forward-compat variant passes its wrapped
    /// value through verbatim.
    pub fn to_raw(self) -> u64 {
        match self {
            TrackPlaneType::LeftEye => ids::TRACK_PLANE_TYPE_LEFT_EYE,
            TrackPlaneType::RightEye => ids::TRACK_PLANE_TYPE_RIGHT_EYE,
            TrackPlaneType::Background => ids::TRACK_PLANE_TYPE_BACKGROUND,
            TrackPlaneType::Other(v) => v,
        }
    }
}

/// A reference to a track from within a [`TrackOperation`], keyed by
/// `TrackUID`. The `stream_index` is the resolved 0-indexed position in
/// [`Demuxer::streams`] when the UID
/// matches a track in the same Segment, or `None` for a dangling
/// reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct TrackRef {
    /// The referenced `TrackUID` as stored in the file.
    pub track_uid: u64,
    /// Resolved 0-indexed stream index, or `None` when no track in the
    /// Segment carries this `TrackUID`.
    pub stream_index: Option<u32>,
}

/// Provenance of a packet synthesised by TrackOperation application
/// (RFC 9559 §5.1.4.1.30 + §18.8) — see
/// [`MkvDemuxer::set_apply_track_operations`] and
/// [`MkvDemuxer::virtual_packet_origin`].
///
/// When application is enabled, every packet whose track is referenced by a
/// virtual track's `TrackOperation` is followed by a synthesised copy
/// re-tagged with the virtual track's stream index — §18.8's "the Block
/// elements ... of all the tracks SHOULD be used as if they were defined
/// for this new virtual Track", generalised to both operation kinds. This
/// record identifies, for such a synthesised packet, which source stream
/// the bytes came from and which `TrackOperation` reference pulled it in —
/// a caller feeding a stereoscopic `TrackCombinePlanes` track routes each
/// packet to the decoder for its plane by matching `role`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct VirtualPacketOrigin {
    /// Stream index of the virtual track the packet was synthesised for
    /// (always equal to the returned packet's `stream_index`).
    pub virtual_stream: u32,
    /// Stream index of the real track whose Block supplied the bytes.
    pub source_stream: u32,
    /// Which `TrackOperation` reference pulled the source in.
    pub role: VirtualPacketRole,
}

impl VirtualPacketOrigin {
    /// Build `VirtualPacketOrigin` from every field, in declaration order.
    pub fn new(virtual_stream: u32, source_stream: u32, role: VirtualPacketRole) -> Self {
        Self {
            virtual_stream,
            source_stream,
            role,
        }
    }
}

/// The `TrackOperation` reference kind behind a synthesised virtual-track
/// packet — see [`VirtualPacketOrigin::role`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum VirtualPacketRole {
    /// The source is a `TrackCombinePlanes > TrackPlane` reference (RFC
    /// 9559 §5.1.4.1.30.2): the packet carries one plane of the combined
    /// stereo-3D picture, in the role given by its `TrackPlaneType`
    /// (§5.1.4.1.30.4 — left eye / right eye / background). Each plane
    /// still decodes with its own decoder; the container only assembles
    /// the virtual track's packet stream (§18.8: the codec ID of a
    /// virtual track is meaningless).
    Plane(TrackPlaneType),
    /// The source is a `TrackJoinBlocks > TrackJoinUID` reference (RFC
    /// 9559 §5.1.4.1.30.6): the packet is one of the joined tracks'
    /// Blocks, used as if it were defined for the virtual track.
    Joined,
}

/// Invert the per-stream `TrackOperation` table into a per-*source*-stream
/// consumer map: `result[source]` lists every virtual-track reference that
/// consumes `source`'s Blocks when TrackOperation application (RFC 9559
/// §18.8) is enabled, as the [`VirtualPacketOrigin`] each synthesised copy
/// will carry.
///
/// Order within one source's list: virtual tracks by ascending stream
/// index; within one `TrackOperation`, `TrackCombinePlanes` references
/// before `TrackJoinBlocks` references, each in on-disk order — so the
/// synthesised copies queued after a source packet always land in a
/// deterministic order.
///
/// References that cannot be applied contribute no consumer: a dangling
/// `TrackJoinUID` / `TrackPlaneUID` (`stream_index == None` — there is no
/// track to copy from) and a self-reference (the virtual track naming its
/// own stream — the copy would duplicate the packet onto itself).
fn build_virtual_consumers(
    track_operations: &[Option<TrackOperation>],
) -> Vec<Vec<VirtualPacketOrigin>> {
    let mut consumers: Vec<Vec<VirtualPacketOrigin>> = vec![Vec::new(); track_operations.len()];
    for (virtual_idx, op) in track_operations.iter().enumerate() {
        let Some(op) = op else { continue };
        let virtual_stream = virtual_idx as u32;
        for plane in &op.planes {
            let Some(src) = plane.track.stream_index else {
                continue;
            };
            if src == virtual_stream || (src as usize) >= track_operations.len() {
                continue;
            }
            consumers[src as usize].push(VirtualPacketOrigin {
                virtual_stream,
                source_stream: src,
                role: VirtualPacketRole::Plane(plane.plane_type),
            });
        }
        for join in &op.join_tracks {
            let Some(src) = join.stream_index else {
                continue;
            };
            if src == virtual_stream || (src as usize) >= track_operations.len() {
                continue;
            }
            consumers[src as usize].push(VirtualPacketOrigin {
                virtual_stream,
                source_stream: src,
                role: VirtualPacketRole::Joined,
            });
        }
    }
    consumers
}

/// One `BlockAdditionMapping` master (RFC 9559 §5.1.4.1.17) on a
/// `TrackEntry`: describes how the per-frame `BlockAdditional` data
/// (`BlockGroup > BlockAdditions > BlockMore > BlockAdditional`, §5.1.3.5.2.4)
/// for a given `BlockAddID` value (§5.1.3.5.2.3) is to be interpreted.
///
/// A track that uses `BlockAdditional` to carry side-channel payloads
/// (e.g. WebM alpha at `BlockAddID == 1`, HDR dynamic metadata, ITU-T T.35
/// frame-level metadata) declares one mapping per non-default
/// `BlockAddID` value it intends to emit. The mapping itself carries no
/// payload bytes — it links a `BlockAddID` to a registered
/// [`addid_type`](Self::addid_type) value plus optional per-track
/// [`extra_data`](Self::extra_data) the type interpreter consults.
///
/// Surfaced per stream via [`MkvDemuxer::block_addition_mappings`].
/// Multiple mappings per `TrackEntry` are permitted by the spec (no
/// `maxOccurs` on §5.1.4.1.17) and surface as a `&[BlockAdditionMapping]`
/// in on-disk order.
///
/// Container-level only — the bytes inside `BlockAdditional` are not
/// surfaced here; this just declares the *shape* of the side channel.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct BlockAdditionMapping {
    /// `BlockAddIDValue` (RFC 9559 §5.1.4.1.17.1) — the `BlockAddID`
    /// (§5.1.3.5.2.3) value this mapping describes. Range is "`>=2`"
    /// per the spec because `BlockAddID == 1` is reserved for the
    /// codec-defined default and needs no mapping. `None` when the
    /// `BlockAdditionMapping` master had no `BlockAddIDValue` child —
    /// the spec gives the field no default and no minOccurs, so absence
    /// is preserved verbatim.
    pub value: Option<u64>,
    /// `BlockAddIDName` (RFC 9559 §5.1.4.1.17.2) — a human-readable
    /// label for the mapping. `None` when the element was absent (the
    /// spec gives the field no default).
    pub name: Option<String>,
    /// `BlockAddIDType` (RFC 9559 §5.1.4.1.17.3) — the IANA-registered
    /// type identifier the `BlockAdditional` payload follows. Spec
    /// default `0` (codec-defined) is materialised so a `BlockAdditionMapping`
    /// master with no `BlockAddIDType` child decodes as `0`; the spec's
    /// usage note then constrains both `BlockAddIDValue` and the
    /// matching `BlockAddID` to be `1` for that case.
    pub addid_type: u64,
    /// `BlockAddIDExtraData` (RFC 9559 §5.1.4.1.17.4) — opaque per-track
    /// binary state the type interpreter consults to decode
    /// `BlockAdditional` payloads. `None` when the element was absent
    /// (the spec gives the field no default).
    pub extra_data: Option<Vec<u8>>,
}

impl BlockAdditionMapping {
    /// True when this mapping points at the codec-defined default
    /// (`addid_type == 0`). Per RFC 9559 §5.1.4.1.17.3's usage note,
    /// such a mapping constrains its `BlockAddIDValue` (and the
    /// matching `BlockAddID`) to `1`.
    pub fn is_codec_defined(&self) -> bool {
        self.addid_type == 0
    }
}

/// One per-Block side-channel payload from a
/// `BlockGroup > BlockAdditions > BlockMore` master (RFC 9559
/// §5.1.3.5.2.1) — the typed pairing of a `BlockAddID` (§5.1.3.5.2.3)
/// with its `BlockAdditional` bytes (§5.1.3.5.2.2).
///
/// `BlockAdditional` data completes the Block's frame data: the
/// canonical user is WebM alpha-channel data (`BlockAddID == 1` on a
/// track whose `Video > AlphaMode` is `1` — see
/// [`MkvDemuxer::video_alpha_mode`]), but HDR dynamic metadata and
/// similar per-frame extensions ride the same channel under ids `>= 2`
/// described by the track's `BlockAdditionMapping` masters
/// (§5.1.4.1.17 — see [`MkvDemuxer::block_addition_mappings`]). The
/// container surfaces the bytes verbatim; their semantics stay with the
/// codec / track-format extension that owns the id.
///
/// Surfaced per packet via [`MkvDemuxer::block_additions`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockAddition {
    id: u64,
    data: Vec<u8>,
}

impl BlockAddition {
    /// `BlockAddID` (RFC 9559 §5.1.3.5.2.3) — selects how the payload is
    /// interpreted. The spec default `1` (codec-defined) is materialised:
    /// a `BlockMore` with no explicit `BlockAddID` child decodes as `1`.
    /// Any other value is described by the `BlockAdditionMapping` whose
    /// `BlockAddIDValue` matches.
    pub fn block_add_id(&self) -> u64 {
        self.id
    }

    /// `BlockAdditional` (RFC 9559 §5.1.3.5.2.2) — the verbatim payload
    /// bytes, "interpreted by the codec as it wishes (using the
    /// BlockAddID)". Never parsed or validated by the container.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// True when the payload is codec-defined (`BlockAddID == 1`,
    /// §5.1.3.5.2.3) — e.g. the WebM alpha plane on a track whose
    /// `AlphaMode` is `1`.
    pub fn is_codec_defined(&self) -> bool {
        self.id == 1
    }
}

/// The non-`Block`, non-`BlockAdditions` children of a `BlockGroup`
/// (RFC 9559 §5.1.3.5) attached to the most recently returned packet.
///
/// `BlockDuration` (§5.1.3.5.3) is already surfaced on the packet's
/// `duration` field; the remaining four children carry information the
/// `Packet` type has no slot for, so they are folded into this side
/// record reachable through [`MkvDemuxer::block_group_meta`]:
///
/// * [`reference_blocks`](Self::reference_blocks) — every `ReferenceBlock`
///   (§5.1.3.5.5, signed integer, track ticks relative to this Block's
///   timestamp). A `BlockGroup` may carry several when the frame depends
///   on more than one reference. Empty for a keyframe (no `ReferenceBlock`
///   child) and for packets that came from a `SimpleBlock`.
/// * [`reference_priority`](Self::reference_priority) — `ReferencePriority`
///   (§5.1.3.5.4, uinteger, default `0`). `0` means the frame is not
///   referenced.
/// * [`codec_state`](Self::codec_state) — `CodecState` (§5.1.3.5.6, binary,
///   `minver: 2`): a new codec state private to the codec. `None` when the
///   child is absent.
/// * [`discard_padding`](Self::discard_padding) — `DiscardPadding`
///   (§5.1.3.5.7, signed integer, `minver: 4`): nanoseconds of silent data
///   added to the Block (positive = end, negative = beginning), to be
///   discarded during playback. `None` when the child is absent.
///
/// For a laced `Block`, every de-laced frame reports the same meta — the
/// `BlockGroup` children attach to the Block as a whole.
///
/// In addition to the four current children above, a `BlockGroup` written
/// by a historical Writer can carry the reclaimed DivX trick-track /
/// old-lacing children (RFC 9559 Appendix A.3..A.14). These are surfaced
/// verbatim for a faithful re-mux through:
///
/// * [`block_virtual`](Self::block_virtual) — `BlockVirtual` (A.3, binary):
///   a Block with no data stored where the real Block would be in display
///   order. `None` when absent.
/// * [`reference_virtual`](Self::reference_virtual) — `ReferenceVirtual`
///   (A.4, integer): the Segment Position of the data that would otherwise
///   be in the position of the virtual Block. `None` when absent.
/// * [`slices`](Self::slices) — every `Slices > TimeSlice` (A.5..A.11)
///   master, in on-disk order. Each [`TimeSlice`] folds the five reclaimed
///   per-lace timing fields. Empty when the `BlockGroup` carried no
///   `Slices` child (the common case).
/// * [`reference_frame`](Self::reference_frame) — `ReferenceFrame`
///   (A.12..A.14): the Smooth FF/RW trick-track back-reference, folding
///   `ReferenceOffset` and `ReferenceTimestamp`. `None` when absent.
///
/// None of the reclaimed children is interpreted by the container.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockGroupMeta {
    reference_blocks: Vec<i64>,
    reference_priority: u64,
    codec_state: Option<Vec<u8>>,
    discard_padding: Option<i64>,
    block_virtual: Option<Vec<u8>>,
    reference_virtual: Option<i64>,
    slices: Vec<TimeSlice>,
    reference_frame: Option<ReferenceFrame>,
}

/// A reclaimed `Slices > TimeSlice` master (RFC 9559 Appendix A.6..A.11)
/// carried by a historical `BlockGroup`. Each field is a pure on-disk
/// projection — absence is observable (`None`), a present `0` round-trips
/// as `Some(0)`. The container never interprets these; interpreting a
/// `TimeSlice` is explicitly "not required for playback" (A.6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TimeSlice {
    lace_number: Option<u64>,
    frame_number: Option<u64>,
    block_addition_id: Option<u64>,
    delay: Option<u64>,
    slice_duration: Option<u64>,
}

impl TimeSlice {
    /// Construct a `TimeSlice` from its five optional reclaimed fields. The
    /// mux side uses this to queue a `Slices > TimeSlice` for a faithful
    /// re-mux; a `None` field emits no child for that element.
    pub fn from_fields(
        lace_number: Option<u64>,
        frame_number: Option<u64>,
        block_addition_id: Option<u64>,
        delay: Option<u64>,
        slice_duration: Option<u64>,
    ) -> Self {
        Self {
            lace_number,
            frame_number,
            block_addition_id,
            delay,
            slice_duration,
        }
    }

    /// `LaceNumber` (A.7) — the reverse frame number in the lace
    /// (`0` = last frame, `1` = next to last, …). `None` when absent.
    pub fn lace_number(&self) -> Option<u64> {
        self.lace_number
    }

    /// `FrameNumber` (A.8) — the number of the frame to generate from this
    /// lace with this delay. `None` when absent.
    pub fn frame_number(&self) -> Option<u64> {
        self.frame_number
    }

    /// `BlockAdditionID` (A.9) — the id of the `BlockAdditional` element
    /// (`0` = the main Block). `None` when absent.
    pub fn block_addition_id(&self) -> Option<u64> {
        self.block_addition_id
    }

    /// `Delay` (A.10) — the delay to apply, in Track Ticks. `None` when
    /// absent.
    pub fn delay(&self) -> Option<u64> {
        self.delay
    }

    /// `SliceDuration` (A.11) — the duration to apply, in Track Ticks.
    /// `None` when absent.
    pub fn slice_duration(&self) -> Option<u64> {
        self.slice_duration
    }

    /// True when none of the five reclaimed fields were present on disk.
    pub fn is_empty(&self) -> bool {
        self.lace_number.is_none()
            && self.frame_number.is_none()
            && self.block_addition_id.is_none()
            && self.delay.is_none()
            && self.slice_duration.is_none()
    }
}

/// A reclaimed `ReferenceFrame` master (RFC 9559 Appendix A.12..A.14)
/// describing the last reference frame of a Smooth FF/RW DivX trick
/// track. Both children are pure on-disk projections (`None` = absent).
/// The container never interprets these.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReferenceFrame {
    reference_offset: Option<u64>,
    reference_timestamp: Option<u64>,
}

impl ReferenceFrame {
    /// Construct a `ReferenceFrame` from its two optional reclaimed fields.
    /// The mux side uses this to queue a `ReferenceFrame` master for a
    /// faithful re-mux; a `None` field emits no child for that element.
    pub fn from_fields(reference_offset: Option<u64>, reference_timestamp: Option<u64>) -> Self {
        Self {
            reference_offset,
            reference_timestamp,
        }
    }

    /// `ReferenceOffset` (A.13) — the relative byte offset from the
    /// previous `BlockGroup` for this Smooth FF/RW video track to this
    /// containing `BlockGroup`. `None` when absent.
    pub fn reference_offset(&self) -> Option<u64> {
        self.reference_offset
    }

    /// `ReferenceTimestamp` (A.14) — the timestamp of the `BlockGroup`
    /// pointed to by `ReferenceOffset`, in Track Ticks. `None` when absent.
    pub fn reference_timestamp(&self) -> Option<u64> {
        self.reference_timestamp
    }

    /// True when neither child was present on disk.
    pub fn is_empty(&self) -> bool {
        self.reference_offset.is_none() && self.reference_timestamp.is_none()
    }
}

impl BlockGroupMeta {
    /// `ReferenceBlock` values (RFC 9559 §5.1.3.5.5), in on-disk order.
    /// Each is a track-tick offset relative to this Block's timestamp
    /// identifying a Block this one depends on. Empty for a keyframe.
    pub fn reference_blocks(&self) -> &[i64] {
        &self.reference_blocks
    }

    /// `ReferencePriority` (RFC 9559 §5.1.3.5.4). The spec default `0`
    /// (frame not referenced) is materialised when the child is absent.
    pub fn reference_priority(&self) -> u64 {
        self.reference_priority
    }

    /// `CodecState` (RFC 9559 §5.1.3.5.6) — verbatim codec-private state
    /// bytes, or `None` when the `BlockGroup` has no `CodecState` child.
    pub fn codec_state(&self) -> Option<&[u8]> {
        self.codec_state.as_deref()
    }

    /// `DiscardPadding` (RFC 9559 §5.1.3.5.7) in Matroska Ticks
    /// (nanoseconds). `None` when the `BlockGroup` has no `DiscardPadding`
    /// child.
    pub fn discard_padding(&self) -> Option<i64> {
        self.discard_padding
    }

    /// `DiscardPadding` as samples to trim at `sample_rate` (nearest):
    /// `(from the start, from the end)` of the Block's decoded output —
    /// a positive element value pads the end, a negative one the start
    /// (§5.1.3.5.7). `(0, 0)` when the element is absent.
    pub fn trim_samples(&self, sample_rate: u32) -> (u64, u64) {
        match self.discard_padding {
            Some(ns) if ns > 0 => (0, ns_to_samples(ns as u64, sample_rate)),
            Some(ns) if ns < 0 => (ns_to_samples(ns.unsigned_abs(), sample_rate), 0),
            _ => (0, 0),
        }
    }

    /// `BlockVirtual` (RFC 9559 Appendix A.3) — the verbatim bytes of a
    /// reclaimed data-less Block stored where the real Block would be in
    /// display order. `None` when the `BlockGroup` has no `BlockVirtual`
    /// child (the common case). Never interpreted by the container.
    pub fn block_virtual(&self) -> Option<&[u8]> {
        self.block_virtual.as_deref()
    }

    /// `ReferenceVirtual` (RFC 9559 Appendix A.4) — the Segment Position
    /// of the data that would otherwise be in the position of the virtual
    /// Block. `None` when absent.
    pub fn reference_virtual(&self) -> Option<i64> {
        self.reference_virtual
    }

    /// Every reclaimed `Slices > TimeSlice` master (RFC 9559 Appendix
    /// A.5..A.11) the `BlockGroup` carried, in on-disk order. Empty for the
    /// common case (no `Slices` child). See [`TimeSlice`].
    pub fn slices(&self) -> &[TimeSlice] {
        &self.slices
    }

    /// The reclaimed `ReferenceFrame` master (RFC 9559 Appendix
    /// A.12..A.14) describing the last reference frame of a Smooth FF/RW
    /// DivX trick track. `None` when absent. See [`ReferenceFrame`].
    pub fn reference_frame(&self) -> Option<&ReferenceFrame> {
        self.reference_frame.as_ref()
    }

    /// True when none of the optional children were present — i.e.
    /// the `BlockGroup` carried only a `Block` (and possibly
    /// `BlockAdditions` / `BlockDuration`, surfaced elsewhere).
    pub fn is_empty(&self) -> bool {
        self.reference_blocks.is_empty()
            && self.reference_priority == 0
            && self.codec_state.is_none()
            && self.discard_padding.is_none()
            && self.block_virtual.is_none()
            && self.reference_virtual.is_none()
            && self.slices.is_empty()
            && self.reference_frame.is_none()
    }
}

/// The six per-track "audience" flags from RFC 9559 §5.1.4.1.6..§5.1.4.1.11.
///
/// Each flag is a 0-or-1 hint about how a player should present the track
/// to a particular kind of viewer:
///
/// * [`forced`](Self::forced) (§5.1.4.1.6): subtitle track eligible for
///   automatic selection by the player when it matches the user's language
///   preference, even if the user normally disables subtitles — used for
///   foreign-language translations of audio or burnt-in on-screen text.
/// * [`hearing_impaired`](Self::hearing_impaired) (§5.1.4.1.7): the track
///   is suitable for users with hearing impairments (e.g. SDH subtitles).
/// * [`visual_impaired`](Self::visual_impaired) (§5.1.4.1.8): the track is
///   suitable for users with visual impairments (e.g. audio description).
/// * [`text_descriptions`](Self::text_descriptions) (§5.1.4.1.9): the track
///   carries textual descriptions of video content.
/// * [`original`](Self::original) (§5.1.4.1.10): the track is in the
///   content's original language (vs a dub).
/// * [`commentary`](Self::commentary) (§5.1.4.1.11): the track contains
///   commentary (director's commentary, etc.).
///
/// **Defaults**: only `FlagForced` carries a spec default (`0`); the other
/// five elements (`minver: 4`) carry no spec default. The typed surface
/// reflects that asymmetry: [`forced`](Self::forced) is a bare `bool` (the
/// default `0` is always materialised, so an empty `TrackEntry` decodes
/// `forced == false`), while the other five are `Option<bool>` — `None`
/// when the on-disk element was absent, `Some(true)` / `Some(false)` when
/// the writer set it explicitly. The §5.1.4.1.7..§5.1.4.1.11 wording
/// ("Set to 1 *if and only if* …") makes a writer's *explicit* `0` a
/// stronger signal than absence, so collapsing absence to `false` would
/// throw away information.
///
/// **Spec scope**: §5.1.4.1.6 mentions `FlagForced` "applies only to
/// subtitles" — but the spec carries the element on every `TrackEntry`
/// with `minOccurs: 1`, so the typed surface returns a record for every
/// track (audio / video / subtitle / button / control) and trusts the
/// caller to apply it only where meaningful.
///
/// Surfaced per stream via [`MkvDemuxer::track_audience_flags`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrackAudienceFlags {
    forced: bool,
    hearing_impaired: Option<bool>,
    visual_impaired: Option<bool>,
    text_descriptions: Option<bool>,
    original: Option<bool>,
    commentary: Option<bool>,
}

impl TrackAudienceFlags {
    /// `FlagForced` (RFC 9559 §5.1.4.1.6). `true` exactly when the track
    /// is a forced subtitle eligible for automatic selection. The spec
    /// default `0` is materialised, so a `TrackEntry` with no `FlagForced`
    /// child decodes `false`.
    pub fn forced(&self) -> bool {
        self.forced
    }

    /// `FlagHearingImpaired` (RFC 9559 §5.1.4.1.7). `Some(true)` exactly
    /// when the writer explicitly marked the track as SDH-style suitable
    /// for hearing-impaired users; `Some(false)` when the writer
    /// explicitly cleared the flag; `None` when the element was absent
    /// from disk (the spec gives no default).
    pub fn hearing_impaired(&self) -> Option<bool> {
        self.hearing_impaired
    }

    /// `FlagVisualImpaired` (RFC 9559 §5.1.4.1.8). `Some(true)` exactly
    /// when the writer explicitly marked the track as suitable for
    /// visually-impaired users (e.g. an audio-description track);
    /// `Some(false)` / `None` follow the same convention as
    /// [`hearing_impaired`](Self::hearing_impaired).
    pub fn visual_impaired(&self) -> Option<bool> {
        self.visual_impaired
    }

    /// `FlagTextDescriptions` (RFC 9559 §5.1.4.1.9). `Some(true)` when
    /// the writer marked the track as carrying textual descriptions of
    /// video content; `Some(false)` / `None` per the same convention.
    pub fn text_descriptions(&self) -> Option<bool> {
        self.text_descriptions
    }

    /// `FlagOriginal` (RFC 9559 §5.1.4.1.10). `Some(true)` when the
    /// writer marked the track as carrying the content's original
    /// language; `Some(false)` for a dubbed track explicitly cleared by
    /// the writer; `None` when the element was absent.
    pub fn original(&self) -> Option<bool> {
        self.original
    }

    /// `FlagCommentary` (RFC 9559 §5.1.4.1.11). `Some(true)` when the
    /// writer marked the track as a commentary track; `Some(false)` /
    /// `None` per the same convention.
    pub fn commentary(&self) -> Option<bool> {
        self.commentary
    }

    /// `true` exactly when no flag distinguishes the track from a default
    /// presentation: `forced` is `false`, and the §minver-4 flags are
    /// either absent (`None`) or explicitly cleared (`Some(false)`). A
    /// quick filter for "is this a vanilla content track."
    pub fn is_default_presentation(&self) -> bool {
        !self.forced
            && !matches!(self.hearing_impaired, Some(true))
            && !matches!(self.visual_impaired, Some(true))
            && !matches!(self.text_descriptions, Some(true))
            && !matches!(self.original, Some(true))
            && !matches!(self.commentary, Some(true))
    }

    /// `true` when any §5.1.4.1.7..§5.1.4.1.11 accessibility flag is
    /// explicitly set — the track caters to a viewer with hearing or
    /// visual impairment, or carries textual descriptions of video
    /// content. Useful for an "accessibility track" filter that ignores
    /// the spec's silence-vs-explicit-zero distinction.
    pub fn is_accessibility(&self) -> bool {
        matches!(self.hearing_impaired, Some(true))
            || matches!(self.visual_impaired, Some(true))
            || matches!(self.text_descriptions, Some(true))
    }
}

/// Translate a raw audience-flag uinteger into a `bool` per the
/// §5.1.4.1.6..§5.1.4.1.11 "range: 0-1" rule. Values outside `{0,1}` are
/// conservatively folded to `true` — a writer who emitted a non-zero
/// payload almost certainly intended the flag to be set, and dropping the
/// signal back to `false` would silently mask malformed input. The typed
/// surface never reports the raw integer, so the choice is internal.
#[inline]
fn audience_flag_to_bool(v: u64) -> bool {
    v != 0
}

/// The per-track `Audio` settings from RFC 9559 §5.1.4.1.29.
///
/// Every audio track carries an `Audio` master with four children:
///
/// * [`sampling_frequency`](Self::sampling_frequency) (§5.1.4.1.29.1): the
///   on-disk Sampling Frequency in Hz. `minOccurs: 1`, default `0x1.f4p+12`
///   (8000.0). The typed surface materialises the default uniformly so
///   every track exposes a non-zero Hz value.
/// * [`output_sampling_frequency`](Self::output_sampling_frequency)
///   (§5.1.4.1.29.2): the real output sampling frequency in Hz used for
///   Spectral Band Replication (SBR). `maxOccurs: 1`, no `minOccurs`, with
///   a *derived* default — Table 19 says "The default value for
///   OutputSamplingFrequency of the same TrackEntry is equal to the
///   SamplingFrequency." The accessor folds that derivation, so a track
///   that doesn't emit the element still returns a meaningful number.
///   Pair with
///   [`output_sampling_frequency_explicit`](Self::output_sampling_frequency_explicit)
///   when the silence-vs-explicit distinction is load-bearing — e.g. a
///   re-muxer that doesn't want to materialise an `OutputSamplingFrequency`
///   element that wasn't on disk.
/// * [`channels`](Self::channels) (§5.1.4.1.29.3): channel count.
///   `minOccurs: 1`, default `1`. Mono is the spec's silence-fallback. The
///   typed surface materialises the default uniformly.
/// * [`bit_depth`](Self::bit_depth) (§5.1.4.1.29.4): bits per sample,
///   "mostly used for PCM". `maxOccurs: 1`, no `minOccurs`, no spec
///   default. The accessor returns `Option<u64>` — `None` exactly when the
///   writer omitted the element.
///
/// **Range checks**. `SamplingFrequency` and `OutputSamplingFrequency` are
/// ranged "> 0x0p+0" — the typed surface preserves whatever value the
/// writer emitted (a `0` or negative is observable through the accessor
/// for diagnostics) but the §5.1.4.1.29.1 default itself is `8000.0`, not
/// `0.0`. `Channels` is ranged "not 0"; `BitDepth` is ranged "not 0".
///
/// **`Audio`-master presence**. The typed accessor surfaces a record only
/// when the on-disk `TrackEntry` carried an `Audio` master. Video /
/// subtitle / button tracks (where the `Audio` master is `maxOccurs: 1`
/// but mandates no `minOccurs` at the `TrackEntry` level) return `None`
/// from [`MkvDemuxer::track_audio`]. An audio track without an `Audio`
/// child is technically malformed per the Matroska schema — the typed
/// surface treats it as a missing master and returns `None` rather than
/// synthesising a record from the §5.1.4.1.29.1 / .3 defaults.
///
/// Surfaced per stream via [`MkvDemuxer::track_audio`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackAudio {
    sampling_frequency: f64,
    output_sampling_frequency_explicit: Option<f64>,
    channels: u64,
    bit_depth: Option<u64>,
    emphasis_explicit: Option<u64>,
}

/// `Emphasis` values (Matroska v5 element `0x52F1`, staged
/// `post-rfc9559-elements.md`) — the emphasis filter applied to the
/// stored audio samples. "The player MUST apply the inverse emphasis to
/// get the proper audio samples": the MUST is on the *player*, not the
/// muxer — a decoder that ignores a non-zero value produces audibly
/// wrong (over-bright) output.
///
/// The enumeration is closed by the schema (no `enum source` registry
/// extension, no FCFS path) and deliberately non-contiguous: values 6..=9
/// and 17+ are unassigned (only value `2` is labelled `reserved`), so
/// unlisted values surface as [`AudioEmphasis::Unknown`]. The schema
/// gives filter *time constants*, not coefficients — deriving the actual
/// de-emphasis filters belongs to the cited external standards, not the
/// container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AudioEmphasis {
    /// `0` — no emphasis (the spec default).
    NoEmphasis,
    /// `1` — CD audio: "First order filter with zero point at 50
    /// microseconds and a pole at 15 microseconds. Also found on DVD
    /// Audio and MPEG audio."
    CdAudio,
    /// `2` — reserved. A writer must not emit it; a reader should treat
    /// it as unknown (surfaced as its own variant so the on-disk value
    /// stays distinguishable from the unassigned ones).
    Reserved,
    /// `3` — CCIT J.17 (upstream label spelling; the ITU-T
    /// Recommendation J.17 pre-emphasis curve).
    CcitJ17,
    /// `4` — FM 50: "FM Radio in Europe. RC Filter with a time constant
    /// of 50 microseconds."
    Fm50,
    /// `5` — FM 75: "FM Radio in the USA. RC Filter with a time constant
    /// of 75 microseconds."
    Fm75,
    /// `10` — Phono RIAA: t1=3180, t2=318, t3=75 microseconds.
    PhonoRiaa,
    /// `11` — Phono IEC N78: t1=3180, t2=450, t3=50 microseconds.
    PhonoIecN78,
    /// `12` — Phono TELDEC: t1=3180, t2=318, t3=50 microseconds.
    PhonoTeldec,
    /// `13` — Phono EMI: t1=2500, t2=500, t3=70 microseconds.
    PhonoEmi,
    /// `14` — Phono Columbia LP: t1=1590, t2=318, t3=100 microseconds.
    PhonoColumbiaLp,
    /// `15` — Phono LONDON: t1=1590, t2=318, t3=50 microseconds.
    PhonoLondon,
    /// `16` — Phono NARTB: t1=3180, t2=318, t3=100 microseconds.
    PhonoNartb,
    /// An unassigned value (6..=9 or 17+). Carries the raw integer
    /// verbatim.
    Unknown(u64),
}

impl AudioEmphasis {
    /// Map a raw `Emphasis` payload onto the enum, preserving unassigned
    /// values via [`AudioEmphasis::Unknown`]. Non-contiguous by design —
    /// do not model the value space as a dense array index.
    pub fn from_raw(v: u64) -> Self {
        match v {
            0 => AudioEmphasis::NoEmphasis,
            1 => AudioEmphasis::CdAudio,
            2 => AudioEmphasis::Reserved,
            3 => AudioEmphasis::CcitJ17,
            4 => AudioEmphasis::Fm50,
            5 => AudioEmphasis::Fm75,
            10 => AudioEmphasis::PhonoRiaa,
            11 => AudioEmphasis::PhonoIecN78,
            12 => AudioEmphasis::PhonoTeldec,
            13 => AudioEmphasis::PhonoEmi,
            14 => AudioEmphasis::PhonoColumbiaLp,
            15 => AudioEmphasis::PhonoLondon,
            16 => AudioEmphasis::PhonoNartb,
            other => AudioEmphasis::Unknown(other),
        }
    }

    /// Inverse of [`AudioEmphasis::from_raw`] — round-trip the enum back
    /// to its on-disk integer.
    pub fn to_raw(self) -> u64 {
        match self {
            AudioEmphasis::NoEmphasis => 0,
            AudioEmphasis::CdAudio => 1,
            AudioEmphasis::Reserved => 2,
            AudioEmphasis::CcitJ17 => 3,
            AudioEmphasis::Fm50 => 4,
            AudioEmphasis::Fm75 => 5,
            AudioEmphasis::PhonoRiaa => 10,
            AudioEmphasis::PhonoIecN78 => 11,
            AudioEmphasis::PhonoTeldec => 12,
            AudioEmphasis::PhonoEmi => 13,
            AudioEmphasis::PhonoColumbiaLp => 14,
            AudioEmphasis::PhonoLondon => 15,
            AudioEmphasis::PhonoNartb => 16,
            AudioEmphasis::Unknown(v) => v,
        }
    }

    /// `true` when playback needs an inverse (de-emphasis) filter — a
    /// *known, assigned* filter value. `NoEmphasis` needs nothing;
    /// `Reserved` and `Unknown(_)` name no filter to invert, so a player
    /// can only pass those samples through (and may want to warn).
    pub fn needs_deemphasis(self) -> bool {
        !matches!(
            self,
            AudioEmphasis::NoEmphasis | AudioEmphasis::Reserved | AudioEmphasis::Unknown(_)
        )
    }
}

impl TrackAudio {
    /// `SamplingFrequency` (RFC 9559 §5.1.4.1.29.1), in Hz. The spec
    /// default `0x1.f4p+12` (= `8000.0`) is materialised, so an `Audio`
    /// master with no explicit child returns `8000.0` — never `0.0`.
    pub fn sampling_frequency(&self) -> f64 {
        self.sampling_frequency
    }

    /// `OutputSamplingFrequency` (RFC 9559 §5.1.4.1.29.2), in Hz, with
    /// the §Table 19 derived default applied: when the element was absent
    /// the accessor returns `sampling_frequency()`. Use
    /// [`output_sampling_frequency_explicit`](Self::output_sampling_frequency_explicit)
    /// when the on-disk presence matters.
    pub fn output_sampling_frequency(&self) -> f64 {
        self.output_sampling_frequency_explicit
            .unwrap_or(self.sampling_frequency)
    }

    /// `OutputSamplingFrequency` (RFC 9559 §5.1.4.1.29.2) as it appeared
    /// on disk. `Some(v)` when the writer emitted the element explicitly;
    /// `None` when the writer was silent (the derived default applies on
    /// the [`output_sampling_frequency`](Self::output_sampling_frequency)
    /// accessor).
    pub fn output_sampling_frequency_explicit(&self) -> Option<f64> {
        self.output_sampling_frequency_explicit
    }

    /// `Channels` (RFC 9559 §5.1.4.1.29.3). The spec default `1` is
    /// materialised, so an `Audio` master with no explicit child returns
    /// `1` (mono).
    pub fn channels(&self) -> u64 {
        self.channels
    }

    /// `BitDepth` (RFC 9559 §5.1.4.1.29.4), in bits per sample. `None`
    /// when the writer omitted the element — `BitDepth` has no spec
    /// default. Mostly used by PCM and other linear-sample codecs; lossy
    /// codecs typically omit it.
    pub fn bit_depth(&self) -> Option<u64> {
        self.bit_depth
    }

    /// `true` exactly when the writer emitted an explicit
    /// `OutputSamplingFrequency` greater than `SamplingFrequency`. The
    /// spec describes `OutputSamplingFrequency` as the "Real output
    /// sampling frequency in Hz that is used for Spectral Band Replication
    /// (SBR) techniques" (§5.1.4.1.29.2). An SBR-encoded HE-AAC track
    /// typically halves the core sampling rate and doubles it on output;
    /// when the writer signals that explicitly, this predicate fires.
    ///
    /// Returns `false` when `OutputSamplingFrequency` was absent (the
    /// derived default equals `SamplingFrequency`, so no SBR doubling is
    /// signalled) **or** when the explicit value is ≤ the core
    /// `SamplingFrequency`.
    pub fn is_sbr(&self) -> bool {
        match self.output_sampling_frequency_explicit {
            Some(v) => v > self.sampling_frequency,
            None => false,
        }
    }

    /// `Emphasis` (Matroska v5 element `0x52F1`, staged
    /// `post-rfc9559-elements.md`) with the schema default `0`
    /// materialised. The element is "mandatory but defaulted"
    /// (`minOccurs: 1` with `default: 0`, RFC 8794 §11.1.5): it is
    /// logically always present, a writer MAY omit it when the value is
    /// `0`, and a reader MUST infer `0` when absent — so the decoded
    /// type is a bare [`AudioEmphasis`], never an `Option`.
    ///
    /// The stored samples are the *emphasised* ones: for any value other
    /// than [`AudioEmphasis::NoEmphasis`] the player MUST apply the
    /// inverse (de-emphasis) filter — see
    /// [`AudioEmphasis::needs_deemphasis`]. The element carries the
    /// CELLAR `stream copy keep="1"` marker: a re-mux without
    /// re-encoding must carry it over (dropping it is a correctness bug,
    /// not a cosmetic one) — use
    /// [`emphasis_explicit`](Self::emphasis_explicit) to mirror the
    /// exact on-disk presence.
    pub fn emphasis(&self) -> AudioEmphasis {
        AudioEmphasis::from_raw(self.emphasis_explicit.unwrap_or(0))
    }

    /// `Emphasis` as it appeared on disk. `Some(v)` when the writer
    /// emitted the element explicitly (including an explicit `0`);
    /// `None` when the writer was silent (the `0` default applies on
    /// [`emphasis`](Self::emphasis)). Lets a re-muxer avoid emitting an
    /// element the source omitted — emitting `Emphasis` (even as `0`)
    /// forces `DocTypeVersion >= 5` on an otherwise-v4 file.
    pub fn emphasis_explicit(&self) -> Option<AudioEmphasis> {
        self.emphasis_explicit.map(AudioEmphasis::from_raw)
    }
}

/// A track's nominal timing — `DefaultDuration` (RFC 9559 §5.1.4.1.13),
/// `DefaultDecodedFieldDuration` (§5.1.4.1.14), and `TrackTimestampScale`
/// (§5.1.4.1.15) folded into one typed record.
///
/// `DefaultDuration` is "the number of nanoseconds per frame" — one element
/// put into a (Simple)Block — and is the canonical source for a track's
/// nominal frame rate when the codec stream does not otherwise carry it.
/// It has a "not 0" range and no spec default, so it stays `Option<u64>`;
/// a malformed explicit `0` is dropped at parse time and surfaces as `None`.
///
/// `DefaultDecodedFieldDuration` (`minver: 4`) is the period between two
/// successive *fields* at the output of the decoding process. For an
/// interlaced sequence it equals that field period; for a progressive
/// sequence the spec defines it as half the frame period (§9). It likewise
/// has a "not 0" range and no default.
///
/// `TrackTimestampScale` (`maxver: 3`) is the float scale applied to this
/// track's Block timestamps relative to the other tracks — "mostly used to
/// adjust video speed when the audio length differs." Its spec default is
/// `1.0`, which [`track_timestamp_scale`](Self::track_timestamp_scale)
/// materialises; [`track_timestamp_scale_explicit`](Self::track_timestamp_scale_explicit)
/// preserves the on-disk presence. The spec notes most reader/writer
/// implementations ignore any value other than `1.0`, so the typical
/// on-disk state is "absent" → default `1.0`.
///
/// A record surfaces for every track (there is no master to gate it on);
/// a track that carried none of the three elements decodes as
/// `default_duration() == None`, `default_decoded_field_duration() == None`,
/// and `track_timestamp_scale() == 1.0` (the materialised default).
/// Surfaced per stream via [`MkvDemuxer::track_timing`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TrackTiming {
    default_duration: Option<u64>,
    default_decoded_field_duration: Option<u64>,
    track_timestamp_scale_explicit: Option<f64>,
}

impl TrackTiming {
    /// `DefaultDuration` (RFC 9559 §5.1.4.1.13), in nanoseconds per frame.
    /// `None` when the writer omitted the element (no spec default) or
    /// emitted a spec-illegal `0` (dropped at parse time).
    pub fn default_duration(&self) -> Option<u64> {
        self.default_duration
    }

    /// `DefaultDecodedFieldDuration` (RFC 9559 §5.1.4.1.14), in nanoseconds
    /// between two successive fields at the decoder output. `None` when the
    /// writer omitted the element (no spec default) or emitted a
    /// spec-illegal `0`.
    pub fn default_decoded_field_duration(&self) -> Option<u64> {
        self.default_decoded_field_duration
    }

    /// `TrackTimestampScale` (RFC 9559 §5.1.4.1.15) with the spec default
    /// `1.0` materialised: a track with no explicit element returns `1.0`.
    /// Use [`track_timestamp_scale_explicit`](Self::track_timestamp_scale_explicit)
    /// when the on-disk presence matters.
    pub fn track_timestamp_scale(&self) -> f64 {
        self.track_timestamp_scale_explicit.unwrap_or(1.0)
    }

    /// `TrackTimestampScale` (RFC 9559 §5.1.4.1.15) as it appeared on disk.
    /// `Some(v)` when the writer emitted a finite, positive value (the spec
    /// range is "> 0x0p+0"); `None` when the writer was silent (the `1.0`
    /// default applies on [`track_timestamp_scale`](Self::track_timestamp_scale))
    /// or emitted a non-finite / non-positive value (dropped at parse time).
    pub fn track_timestamp_scale_explicit(&self) -> Option<f64> {
        self.track_timestamp_scale_explicit
    }

    /// The track's nominal frame rate in frames per second, derived from
    /// `DefaultDuration` (`1e9 / default_duration` since the element is in
    /// nanoseconds per frame). `None` when `DefaultDuration` is absent — the
    /// container has no other nominal-rate source, so the caller must fall
    /// back to the codec stream's own timing. The result is exact for
    /// integer-ns durations; e.g. a 24000/1001 fps track stored as
    /// `41708333` ns yields `~23.976`.
    pub fn nominal_frame_rate(&self) -> Option<f64> {
        self.default_duration
            .map(|ns| 1_000_000_000.0_f64 / ns as f64)
    }

    /// `true` when this track carried none of the three timing elements —
    /// i.e. `DefaultDuration`, `DefaultDecodedFieldDuration`, and
    /// `TrackTimestampScale` were all absent on disk. In that state the
    /// record carries no information beyond the materialised
    /// `TrackTimestampScale` default of `1.0`.
    pub fn is_empty(&self) -> bool {
        self.default_duration.is_none()
            && self.default_decoded_field_duration.is_none()
            && self.track_timestamp_scale_explicit.is_none()
    }
}

/// A track's human-readable identity and selection metadata — the
/// `TrackEntry`-level elements that name the track, declare its language, and
/// gate automatic player selection, folded into one record.
///
/// Covered elements (all sit directly on `TrackEntry`, no gating master):
///
/// * `Name` (RFC 9559 §5.1.4.1.18) — a human-readable track name (utf-8).
///   No spec default; absence surfaces as `None` from [`name`](Self::name).
/// * `Language` (§5.1.4.1.19) — the track language in Matroska form
///   (ISO 639-2). Spec default `"eng"`.
/// * `LanguageBCP47` (§5.1.4.1.20, `minver: 4`) — the track language in
///   [RFC 5646](https://www.rfc-editor.org/rfc/rfc5646) (BCP-47) form. When present it supersedes `Language`
///   ("any Language elements ... MUST be ignored"); the
///   [`language`](Self::language) accessor honours that precedence, while
///   [`language_matroska`](Self::language_matroska) /
///   [`language_bcp47`](Self::language_bcp47) expose each raw value.
/// * `CodecName` (§5.1.4.1.23) — a human-readable codec name (utf-8).
/// * `FlagEnabled` (§5.1.4.1.4, `minver: 2`, default `1`) — set to `1` if the
///   track is usable.
/// * `FlagDefault` (§5.1.4.1.5, default `1`) — set to `1` if the track is
///   eligible for automatic selection by the player (see §19).
/// * `FlagLacing` (§5.1.4.1.12, default `1`) — set to `1` if the track MAY
///   carry laced Blocks. When `0`, all Blocks MUST have lacing disabled.
/// * `AttachmentLink` (§5.1.4.1.24, `maxver: 3`) — the `FileUID` of an
///   attachment this codec uses (e.g. a font for a subtitle track).
///
/// The three boolean flags carry a spec default (`1` for all of them); the
/// default-materialising accessors ([`enabled`](Self::enabled) /
/// [`default`](Self::default) / [`lacing_allowed`](Self::lacing_allowed)) fold
/// it in, while the `*_explicit` accessors preserve the on-disk presence so a
/// re-muxer can avoid emitting an element the source omitted. A record
/// surfaces for every track (the elements sit on `TrackEntry` directly);
/// [`is_default`](Self::is_default) reports the common all-absent state in
/// which the record carries only the materialised defaults. Surfaced per
/// stream via [`MkvDemuxer::track_identity`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrackIdentity {
    name: Option<String>,
    codec_name: Option<String>,
    language: Option<String>,
    language_bcp47: Option<String>,
    flag_enabled: Option<u64>,
    flag_default: Option<u64>,
    flag_lacing: Option<u64>,
    attachment_links: Vec<u64>,
}

impl TrackIdentity {
    /// `Name` (RFC 9559 §5.1.4.1.18) — a human-readable track name. `None`
    /// when the element was absent (it has no spec default).
    pub fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// `CodecName` (RFC 9559 §5.1.4.1.23) — a human-readable codec name.
    /// `None` when absent (no spec default).
    pub fn codec_name(&self) -> Option<&str> {
        self.codec_name.as_deref()
    }

    /// The track's effective language, honouring the §5.1.4.1.20 precedence:
    /// `LanguageBCP47` when present (it supersedes `Language`), otherwise
    /// `Language`. `None` when neither element was on disk — the spec default
    /// `"eng"` is *not* materialised so the "absent" signal survives for
    /// faithful re-mux. Use [`language_matroska`](Self::language_matroska) /
    /// [`language_bcp47`](Self::language_bcp47) to inspect each raw value.
    pub fn language(&self) -> Option<&str> {
        self.language_bcp47.as_deref().or(self.language.as_deref())
    }

    /// `Language` (RFC 9559 §5.1.4.1.19) exactly as it appeared on disk, in
    /// Matroska (ISO 639-2) form. `None` when the element was absent. Note
    /// that per the spec this value MUST be ignored when
    /// [`language_bcp47`](Self::language_bcp47) is `Some` — [`language`](Self::language)
    /// already applies that rule.
    pub fn language_matroska(&self) -> Option<&str> {
        self.language.as_deref()
    }

    /// `LanguageBCP47` (RFC 9559 §5.1.4.1.20) exactly as it appeared on disk,
    /// in [RFC 5646](https://www.rfc-editor.org/rfc/rfc5646) (BCP-47) form. `None` when the element was absent.
    pub fn language_bcp47(&self) -> Option<&str> {
        self.language_bcp47.as_deref()
    }

    /// `true` when [`language_bcp47`](Self::language_bcp47) is present and
    /// therefore takes precedence over any `Language` element on the same
    /// `TrackEntry` (RFC 9559 §5.1.4.1.20).
    pub fn uses_bcp47(&self) -> bool {
        self.language_bcp47.is_some()
    }

    /// `FlagEnabled` (RFC 9559 §5.1.4.1.4) with the spec default `1`
    /// materialised: a track with no explicit element is reported as enabled.
    /// Use [`enabled_explicit`](Self::enabled_explicit) when the on-disk
    /// presence matters.
    pub fn enabled(&self) -> bool {
        self.flag_enabled.map(|v| v != 0).unwrap_or(true)
    }

    /// `FlagEnabled` (RFC 9559 §5.1.4.1.4) as it appeared on disk. `Some(v)`
    /// when the writer emitted the element (including an explicit `0`); `None`
    /// when silent (the `1` default applies on [`enabled`](Self::enabled)).
    pub fn enabled_explicit(&self) -> Option<bool> {
        self.flag_enabled.map(|v| v != 0)
    }

    /// `FlagDefault` (RFC 9559 §5.1.4.1.5) with the spec default `1`
    /// materialised: a track with no explicit element is eligible for
    /// automatic player selection. Use [`default_explicit`](Self::default_explicit)
    /// when the on-disk presence matters.
    pub fn default(&self) -> bool {
        self.flag_default.map(|v| v != 0).unwrap_or(true)
    }

    /// `FlagDefault` (RFC 9559 §5.1.4.1.5) as it appeared on disk. `Some(v)`
    /// when present (including an explicit `0`); `None` when silent.
    pub fn default_explicit(&self) -> Option<bool> {
        self.flag_default.map(|v| v != 0)
    }

    /// `FlagLacing` (RFC 9559 §5.1.4.1.12) with the spec default `1`
    /// materialised: a track with no explicit element MAY carry laced Blocks.
    /// When `false`, all the track's Blocks MUST have lacing disabled. Use
    /// [`lacing_allowed_explicit`](Self::lacing_allowed_explicit) when the
    /// on-disk presence matters.
    pub fn lacing_allowed(&self) -> bool {
        self.flag_lacing.map(|v| v != 0).unwrap_or(true)
    }

    /// `FlagLacing` (RFC 9559 §5.1.4.1.12) as it appeared on disk. `Some(v)`
    /// when present (including an explicit `0`); `None` when silent.
    pub fn lacing_allowed_explicit(&self) -> Option<bool> {
        self.flag_lacing.map(|v| v != 0)
    }

    /// The first `AttachmentLink` (RFC 9559 §5.1.4.1.24, `maxver: 3`) — the
    /// `FileUID` (§5.1.6.5) of an attachment this track's codec uses, e.g. a
    /// font referenced by an ASS/SSA subtitle track. `None` when absent or
    /// when every occurrence was a spec-illegal `0` dropped at parse time
    /// (range "not 0"). The value matches an [`Attachment::uid`] surfaced by
    /// [`MkvDemuxer::attachments`]. Use
    /// [`attachment_links`](Self::attachment_links) for the full list — a
    /// track can reference several attachments (e.g. multiple fonts).
    pub fn attachment_link(&self) -> Option<u64> {
        self.attachment_links.first().copied()
    }

    /// Every `AttachmentLink` on the `TrackEntry`, in on-disk order.
    /// RFC 9559 prints `maxOccurs: 1` for the element, but errata ID 8615
    /// (Reported, Technical — transcribed in the staged
    /// `post-rfc9559-elements.md` §8) records that cap as bogus: "There can
    /// more more than one AttachmentLink in a TrackEntry", so the typed
    /// surface models a list. Spec-illegal `0`s are dropped at parse time;
    /// an empty slice means the element was absent.
    pub fn attachment_links(&self) -> &[u64] {
        &self.attachment_links
    }

    /// `true` when the track carried none of the identity elements on disk —
    /// no `Name`, `CodecName`, `Language`, `LanguageBCP47`, `AttachmentLink`,
    /// and none of the three flags. In that state the record carries only the
    /// materialised flag defaults (all `true`) and is information-free beyond
    /// them.
    pub fn is_default(&self) -> bool {
        self.name.is_none()
            && self.codec_name.is_none()
            && self.language.is_none()
            && self.language_bcp47.is_none()
            && self.flag_enabled.is_none()
            && self.flag_default.is_none()
            && self.flag_lacing.is_none()
            && self.attachment_links.is_empty()
    }
}

/// A track's codec-level timing — `CodecDelay` (RFC 9559 §5.1.4.1.25) paired
/// with `SeekPreRoll` (§5.1.4.1.26). Both sit directly on `TrackEntry`
/// (no gating master) and are expressed in Matroska Ticks — i.e. nanoseconds
/// (§11.1).
///
/// `CodecDelay` (`minver: 4`) is the built-in delay for the codec: the number
/// of codec samples the decoder discards during playback, encoded as a
/// duration in nanoseconds. Per the spec it "MUST be subtracted from each
/// frame timestamp in order to get the timestamp that will be actually
/// played." For an Opus track this is the encoder pre-skip converted to ns;
/// the muxer side writes exactly that on the `oxideav-opus` path.
///
/// `SeekPreRoll` (`minver: 4`) is the duration of data the decoder MUST decode
/// after a discontinuity (a seek) before the decoded output is valid, again in
/// nanoseconds. For Opus the conventional value is 80 ms.
///
/// Both elements carry the spec default `0` and — unlike the
/// `DefaultDuration` / `DefaultDecodedFieldDuration` pair — have *no* "not 0"
/// range, so an explicit on-disk `0` is a legal value distinct from "the
/// element was absent." The default-materialising accessors
/// ([`codec_delay`](Self::codec_delay) / [`seek_pre_roll`](Self::seek_pre_roll))
/// fold the `0` default in; the `*_explicit` accessors preserve the on-disk
/// presence so a re-muxer can avoid emitting an element the source omitted.
///
/// A record surfaces for every track (there is no master to gate it on); a
/// track that carried neither element decodes as `codec_delay() == 0`,
/// `seek_pre_roll() == 0`, and [`is_empty`](Self::is_empty) `true`. Surfaced
/// per stream via [`MkvDemuxer::track_codec_timing`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TrackCodecTiming {
    codec_delay_explicit: Option<u64>,
    seek_pre_roll_explicit: Option<u64>,
}

impl TrackCodecTiming {
    /// `CodecDelay` (RFC 9559 §5.1.4.1.25) in nanoseconds, with the spec
    /// default `0` materialised: a track with no explicit element returns `0`.
    /// Use [`codec_delay_explicit`](Self::codec_delay_explicit) when the
    /// on-disk presence matters.
    pub fn codec_delay(&self) -> u64 {
        self.codec_delay_explicit.unwrap_or(0)
    }

    /// `CodecDelay` (RFC 9559 §5.1.4.1.25) as it appeared on disk. `Some(v)`
    /// when the writer emitted the element (including an explicit `0`); `None`
    /// when the writer was silent (the `0` default applies on
    /// [`codec_delay`](Self::codec_delay)).
    pub fn codec_delay_explicit(&self) -> Option<u64> {
        self.codec_delay_explicit
    }

    /// `SeekPreRoll` (RFC 9559 §5.1.4.1.26) in nanoseconds, with the spec
    /// default `0` materialised: a track with no explicit element returns `0`.
    /// Use [`seek_pre_roll_explicit`](Self::seek_pre_roll_explicit) when the
    /// on-disk presence matters.
    pub fn seek_pre_roll(&self) -> u64 {
        self.seek_pre_roll_explicit.unwrap_or(0)
    }

    /// `SeekPreRoll` (RFC 9559 §5.1.4.1.26) as it appeared on disk. `Some(v)`
    /// when the writer emitted the element (including an explicit `0`); `None`
    /// when the writer was silent (the `0` default applies on
    /// [`seek_pre_roll`](Self::seek_pre_roll)).
    pub fn seek_pre_roll_explicit(&self) -> Option<u64> {
        self.seek_pre_roll_explicit
    }

    /// `CodecDelay` as a number of samples at `sample_rate` (nearest) —
    /// the decoded samples at the start of the track that are not to be
    /// presented (the encoder's priming).
    pub fn priming_samples(&self, sample_rate: u32) -> u64 {
        ns_to_samples(self.codec_delay(), sample_rate)
    }

    /// `SeekPreRoll` as a number of samples at `sample_rate` (nearest).
    pub fn seek_pre_roll_samples(&self, sample_rate: u32) -> u64 {
        ns_to_samples(self.seek_pre_roll(), sample_rate)
    }

    /// `true` when this track carried neither element — i.e. both `CodecDelay`
    /// and `SeekPreRoll` were absent on disk. In that state the record carries
    /// no information beyond the materialised `0` defaults; a track that
    /// emitted an explicit `0` for either element is *not* empty.
    pub fn is_empty(&self) -> bool {
        self.codec_delay_explicit.is_none() && self.seek_pre_roll_explicit.is_none()
    }
}

/// A video track's interlacing settings — `FlagInterlaced` (RFC 9559
/// §5.1.4.1.28.1) paired with `FieldOrder` (§5.1.4.1.28.2).
///
/// `FieldOrder` is only meaningful when [`flag`](Self::flag) reports
/// [`FlagInterlaced::Interlaced`]; the spec is explicit ("If FlagInterlaced
/// is not set to 1, this element MUST be ignored", §5.1.4.1.28.2 usage
/// notes), so this struct returns [`Self::field_order`] as `None` for
/// progressive / undetermined tracks even if the file carried a stray
/// `FieldOrder` child. Surfaced per stream via
/// [`MkvDemuxer::video_interlacing`].
///
/// Spec defaults are materialised: a `Video` master with no
/// `FlagInterlaced` child decodes as [`FlagInterlaced::Undetermined`] (the
/// §5.1.4.1.28.1 default value `0`), and an interlaced track with no
/// explicit `FieldOrder` decodes as
/// `Some(FieldOrder::Undetermined)` (the §5.1.4.1.28.2 default `2`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoInterlacing {
    flag: FlagInterlaced,
    field_order_raw: u64,
}

impl VideoInterlacing {
    /// `FlagInterlaced` (RFC 9559 §5.1.4.1.28.1, Table 3) for the track.
    pub fn flag(&self) -> FlagInterlaced {
        self.flag
    }

    /// `FieldOrder` (RFC 9559 §5.1.4.1.28.2, Table 4) — only returned for
    /// tracks marked [`FlagInterlaced::Interlaced`]. Per §5.1.4.1.28.2 the
    /// element MUST be ignored otherwise, so this returns `None` even if a
    /// non-default `FieldOrder` was present on a progressive track.
    pub fn field_order(&self) -> Option<FieldOrder> {
        match self.flag {
            FlagInterlaced::Interlaced => Some(FieldOrder::from_raw(self.field_order_raw)),
            _ => None,
        }
    }
}

/// `FlagInterlaced` (RFC 9559 §5.1.4.1.28.1, Table 3): whether the video
/// track's frames are interlaced.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum FlagInterlaced {
    /// `0` — interlacing status is unknown. Spec default; "SHOULD be
    /// avoided" per Table 3.
    #[default]
    Undetermined,
    /// `1` — interlaced frames.
    Interlaced,
    /// `2` — progressive frames (no interlacing).
    Progressive,
    /// Any other value. The spec only registers `0`/`1`/`2`, so anything
    /// else is malformed — surfaced rather than dropped so callers can log
    /// it.
    Other(u64),
}

impl FlagInterlaced {
    /// Map a raw `FlagInterlaced` integer onto the enum, preserving
    /// unrecognised values via [`FlagInterlaced::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::FLAG_INTERLACED_UNDETERMINED => FlagInterlaced::Undetermined,
            ids::FLAG_INTERLACED_INTERLACED => FlagInterlaced::Interlaced,
            ids::FLAG_INTERLACED_PROGRESSIVE => FlagInterlaced::Progressive,
            other => FlagInterlaced::Other(other),
        }
    }

    /// Inverse of [`FlagInterlaced::from_raw`]: convert the typed enum back
    /// to its on-disk `FlagInterlaced` value (RFC 9559 §5.1.4.1.28.1,
    /// Table 3). [`FlagInterlaced::Other`] round-trips its wrapped value
    /// verbatim. Used by the muxer's `Video > FlagInterlaced` write path.
    pub fn to_raw(self) -> u64 {
        match self {
            FlagInterlaced::Undetermined => ids::FLAG_INTERLACED_UNDETERMINED,
            FlagInterlaced::Interlaced => ids::FLAG_INTERLACED_INTERLACED,
            FlagInterlaced::Progressive => ids::FLAG_INTERLACED_PROGRESSIVE,
            FlagInterlaced::Other(v) => v,
        }
    }
}

/// `FieldOrder` (RFC 9559 §5.1.4.1.28.2, Table 4): the field ordering of an
/// interlaced video track. Only meaningful when paired with
/// [`FlagInterlaced::Interlaced`] — the spec is explicit that the element
/// MUST be ignored otherwise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FieldOrder {
    /// `0` — progressive. Table 4 marks this value as "SHOULD be avoided;
    /// setting FlagInterlaced to 2 is sufficient", but it's still a legal
    /// in-file value so we surface it.
    Progressive,
    /// `1` — top field displayed first, top field stored first.
    Tff,
    /// `2` — field order unknown. Spec default for `FieldOrder` per
    /// §5.1.4.1.28.2 (default `2`).
    Undetermined,
    /// `6` — bottom field displayed first, bottom field stored first.
    Bff,
    /// `9` — top field displayed first, interleaved with the top line of
    /// the top field stored first.
    TffInterleaved,
    /// `14` — bottom field displayed first, interleaved with the top line
    /// of the top field stored first.
    BffInterleaved,
    /// Any other value. Table 4 only registers `0`/`1`/`2`/`6`/`9`/`14`,
    /// so anything else is malformed — surfaced rather than dropped.
    Other(u64),
}

impl FieldOrder {
    /// Map a raw `FieldOrder` integer onto the enum, preserving
    /// unrecognised values via [`FieldOrder::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::FIELD_ORDER_PROGRESSIVE => FieldOrder::Progressive,
            ids::FIELD_ORDER_TFF => FieldOrder::Tff,
            ids::FIELD_ORDER_UNDETERMINED => FieldOrder::Undetermined,
            ids::FIELD_ORDER_BFF => FieldOrder::Bff,
            ids::FIELD_ORDER_TFF_INTERLEAVED => FieldOrder::TffInterleaved,
            ids::FIELD_ORDER_BFF_INTERLEAVED => FieldOrder::BffInterleaved,
            other => FieldOrder::Other(other),
        }
    }

    /// Inverse of [`FieldOrder::from_raw`]: convert the typed enum back to
    /// its on-disk `FieldOrder` value (RFC 9559 §5.1.4.1.28.2, Table 4).
    /// [`FieldOrder::Other`] round-trips its wrapped value verbatim. Used
    /// by the muxer's `Video > FieldOrder` write path.
    pub fn to_raw(self) -> u64 {
        match self {
            FieldOrder::Progressive => ids::FIELD_ORDER_PROGRESSIVE,
            FieldOrder::Tff => ids::FIELD_ORDER_TFF,
            FieldOrder::Undetermined => ids::FIELD_ORDER_UNDETERMINED,
            FieldOrder::Bff => ids::FIELD_ORDER_BFF,
            FieldOrder::TffInterleaved => ids::FIELD_ORDER_TFF_INTERLEAVED,
            FieldOrder::BffInterleaved => ids::FIELD_ORDER_BFF_INTERLEAVED,
            FieldOrder::Other(v) => v,
        }
    }
}

/// One `DocTypeExtension` (RFC 8794 §11.2.9) declared in the EBML header — an
/// extra (name, version) tuple that adds Elements to the file's main
/// `DocType` + `DocTypeVersion`. Surfaced verbatim through
/// [`MkvDemuxer::ebml_header`] so a consumer can decide whether it understands
/// an extension before relying on its elements; the container itself does not
/// act on extensions.
///
/// Both fields are mandatory in a well-formed extension: the [`name`] is the
/// per-header-unique lookup key (§11.2.10) and the [`version`] selects which
/// element set the extension carries (§11.2.11, range "not 0"). A malformed
/// extension missing either child is dropped at parse time rather than
/// surfaced with a sentinel.
///
/// [`name`]: DocTypeExtension::name
/// [`version`]: DocTypeExtension::version
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DocTypeExtension {
    /// `DocTypeExtensionName` (RFC 8794 §11.2.10): the name distinguishing
    /// this extension from others of the same `DocType` + `DocTypeVersion`.
    /// MUST be unique within the EBML header; never empty.
    pub name: String,
    /// `DocTypeExtensionVersion` (RFC 8794 §11.2.11): the extension version.
    /// Range "not 0"; different versions of the same tuple MAY carry
    /// completely different element sets.
    pub version: u64,
}

/// The parsed EBML header (RFC 8794 §11.2) of a Matroska / WebM file —
/// surfaced through [`MkvDemuxer::ebml_header`]. The demuxer validates the
/// header at open time (rejecting an unsupported `DocType`) but otherwise
/// only needs `DocType` to route the file; this record preserves the rest of
/// the header for inspection and faithful re-mux.
///
/// `DocTypeVersion` / `DocTypeReadVersion` carry the RFC 8794 spec default `1`
/// when the on-disk element was absent — a reader compares
/// `doc_type_read_version` against the maximum version it understands to
/// decide whether the file is safe to read. The [`doc_type_extensions`] list
/// holds every well-formed `DocTypeExtension` master in document order (empty
/// for the common file that declares none).
///
/// [`doc_type_extensions`]: EbmlHeader::doc_type_extensions
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct EbmlHeader {
    /// `EBMLVersion` (RFC 8794 §11.2.2): the version of EBML used to create the
    /// file. Spec default `1` materialised when absent.
    pub ebml_version: u64,
    /// `EBMLReadVersion` (RFC 8794 §11.2.3): the minimum EBML version a reader
    /// must support to read the file. Spec default `1` materialised when
    /// absent.
    pub ebml_read_version: u64,
    /// `EBMLMaxIDLength` (RFC 8794 §11.2.4): the maximum length in octets of
    /// the Element IDs in the EBML body. Spec default `4` materialised when
    /// absent.
    pub ebml_max_id_length: u64,
    /// `EBMLMaxSizeLength` (RFC 8794 §11.2.5): the maximum length in octets of
    /// the Element Data Size VINTs in the EBML body. Spec default `8`
    /// materialised when absent.
    pub ebml_max_size_length: u64,
    /// `DocType` (RFC 8794 §11.2.7): the document type — `"matroska"` or
    /// `"webm"` (the open path rejects anything else).
    pub doc_type: String,
    /// `DocTypeVersion` (RFC 8794 §11.2.8): the version of `DocType` the file
    /// was written against. Spec default `1` materialised when absent.
    pub doc_type_version: u64,
    /// `DocTypeReadVersion` (RFC 8794 §11.2.6): the minimum `DocTypeVersion` a
    /// reader must support to read the file. Spec default `1` materialised
    /// when absent.
    pub doc_type_read_version: u64,
    /// Every well-formed `DocTypeExtension` (RFC 8794 §11.2.9) in document
    /// order — empty for the common file that declares none.
    pub doc_type_extensions: Vec<DocTypeExtension>,
}

/// `StereoMode` (RFC 9559 §5.1.4.1.28.3, Table 5): the single-track
/// stereo-3D packing used by the video track's frames. The multi-track
/// alternative is `TrackOperation > TrackCombinePlanes` (§5.1.4.1.30.1,
/// surfaced via [`MkvDemuxer::track_operation`]).
///
/// Surfaced per stream via [`MkvDemuxer::video_stereo_mode`].
///
/// Spec default `0` (mono) is materialised on the typed surface — a `Video`
/// master with no explicit `StereoMode` decodes as [`StereoMode::Mono`].
/// §27.7 leaves the StereoMode registry open for future additions, so any
/// value outside the §5.1.4.1.28.3 Table 5 set passes through the
/// [`StereoMode::Other`] variant rather than being dropped.
///
/// The naming convention "*RightFirst*" / "*LeftFirst*" matches the spec's
/// "right eye is first" / "left eye is first" parenthetical phrasings.
/// Per §18.10 odd values of StereoMode mean the left eye comes first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum StereoMode {
    /// `0` — mono (no stereo packing). Spec default.
    #[default]
    Mono,
    /// `1` — side by side, left eye first.
    SideBySideLeftFirst,
    /// `2` — top-bottom, right eye first.
    TopBottomRightFirst,
    /// `3` — top-bottom, left eye first.
    TopBottomLeftFirst,
    /// `4` — checkerboard, right eye first.
    CheckboardRightFirst,
    /// `5` — checkerboard, left eye first.
    CheckboardLeftFirst,
    /// `6` — row interleaved, right eye first.
    RowInterleavedRightFirst,
    /// `7` — row interleaved, left eye first.
    RowInterleavedLeftFirst,
    /// `8` — column interleaved, right eye first.
    ColumnInterleavedRightFirst,
    /// `9` — column interleaved, left eye first.
    ColumnInterleavedLeftFirst,
    /// `10` — anaglyph (cyan / red).
    AnaglyphCyanRed,
    /// `11` — side by side, right eye first.
    SideBySideRightFirst,
    /// `12` — anaglyph (green / magenta).
    AnaglyphGreenMagenta,
    /// `13` — both eyes laced in one Block, left eye first.
    BothEyesLacedLeftFirst,
    /// `14` — both eyes laced in one Block, right eye first.
    BothEyesLacedRightFirst,
    /// Any value not registered in §5.1.4.1.28.3 Table 5. §27.7 leaves the
    /// registry open for future additions; surfaced rather than dropped so
    /// callers can log it.
    Other(u64),
}

impl StereoMode {
    /// Map a raw `StereoMode` integer onto the enum, preserving values
    /// outside §5.1.4.1.28.3 Table 5 via [`StereoMode::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::STEREO_MODE_MONO => StereoMode::Mono,
            ids::STEREO_MODE_SIDE_BY_SIDE_LEFT_FIRST => StereoMode::SideBySideLeftFirst,
            ids::STEREO_MODE_TOP_BOTTOM_RIGHT_FIRST => StereoMode::TopBottomRightFirst,
            ids::STEREO_MODE_TOP_BOTTOM_LEFT_FIRST => StereoMode::TopBottomLeftFirst,
            ids::STEREO_MODE_CHECKBOARD_RIGHT_FIRST => StereoMode::CheckboardRightFirst,
            ids::STEREO_MODE_CHECKBOARD_LEFT_FIRST => StereoMode::CheckboardLeftFirst,
            ids::STEREO_MODE_ROW_INTERLEAVED_RIGHT_FIRST => StereoMode::RowInterleavedRightFirst,
            ids::STEREO_MODE_ROW_INTERLEAVED_LEFT_FIRST => StereoMode::RowInterleavedLeftFirst,
            ids::STEREO_MODE_COLUMN_INTERLEAVED_RIGHT_FIRST => {
                StereoMode::ColumnInterleavedRightFirst
            }
            ids::STEREO_MODE_COLUMN_INTERLEAVED_LEFT_FIRST => {
                StereoMode::ColumnInterleavedLeftFirst
            }
            ids::STEREO_MODE_ANAGLYPH_CYAN_RED => StereoMode::AnaglyphCyanRed,
            ids::STEREO_MODE_SIDE_BY_SIDE_RIGHT_FIRST => StereoMode::SideBySideRightFirst,
            ids::STEREO_MODE_ANAGLYPH_GREEN_MAGENTA => StereoMode::AnaglyphGreenMagenta,
            ids::STEREO_MODE_BOTH_EYES_LACED_LEFT_FIRST => StereoMode::BothEyesLacedLeftFirst,
            ids::STEREO_MODE_BOTH_EYES_LACED_RIGHT_FIRST => StereoMode::BothEyesLacedRightFirst,
            other => StereoMode::Other(other),
        }
    }

    /// `true` when this StereoMode is anything other than [`StereoMode::Mono`].
    /// A convenience for callers that only need a yes/no "is this track 3D?"
    /// answer without matching on the specific packing.
    pub fn is_stereo(&self) -> bool {
        !matches!(self, StereoMode::Mono)
    }

    /// Inverse of [`StereoMode::from_raw`]: convert the typed enum back to its
    /// on-disk `StereoMode` value (RFC 9559 §5.1.4.1.28.3, Table 5).
    /// [`StereoMode::Other`] round-trips its wrapped value verbatim. Used by
    /// the muxer's `Video > StereoMode` write path.
    pub fn to_raw(self) -> u64 {
        match self {
            StereoMode::Mono => ids::STEREO_MODE_MONO,
            StereoMode::SideBySideLeftFirst => ids::STEREO_MODE_SIDE_BY_SIDE_LEFT_FIRST,
            StereoMode::TopBottomRightFirst => ids::STEREO_MODE_TOP_BOTTOM_RIGHT_FIRST,
            StereoMode::TopBottomLeftFirst => ids::STEREO_MODE_TOP_BOTTOM_LEFT_FIRST,
            StereoMode::CheckboardRightFirst => ids::STEREO_MODE_CHECKBOARD_RIGHT_FIRST,
            StereoMode::CheckboardLeftFirst => ids::STEREO_MODE_CHECKBOARD_LEFT_FIRST,
            StereoMode::RowInterleavedRightFirst => ids::STEREO_MODE_ROW_INTERLEAVED_RIGHT_FIRST,
            StereoMode::RowInterleavedLeftFirst => ids::STEREO_MODE_ROW_INTERLEAVED_LEFT_FIRST,
            StereoMode::ColumnInterleavedRightFirst => {
                ids::STEREO_MODE_COLUMN_INTERLEAVED_RIGHT_FIRST
            }
            StereoMode::ColumnInterleavedLeftFirst => {
                ids::STEREO_MODE_COLUMN_INTERLEAVED_LEFT_FIRST
            }
            StereoMode::AnaglyphCyanRed => ids::STEREO_MODE_ANAGLYPH_CYAN_RED,
            StereoMode::SideBySideRightFirst => ids::STEREO_MODE_SIDE_BY_SIDE_RIGHT_FIRST,
            StereoMode::AnaglyphGreenMagenta => ids::STEREO_MODE_ANAGLYPH_GREEN_MAGENTA,
            StereoMode::BothEyesLacedLeftFirst => ids::STEREO_MODE_BOTH_EYES_LACED_LEFT_FIRST,
            StereoMode::BothEyesLacedRightFirst => ids::STEREO_MODE_BOTH_EYES_LACED_RIGHT_FIRST,
            StereoMode::Other(v) => v,
        }
    }
}

/// `OldStereoMode` (RFC 9559 §5.1.4.1.28.5, Table 7): the legacy, "bogus"
/// stereo-3D mode value that \[libmatroska\] prior to 0.9.0 wrote at the wrong
/// Element ID (`0x53B9`) with an incompatible value space. §18.10 records the
/// bug; the spec marks the element `maxver: 2` and says a Writer MUST NOT use
/// it, but a Reader MAY support legacy files by reading it.
///
/// Surfaced per stream via [`MkvDemuxer::video_old_stereo_mode`], kept
/// **separate** from the modern [`StereoMode`] surface because the two value
/// spaces are not interchangeable: Table 7 enumerates only `0` (mono), `1`
/// (right eye), `2` (left eye), `3` (both eyes), and "they are not compatible
/// with the StereoMode values found in Matroska v3 and above" (§18.10). A
/// caller that finds a `Some(OldStereoMode)` and a `Some(StereoMode::Mono)`
/// on the same track should trust the old value only when the file is a
/// Matroska v2 / libmatroska-bug artifact.
///
/// Unlike [`StereoMode`], absence is **not** materialised as a default — the
/// accessor returns `None` when the legacy element wasn't on disk, since a
/// modern file legitimately has no `OldStereoMode` at all. Values outside
/// Table 7 pass through [`OldStereoMode::Other`] rather than being dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OldStereoMode {
    /// `0` — mono (no stereo packing).
    Mono,
    /// `1` — right eye.
    RightEye,
    /// `2` — left eye.
    LeftEye,
    /// `3` — both eyes (laced in one Block).
    BothEyes,
    /// Any value not in §5.1.4.1.28.5 Table 7. Surfaced rather than dropped so
    /// callers debugging a malformed legacy file can still see the writer's
    /// intent.
    Other(u64),
}

impl OldStereoMode {
    /// Map a raw `OldStereoMode` integer onto the enum, preserving values
    /// outside §5.1.4.1.28.5 Table 7 via [`OldStereoMode::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::OLD_STEREO_MODE_MONO => OldStereoMode::Mono,
            ids::OLD_STEREO_MODE_RIGHT_EYE => OldStereoMode::RightEye,
            ids::OLD_STEREO_MODE_LEFT_EYE => OldStereoMode::LeftEye,
            ids::OLD_STEREO_MODE_BOTH_EYES => OldStereoMode::BothEyes,
            other => OldStereoMode::Other(other),
        }
    }

    /// `true` when this OldStereoMode is anything other than
    /// [`OldStereoMode::Mono`].
    pub fn is_stereo(&self) -> bool {
        !matches!(self, OldStereoMode::Mono)
    }

    /// Inverse of [`OldStereoMode::from_raw`]: convert the typed enum back to
    /// its on-disk `OldStereoMode` value (RFC 9559 §5.1.4.1.28.5, Table 7).
    /// [`OldStereoMode::Other`] round-trips its wrapped value verbatim. Used by
    /// the muxer's legacy `Video > OldStereoMode` write path.
    pub fn to_raw(self) -> u64 {
        match self {
            OldStereoMode::Mono => ids::OLD_STEREO_MODE_MONO,
            OldStereoMode::RightEye => ids::OLD_STEREO_MODE_RIGHT_EYE,
            OldStereoMode::LeftEye => ids::OLD_STEREO_MODE_LEFT_EYE,
            OldStereoMode::BothEyes => ids::OLD_STEREO_MODE_BOTH_EYES,
            OldStereoMode::Other(v) => v,
        }
    }
}

/// `ProjectionType` (RFC 9559 §5.1.4.1.28.42, Table 18): the projection used
/// to render the video track's frames. `Rectangular` is the default and
/// covers ordinary flat video; the other three values describe spherical /
/// VR-video projections that pair with the [`Projection::private`] payload
/// (which mirrors the corresponding ISOBMFF box, §5.1.4.1.28.43).
///
/// §27.15 leaves the "Matroska Projection Types" registry open for future
/// additions, so any value outside Table 18 passes through the
/// [`ProjectionType::Other`] variant rather than being dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ProjectionType {
    /// `0` — rectangular (flat) projection. Spec default; per §5.1.4.1.28.43
    /// `ProjectionPrivate` MUST NOT be present when this type is in effect.
    #[default]
    Rectangular,
    /// `1` — equirectangular spherical projection. `ProjectionPrivate` MUST
    /// be present and mirrors the ISOBMFF "equi" box body.
    Equirectangular,
    /// `2` — cubemap projection. `ProjectionPrivate` MUST be present and
    /// mirrors the ISOBMFF "cbmp" box body.
    Cubemap,
    /// `3` — mesh projection. `ProjectionPrivate` MUST be present and
    /// mirrors the ISOBMFF "mshp" box body.
    Mesh,
    /// Any value not registered in §5.1.4.1.28.42 Table 18. §27.15 leaves
    /// the registry open for future additions; surfaced rather than dropped
    /// so callers can log it.
    Other(u64),
}

impl ProjectionType {
    /// Map a raw `ProjectionType` integer onto the enum, preserving values
    /// outside §5.1.4.1.28.42 Table 18 via [`ProjectionType::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::PROJECTION_TYPE_RECTANGULAR => ProjectionType::Rectangular,
            ids::PROJECTION_TYPE_EQUIRECTANGULAR => ProjectionType::Equirectangular,
            ids::PROJECTION_TYPE_CUBEMAP => ProjectionType::Cubemap,
            ids::PROJECTION_TYPE_MESH => ProjectionType::Mesh,
            other => ProjectionType::Other(other),
        }
    }

    /// `true` for any projection that isn't ordinary flat rectangular video.
    /// Convenience for callers that only need a yes/no "is this a spherical
    /// / VR track?" answer without matching on the specific projection.
    pub fn is_spherical(&self) -> bool {
        !matches!(self, ProjectionType::Rectangular)
    }

    /// Inverse of [`ProjectionType::from_raw`]: convert the typed enum back to
    /// its on-disk `ProjectionType` value (RFC 9559 §5.1.4.1.28.42, Table 18).
    /// [`ProjectionType::Other`] round-trips its wrapped value verbatim. Used
    /// by the muxer's `Video > Projection` write path.
    pub fn to_raw(self) -> u64 {
        match self {
            ProjectionType::Rectangular => ids::PROJECTION_TYPE_RECTANGULAR,
            ProjectionType::Equirectangular => ids::PROJECTION_TYPE_EQUIRECTANGULAR,
            ProjectionType::Cubemap => ids::PROJECTION_TYPE_CUBEMAP,
            ProjectionType::Mesh => ids::PROJECTION_TYPE_MESH,
            ProjectionType::Other(v) => v,
        }
    }
}

/// A video track's `Projection` master (RFC 9559 §5.1.4.1.28.41 plus the
/// `ProjectionType` / `ProjectionPrivate` / `ProjectionPose{Yaw,Pitch,Roll}`
/// sub-elements §5.1.4.1.28.42..46).
///
/// Surfaced per stream via [`MkvDemuxer::video_projection`]. The pose triple
/// is in degrees; per §5.1.4.1.28.44..46 the yaw/roll are in [-180, 180] and
/// the pitch is in [-90, 90], and all three default to `0.0`. The
/// `private` payload is the verbatim ISOBMFF box body that pairs with the
/// projection type (`equi` / `cbmp` / `mshp`); the demuxer never parses or
/// validates it — that's a renderer concern. `private` is `None` when the
/// `ProjectionPrivate` element is absent (which is the only legal state when
/// `projection_type == Rectangular`, per the §5.1.4.1.28.43 "MUST NOT be
/// present" clause).
///
/// Spec defaults are materialised on the typed surface so an empty
/// `Projection` master (one with only the mandatory `ProjectionType` =
/// `Rectangular` plus pose-zero defaults) decodes as a fully-typed identity
/// projection. The §5.1.4.1.28.46 worked example
/// `<Projection><ProjectionPoseRoll>90</ProjectionPoseRoll></Projection>`
/// — used to signal a 90° counter-clockwise rotation — round-trips through
/// the typed surface with `projection_type == Rectangular`, `pose_roll ==
/// 90.0`, and the other pose components at their zero defaults.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Projection {
    projection_type: ProjectionType,
    private: Option<Vec<u8>>,
    pose_yaw: f64,
    pose_pitch: f64,
    pose_roll: f64,
}

impl Projection {
    /// `ProjectionType` (RFC 9559 §5.1.4.1.28.42) — the projection used for
    /// the track. Spec default `0` ([`ProjectionType::Rectangular`]) is
    /// materialised when the file's `Projection` master carried no explicit
    /// `ProjectionType` child.
    pub fn projection_type(&self) -> ProjectionType {
        self.projection_type
    }

    /// `ProjectionPrivate` (RFC 9559 §5.1.4.1.28.43): the verbatim ISOBMFF
    /// box body (without size/FourCC framing but with the FullBox version
    /// and flag fields) that pairs with [`Projection::projection_type`].
    /// `None` when the element is absent — the only legal state when the
    /// projection type is `Rectangular` (the spec MUSTs it out for that
    /// case). Returned by reference so callers don't copy multi-kilobyte
    /// mesh-box payloads they only want to read.
    pub fn private(&self) -> Option<&[u8]> {
        self.private.as_deref()
    }

    /// `ProjectionPoseYaw` (RFC 9559 §5.1.4.1.28.44): clockwise rotation
    /// around the up vector, in degrees. Spec range `[-180.0, 180.0]`,
    /// default `0.0`. Applied before pitch and roll.
    pub fn pose_yaw(&self) -> f64 {
        self.pose_yaw
    }

    /// `ProjectionPosePitch` (RFC 9559 §5.1.4.1.28.45): counter-clockwise
    /// rotation around the right vector, in degrees. Spec range
    /// `[-90.0, 90.0]`, default `0.0`. Applied after yaw and before roll.
    pub fn pose_pitch(&self) -> f64 {
        self.pose_pitch
    }

    /// `ProjectionPoseRoll` (RFC 9559 §5.1.4.1.28.46): counter-clockwise
    /// rotation around the forward vector, in degrees. Spec range
    /// `[-180.0, 180.0]`, default `0.0`. Applied after both yaw and pitch.
    /// Used by the §5.1.4.1.28.46 worked example (`90` ⇒ "present with a
    /// 90-degree counter-clockwise rotation").
    pub fn pose_roll(&self) -> f64 {
        self.pose_roll
    }

    /// `true` when any pose component is non-zero (i.e. the projection
    /// includes a rotation). Convenience for callers that only need a
    /// yes/no "does this track want to be rotated?" answer.
    pub fn is_rotated(&self) -> bool {
        self.pose_yaw != 0.0 || self.pose_pitch != 0.0 || self.pose_roll != 0.0
    }
}

/// `AlphaMode` (RFC 9559 §5.1.4.1.28.4, Table 6): whether the track carries
/// out-of-band alpha-channel data inside `BlockAdditional` elements with
/// `BlockAddID=1`. Surfaced per stream via [`MkvDemuxer::video_alpha_mode`].
///
/// The spec only enumerates two values (`0` none, `1` present); values
/// outside the registered set are forwarded via [`AlphaMode::Other`] —
/// §27.8 leaves the "Matroska Alpha Modes" registry open for future
/// additions. The §5.1.4.1.28.4 default `0` is materialised on the typed
/// surface so an empty `Video` master decodes as `Some(AlphaMode::None)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum AlphaMode {
    /// `0` — no alpha-channel data. Spec default; either the
    /// `BlockAdditional` element with `BlockAddID=1` is absent, or it
    /// SHOULD NOT be treated as alpha data (§5.1.4.1.28.4 Table 6).
    #[default]
    None,
    /// `1` — the `BlockAdditional` element with `BlockAddID=1` carries
    /// alpha-channel data, decoded as the codec mapping for `CodecID`
    /// requires. The WebM alpha-channel extension uses this with
    /// `BlockAddID=1` carrying a parallel VP8/VP9 frame's alpha plane.
    Present,
    /// Any other value — preserved for forward-compatibility with the
    /// "Matroska Alpha Modes" registry (§27.8). The spec also notes that
    /// values other than `0` and `1` "SHOULD NOT be used, as the behavior
    /// of known implementations is different".
    Other(u64),
}

impl AlphaMode {
    /// Map a raw `AlphaMode` integer onto the enum, preserving unrecognised
    /// values via [`AlphaMode::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::ALPHA_MODE_NONE => AlphaMode::None,
            ids::ALPHA_MODE_PRESENT => AlphaMode::Present,
            other => AlphaMode::Other(other),
        }
    }

    /// `true` when the track is signalling alpha-channel data (i.e. the
    /// value is exactly [`AlphaMode::Present`]). Convenience for callers
    /// that want the headline yes/no answer; values outside the registered
    /// set are treated as "no" because the spec leaves their semantics
    /// implementation-defined.
    pub fn has_alpha(&self) -> bool {
        matches!(self, AlphaMode::Present)
    }

    /// Inverse of [`AlphaMode::from_raw`]: convert the typed enum back to its
    /// on-disk `AlphaMode` value (RFC 9559 §5.1.4.1.28.4, Table 6).
    /// [`AlphaMode::Other`] round-trips its wrapped value verbatim. Used by
    /// the muxer's `Video > AlphaMode` write path.
    pub fn to_raw(self) -> u64 {
        match self {
            AlphaMode::None => ids::ALPHA_MODE_NONE,
            AlphaMode::Present => ids::ALPHA_MODE_PRESENT,
            AlphaMode::Other(v) => v,
        }
    }
}

/// `UncompressedFourCC` (RFC 9559 §5.1.4.1.28.15): the 4-byte FourCC that
/// identifies the uncompressed pixel layout used by the track. The spec
/// makes the element mandatory only when `CodecID = "V_UNCOMPRESSED"`
/// (§5.1.4.1.28.15 Table 11) and explicitly notes that there is "neither a
/// definitive list of FourCC values nor an official registry" — so we
/// surface the raw bytes plus a UTF-8 lossy 4-character preview and let the
/// caller compare against whichever FourCC set they care about.
///
/// The spec also pins the on-disk byte length to exactly 4 (the EBML
/// schema's `length:` field). A non-4-byte payload is preserved verbatim
/// so a caller debugging a malformed file can still see what the writer
/// emitted; the [`Self::fourcc`] and [`Self::as_str`] accessors return
/// `None` whenever [`Self::as_bytes`] isn't exactly 4 bytes long.
///
/// Surfaced per stream via [`MkvDemuxer::video_uncompressed_fourcc`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UncompressedFourCC {
    bytes: Vec<u8>,
}

impl UncompressedFourCC {
    /// The raw on-disk bytes verbatim. For a well-formed file the length is
    /// exactly 4; for malformed input the original payload length is
    /// preserved so callers can log the deviation.
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The four-byte FourCC as a `[u8; 4]`, or `None` when the on-disk
    /// payload wasn't exactly 4 bytes long. Convenience for callers that
    /// want to match against canonical `*b"YUY2"`-style byte patterns.
    pub fn fourcc(&self) -> Option<[u8; 4]> {
        if self.bytes.len() == 4 {
            Some([self.bytes[0], self.bytes[1], self.bytes[2], self.bytes[3]])
        } else {
            None
        }
    }

    /// The four-byte FourCC as a UTF-8 lossy string preview. Returns `None`
    /// when the on-disk payload wasn't exactly 4 bytes long. The lossy
    /// conversion replaces any byte that isn't valid ASCII / UTF-8 with the
    /// Unicode replacement character — a FourCC of `b"YUY2"` becomes
    /// `"YUY2"`; an exotic 4-byte payload still returns a non-empty string.
    pub fn as_str(&self) -> Option<String> {
        if self.bytes.len() == 4 {
            Some(String::from_utf8_lossy(&self.bytes).into_owned())
        } else {
            None
        }
    }
}

/// A video track's display-geometry quartet — the `PixelCrop*` window plus
/// `DisplayWidth` / `DisplayHeight` / `DisplayUnit` (RFC 9559
/// §5.1.4.1.28.8..§5.1.4.1.28.14).
///
/// `PixelCrop{Top,Bottom,Left,Right}` carve a visible rectangle out of the
/// encoded `PixelWidth` × `PixelHeight` buffer; per §5.1.4.1.28.8..11 they
/// default to `0` and represent "pixel rows / columns the player SHOULD hide
/// from the user". `DisplayWidth` / `DisplayHeight` describe the rendered
/// frame size, in units selected by `DisplayUnit` (Table 10:
/// `0` pixels / `1` cm / `2` in / `3` display-aspect-ratio / `4` unknown).
///
/// Derived defaults for `DisplayWidth` / `DisplayHeight` are materialised on
/// the typed surface as `Option<u64>`: per §5.1.4.1.28.12 / .13 a missing
/// element defaults to `PixelWidth - PixelCropLeft - PixelCropRight` (and
/// the analogous height) *only when DisplayUnit is `0` (pixels)*. For any
/// other DisplayUnit there is no default; the accessor returns `None`.
/// Surfaced per stream via [`MkvDemuxer::video_geometry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoGeometry {
    pixel_crop_top: u64,
    pixel_crop_bottom: u64,
    pixel_crop_left: u64,
    pixel_crop_right: u64,
    display_width: Option<u64>,
    display_height: Option<u64>,
    display_unit: DisplayUnit,
    display_width_explicit: Option<u64>,
    display_height_explicit: Option<u64>,
}

impl VideoGeometry {
    /// `DisplayWidth` as the file states it: `None` when the element is
    /// absent (where [`display_width`](Self::display_width) derives the
    /// value from `PixelWidth` and the crop).
    pub fn display_width_explicit(&self) -> Option<u64> {
        self.display_width_explicit
    }

    /// `DisplayHeight` as the file states it — see
    /// [`display_width_explicit`](Self::display_width_explicit).
    pub fn display_height_explicit(&self) -> Option<u64> {
        self.display_height_explicit
    }

    /// `true` when the track states no crop, no display size and the
    /// default unit: nothing a writer has to store.
    pub fn is_default(&self) -> bool {
        self.pixel_crop_top == 0
            && self.pixel_crop_bottom == 0
            && self.pixel_crop_left == 0
            && self.pixel_crop_right == 0
            && self.display_width_explicit.is_none()
            && self.display_height_explicit.is_none()
            && self.display_unit == DisplayUnit::Pixels
    }

    /// `PixelCropTop` (RFC 9559 §5.1.4.1.28.9): number of pixel rows to hide
    /// at the top of the encoded image. Default `0`.
    pub fn pixel_crop_top(&self) -> u64 {
        self.pixel_crop_top
    }

    /// `PixelCropBottom` (RFC 9559 §5.1.4.1.28.8): number of pixel rows to
    /// hide at the bottom of the encoded image. Default `0`.
    pub fn pixel_crop_bottom(&self) -> u64 {
        self.pixel_crop_bottom
    }

    /// `PixelCropLeft` (RFC 9559 §5.1.4.1.28.10): number of pixel columns to
    /// hide on the left side of the encoded image. Default `0`.
    pub fn pixel_crop_left(&self) -> u64 {
        self.pixel_crop_left
    }

    /// `PixelCropRight` (RFC 9559 §5.1.4.1.28.11): number of pixel columns to
    /// hide on the right side of the encoded image. Default `0`.
    pub fn pixel_crop_right(&self) -> u64 {
        self.pixel_crop_right
    }

    /// `DisplayWidth` (RFC 9559 §5.1.4.1.28.12): width of the frame to
    /// display, in [`DisplayUnit`] units, applied to the already-cropped
    /// image.
    ///
    /// Returns the explicit `DisplayWidth` element when present (the spec
    /// ranges it as "not 0"). When the element is absent, the spec default
    /// applies only when `DisplayUnit == 0` (pixels): the value derived from
    /// `PixelWidth - PixelCropLeft - PixelCropRight`. For any other
    /// [`DisplayUnit`] the spec note "there is no default value" applies
    /// and this returns `None`. Also returns `None` when the derivation
    /// would underflow (malformed file).
    pub fn display_width(&self) -> Option<u64> {
        self.display_width
    }

    /// `DisplayHeight` (RFC 9559 §5.1.4.1.28.13): height of the frame to
    /// display, in [`DisplayUnit`] units, applied to the already-cropped
    /// image. See [`Self::display_width`] for the default-derivation rules.
    pub fn display_height(&self) -> Option<u64> {
        self.display_height
    }

    /// `DisplayUnit` (RFC 9559 §5.1.4.1.28.14, Table 10): how
    /// [`Self::display_width`] / [`Self::display_height`] are to be
    /// interpreted. Default `0` (pixels).
    pub fn display_unit(&self) -> DisplayUnit {
        self.display_unit
    }
}

/// `DisplayUnit` (RFC 9559 §5.1.4.1.28.14, Table 10): the interpretation of
/// the `DisplayWidth` / `DisplayHeight` pair. The spec also reserves the
/// "Matroska Display Units" registry (§27.9) for additional values; any value
/// outside the registered set surfaces via [`DisplayUnit::Other`] rather than
/// being dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum DisplayUnit {
    /// `0` — display dimensions are in pixels. Spec default.
    #[default]
    Pixels,
    /// `1` — display dimensions are in centimeters.
    Centimeters,
    /// `2` — display dimensions are in inches.
    Inches,
    /// `3` — display dimensions encode a display aspect ratio (DAR) rather
    /// than a physical size.
    DisplayAspectRatio,
    /// `4` — display dimensions' unit is unknown.
    Unknown,
    /// Any other value — preserved for forward-compatibility with the
    /// "Matroska Display Units" registry (§27.9).
    Other(u64),
}

impl DisplayUnit {
    /// Map a raw `DisplayUnit` integer onto the enum, preserving
    /// unrecognised values via [`DisplayUnit::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::DISPLAY_UNIT_PIXELS => DisplayUnit::Pixels,
            ids::DISPLAY_UNIT_CENTIMETERS => DisplayUnit::Centimeters,
            ids::DISPLAY_UNIT_INCHES => DisplayUnit::Inches,
            ids::DISPLAY_UNIT_DAR => DisplayUnit::DisplayAspectRatio,
            ids::DISPLAY_UNIT_UNKNOWN => DisplayUnit::Unknown,
            other => DisplayUnit::Other(other),
        }
    }

    /// Inverse of [`DisplayUnit::from_raw`]: return the raw integer this
    /// variant maps to. Used by the muxer to write `DisplayUnit` (RFC 9559
    /// §5.1.4.1.28.14, Table 10) verbatim, including the [`DisplayUnit::Other`]
    /// forward-compat variant for values registered after RFC 9559 in the
    /// "Matroska Display Units" registry (§27.9).
    pub fn to_raw(self) -> u64 {
        match self {
            DisplayUnit::Pixels => ids::DISPLAY_UNIT_PIXELS,
            DisplayUnit::Centimeters => ids::DISPLAY_UNIT_CENTIMETERS,
            DisplayUnit::Inches => ids::DISPLAY_UNIT_INCHES,
            DisplayUnit::DisplayAspectRatio => ids::DISPLAY_UNIT_DAR,
            DisplayUnit::Unknown => ids::DISPLAY_UNIT_UNKNOWN,
            DisplayUnit::Other(v) => v,
        }
    }
}

/// A video track's `Colour` master (RFC 9559 §5.1.4.1.28.16): the
/// chroma / range / transfer / primaries description plus the SMPTE
/// ST 2086 / CTA-861.3 HDR mastering metadata. Surfaced per stream via
/// [`MkvDemuxer::video_colour`].
///
/// Spec defaults are materialised on the typed surface:
/// `MatrixCoefficients` (§5.1.4.1.28.17), `TransferCharacteristics`
/// (§5.1.4.1.28.26) and `Primaries` (§5.1.4.1.28.27) each default to `2`
/// (*unspecified*); `Range` (§5.1.4.1.28.25), `ChromaSitingHorz`
/// (§5.1.4.1.28.23) and `ChromaSitingVert` (§5.1.4.1.28.24) each default to
/// `0` (*unspecified*); `BitsPerChannel` (§5.1.4.1.28.18) defaults to `0`
/// (*unspecified*). Elements without a spec default (`Chroma{Subsampling,
/// Cb}Subsampling{Horz,Vert}`, `MaxCLL`, `MaxFALL`) surface as `None` when
/// absent. The `MasteringMetadata` master (§5.1.4.1.28.30) is `Some` only
/// when the file actually carried it.
///
/// Forward-compat: values outside each table's registered set surface via
/// the enum's `Other(u64)` variant rather than being dropped, since RFC
/// 9559 §27 reserves additional values can be added in future revisions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoColour {
    matrix_coefficients: MatrixCoefficients,
    bits_per_channel: u64,
    chroma_subsampling_horz: Option<u64>,
    chroma_subsampling_vert: Option<u64>,
    cb_subsampling_horz: Option<u64>,
    cb_subsampling_vert: Option<u64>,
    chroma_siting_horz: ChromaSitingHorz,
    chroma_siting_vert: ChromaSitingVert,
    range: ColourRange,
    transfer_characteristics: TransferCharacteristics,
    primaries: Primaries,
    max_cll: Option<u64>,
    max_fall: Option<u64>,
    mastering_metadata: Option<MasteringMetadata>,
}

impl VideoColour {
    /// `MatrixCoefficients` (RFC 9559 §5.1.4.1.28.17, Table 12) — the matrix
    /// used to derive luma/chroma from RGB primaries. Default `2`
    /// (*unspecified*).
    pub fn matrix_coefficients(&self) -> MatrixCoefficients {
        self.matrix_coefficients
    }

    /// `BitsPerChannel` (RFC 9559 §5.1.4.1.28.18). `0` = unspecified
    /// (spec default).
    pub fn bits_per_channel(&self) -> u64 {
        self.bits_per_channel
    }

    /// `ChromaSubsamplingHorz` (RFC 9559 §5.1.4.1.28.19): horizontal
    /// chroma subsampling factor. `None` when the file did not carry the
    /// element (no spec default).
    pub fn chroma_subsampling_horz(&self) -> Option<u64> {
        self.chroma_subsampling_horz
    }

    /// `ChromaSubsamplingVert` (RFC 9559 §5.1.4.1.28.20): vertical chroma
    /// subsampling factor. `None` when the file did not carry the
    /// element (no spec default).
    pub fn chroma_subsampling_vert(&self) -> Option<u64> {
        self.chroma_subsampling_vert
    }

    /// `CbSubsamplingHorz` (RFC 9559 §5.1.4.1.28.21): additional Cb-channel
    /// horizontal subsampling, additive to `ChromaSubsamplingHorz`. `None`
    /// when absent.
    pub fn cb_subsampling_horz(&self) -> Option<u64> {
        self.cb_subsampling_horz
    }

    /// `CbSubsamplingVert` (RFC 9559 §5.1.4.1.28.22): additional Cb-channel
    /// vertical subsampling, additive to `ChromaSubsamplingVert`. `None`
    /// when absent.
    pub fn cb_subsampling_vert(&self) -> Option<u64> {
        self.cb_subsampling_vert
    }

    /// `ChromaSitingHorz` (RFC 9559 §5.1.4.1.28.23, Table 13). Default `0`
    /// (*unspecified*).
    pub fn chroma_siting_horz(&self) -> ChromaSitingHorz {
        self.chroma_siting_horz
    }

    /// `ChromaSitingVert` (RFC 9559 §5.1.4.1.28.24, Table 14). Default `0`
    /// (*unspecified*).
    pub fn chroma_siting_vert(&self) -> ChromaSitingVert {
        self.chroma_siting_vert
    }

    /// `Range` (RFC 9559 §5.1.4.1.28.25, Table 15): clipping of the colour
    /// ranges. Default `0` (*unspecified*).
    pub fn range(&self) -> ColourRange {
        self.range
    }

    /// `TransferCharacteristics` (RFC 9559 §5.1.4.1.28.26, Table 16). Default
    /// `2` (*unspecified*).
    pub fn transfer_characteristics(&self) -> TransferCharacteristics {
        self.transfer_characteristics
    }

    /// `Primaries` (RFC 9559 §5.1.4.1.28.27, Table 17): the colour primaries
    /// the video uses. Default `2` (*unspecified*).
    pub fn primaries(&self) -> Primaries {
        self.primaries
    }

    /// `MaxCLL` (RFC 9559 §5.1.4.1.28.28): Maximum Content Light Level in
    /// cd/m². `None` when absent — no spec default.
    pub fn max_cll(&self) -> Option<u64> {
        self.max_cll
    }

    /// `MaxFALL` (RFC 9559 §5.1.4.1.28.29): Maximum Frame-Average Light Level
    /// in cd/m². `None` when absent — no spec default.
    pub fn max_fall(&self) -> Option<u64> {
        self.max_fall
    }

    /// `MasteringMetadata` (RFC 9559 §5.1.4.1.28.30): the SMPTE 2086 mastering
    /// display description. `None` when the file omitted the master entirely.
    pub fn mastering_metadata(&self) -> Option<&MasteringMetadata> {
        self.mastering_metadata.as_ref()
    }
}

/// `MatrixCoefficients` (RFC 9559 §5.1.4.1.28.17, Table 12) — the matrix
/// the video uses to derive luma / chroma from RGB primaries. Values are
/// adopted from Table 4 of ITU-T H.273; the spec only lists `0..=14`
/// (with `3` reserved) — any other value surfaces via
/// [`MatrixCoefficients::Other`] for forward compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum MatrixCoefficients {
    Identity,
    BT709,
    /// `2` — spec default.
    Unspecified,
    Reserved,
    UsFcc73682,
    BT470Bg,
    Smpte170M,
    Smpte240M,
    YCoCg,
    BT2020NonConstantLuminance,
    BT2020ConstantLuminance,
    SmpteSt2085,
    ChromaDerivedNonConstantLuminance,
    ChromaDerivedConstantLuminance,
    BT2100,
    Other(u64),
}

impl MatrixCoefficients {
    /// Map a raw `MatrixCoefficients` integer onto the enum, preserving
    /// unrecognised values via [`MatrixCoefficients::Other`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            0 => Self::Identity,
            1 => Self::BT709,
            2 => Self::Unspecified,
            3 => Self::Reserved,
            4 => Self::UsFcc73682,
            5 => Self::BT470Bg,
            6 => Self::Smpte170M,
            7 => Self::Smpte240M,
            8 => Self::YCoCg,
            9 => Self::BT2020NonConstantLuminance,
            10 => Self::BT2020ConstantLuminance,
            11 => Self::SmpteSt2085,
            12 => Self::ChromaDerivedNonConstantLuminance,
            13 => Self::ChromaDerivedConstantLuminance,
            14 => Self::BT2100,
            other => Self::Other(other),
        }
    }

    /// Inverse of [`MatrixCoefficients::from_raw`]: return the raw integer
    /// this variant maps to. Used by the muxer to write `MatrixCoefficients`
    /// (RFC 9559 §5.1.4.1.28.17, Table 12) verbatim, including the
    /// [`MatrixCoefficients::Other`] forward-compat variant for values
    /// registered after RFC 9559 in §27.13.
    pub fn to_raw(self) -> u64 {
        match self {
            Self::Identity => 0,
            Self::BT709 => 1,
            Self::Unspecified => 2,
            Self::Reserved => 3,
            Self::UsFcc73682 => 4,
            Self::BT470Bg => 5,
            Self::Smpte170M => 6,
            Self::Smpte240M => 7,
            Self::YCoCg => 8,
            Self::BT2020NonConstantLuminance => 9,
            Self::BT2020ConstantLuminance => 10,
            Self::SmpteSt2085 => 11,
            Self::ChromaDerivedNonConstantLuminance => 12,
            Self::ChromaDerivedConstantLuminance => 13,
            Self::BT2100 => 14,
            Self::Other(v) => v,
        }
    }
}

/// `ChromaSitingHorz` (RFC 9559 §5.1.4.1.28.23, Table 13).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ChromaSitingHorz {
    /// `0` — spec default.
    #[default]
    Unspecified,
    /// `1` — left collocated.
    LeftCollocated,
    /// `2` — half.
    Half,
    /// Any other value — preserved for the "Matroska Horizontal Chroma
    /// Sitings" registry (§27.10).
    Other(u64),
}

impl ChromaSitingHorz {
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::CHROMA_SITING_UNSPECIFIED => Self::Unspecified,
            ids::CHROMA_SITING_HORZ_LEFT_COLLOCATED => Self::LeftCollocated,
            ids::CHROMA_SITING_HALF => Self::Half,
            other => Self::Other(other),
        }
    }

    /// Inverse of [`ChromaSitingHorz::from_raw`]: return the raw integer this
    /// variant maps to. Used by the muxer to write `ChromaSitingHorz` (RFC
    /// 9559 §5.1.4.1.28.23, Table 13) verbatim, including the
    /// [`ChromaSitingHorz::Other`] forward-compat variant for values
    /// registered after RFC 9559 in §27.10.
    pub fn to_raw(self) -> u64 {
        match self {
            Self::Unspecified => ids::CHROMA_SITING_UNSPECIFIED,
            Self::LeftCollocated => ids::CHROMA_SITING_HORZ_LEFT_COLLOCATED,
            Self::Half => ids::CHROMA_SITING_HALF,
            Self::Other(v) => v,
        }
    }
}

/// `ChromaSitingVert` (RFC 9559 §5.1.4.1.28.24, Table 14).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ChromaSitingVert {
    /// `0` — spec default.
    #[default]
    Unspecified,
    /// `1` — top collocated.
    TopCollocated,
    /// `2` — half.
    Half,
    /// Any other value — preserved for the "Matroska Vertical Chroma
    /// Sitings" registry (§27.11).
    Other(u64),
}

impl ChromaSitingVert {
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::CHROMA_SITING_UNSPECIFIED => Self::Unspecified,
            ids::CHROMA_SITING_VERT_TOP_COLLOCATED => Self::TopCollocated,
            ids::CHROMA_SITING_HALF => Self::Half,
            other => Self::Other(other),
        }
    }

    /// Inverse of [`ChromaSitingVert::from_raw`]: return the raw integer this
    /// variant maps to. Used by the muxer to write `ChromaSitingVert` (RFC
    /// 9559 §5.1.4.1.28.24, Table 14) verbatim, including the
    /// [`ChromaSitingVert::Other`] forward-compat variant for values
    /// registered after RFC 9559 in §27.11.
    pub fn to_raw(self) -> u64 {
        match self {
            Self::Unspecified => ids::CHROMA_SITING_UNSPECIFIED,
            Self::TopCollocated => ids::CHROMA_SITING_VERT_TOP_COLLOCATED,
            Self::Half => ids::CHROMA_SITING_HALF,
            Self::Other(v) => v,
        }
    }
}

/// `Range` (RFC 9559 §5.1.4.1.28.25, Table 15): clipping of the colour
/// ranges. Spec default `0` (*unspecified*).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ColourRange {
    /// `0` — spec default.
    #[default]
    Unspecified,
    /// `1` — broadcast range (clipped to legal-codeword range).
    Broadcast,
    /// `2` — full range, no clipping.
    Full,
    /// `3` — defined by `MatrixCoefficients` / `TransferCharacteristics`.
    DefinedByMatrixAndTransfer,
    /// Any other value — preserved for the "Matroska Color Ranges" registry
    /// (§27.12).
    Other(u64),
}

impl ColourRange {
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::COLOUR_RANGE_UNSPECIFIED => Self::Unspecified,
            ids::COLOUR_RANGE_BROADCAST => Self::Broadcast,
            ids::COLOUR_RANGE_FULL => Self::Full,
            ids::COLOUR_RANGE_DEFINED_BY_MATRIX_AND_TRANSFER => Self::DefinedByMatrixAndTransfer,
            other => Self::Other(other),
        }
    }

    /// Inverse of [`ColourRange::from_raw`]: return the raw integer this
    /// variant maps to. Used by the muxer to write `Range` (RFC 9559
    /// §5.1.4.1.28.25, Table 15) verbatim, including the
    /// [`ColourRange::Other`] forward-compat variant for values registered
    /// after RFC 9559 in §27.12.
    pub fn to_raw(self) -> u64 {
        match self {
            Self::Unspecified => ids::COLOUR_RANGE_UNSPECIFIED,
            Self::Broadcast => ids::COLOUR_RANGE_BROADCAST,
            Self::Full => ids::COLOUR_RANGE_FULL,
            Self::DefinedByMatrixAndTransfer => ids::COLOUR_RANGE_DEFINED_BY_MATRIX_AND_TRANSFER,
            Self::Other(v) => v,
        }
    }
}

/// `TransferCharacteristics` (RFC 9559 §5.1.4.1.28.26, Table 16) — the
/// transfer function the video uses; adopted from Table 3 of ITU-T H.273.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum TransferCharacteristics {
    Reserved0,
    BT709,
    /// `2` — spec default.
    Unspecified,
    Reserved3,
    Gamma22BT470M,
    Gamma28BT470Bg,
    Smpte170M,
    Smpte240M,
    Linear,
    Log,
    LogSqrt,
    Iec61966_2_4,
    BT1361ExtendedColourGamut,
    Iec61966_2_1,
    BT2020TenBit,
    BT2020TwelveBit,
    BT2100Pq,
    SmpteSt428_1,
    AribStdB67Hlg,
    Other(u64),
}

impl TransferCharacteristics {
    pub fn from_raw(v: u64) -> Self {
        match v {
            0 => Self::Reserved0,
            1 => Self::BT709,
            2 => Self::Unspecified,
            3 => Self::Reserved3,
            4 => Self::Gamma22BT470M,
            5 => Self::Gamma28BT470Bg,
            6 => Self::Smpte170M,
            7 => Self::Smpte240M,
            8 => Self::Linear,
            9 => Self::Log,
            10 => Self::LogSqrt,
            11 => Self::Iec61966_2_4,
            12 => Self::BT1361ExtendedColourGamut,
            13 => Self::Iec61966_2_1,
            14 => Self::BT2020TenBit,
            15 => Self::BT2020TwelveBit,
            16 => Self::BT2100Pq,
            17 => Self::SmpteSt428_1,
            18 => Self::AribStdB67Hlg,
            other => Self::Other(other),
        }
    }

    /// Inverse of [`TransferCharacteristics::from_raw`]: return the raw
    /// integer this variant maps to. Used by the muxer to write
    /// `TransferCharacteristics` (RFC 9559 §5.1.4.1.28.26, Table 16)
    /// verbatim, including the [`TransferCharacteristics::Other`]
    /// forward-compat variant for values registered after RFC 9559.
    pub fn to_raw(self) -> u64 {
        match self {
            Self::Reserved0 => 0,
            Self::BT709 => 1,
            Self::Unspecified => 2,
            Self::Reserved3 => 3,
            Self::Gamma22BT470M => 4,
            Self::Gamma28BT470Bg => 5,
            Self::Smpte170M => 6,
            Self::Smpte240M => 7,
            Self::Linear => 8,
            Self::Log => 9,
            Self::LogSqrt => 10,
            Self::Iec61966_2_4 => 11,
            Self::BT1361ExtendedColourGamut => 12,
            Self::Iec61966_2_1 => 13,
            Self::BT2020TenBit => 14,
            Self::BT2020TwelveBit => 15,
            Self::BT2100Pq => 16,
            Self::SmpteSt428_1 => 17,
            Self::AribStdB67Hlg => 18,
            Self::Other(v) => v,
        }
    }
}

/// `Primaries` (RFC 9559 §5.1.4.1.28.27, Table 17) — the colour primaries
/// the video uses; adopted from Table 2 of ITU-T H.273.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Primaries {
    Reserved0,
    BT709,
    /// `2` — spec default.
    Unspecified,
    Reserved3,
    BT470M,
    BT470Bg,
    BT601_525Smpte170M,
    Smpte240M,
    Film,
    BT2020,
    SmpteSt428_1,
    SmpteRp432_2,
    SmpteEg432_2,
    EbuTech3213EJedecP22Phosphors,
    Other(u64),
}

impl Primaries {
    pub fn from_raw(v: u64) -> Self {
        match v {
            0 => Self::Reserved0,
            1 => Self::BT709,
            2 => Self::Unspecified,
            3 => Self::Reserved3,
            4 => Self::BT470M,
            5 => Self::BT470Bg,
            6 => Self::BT601_525Smpte170M,
            7 => Self::Smpte240M,
            8 => Self::Film,
            9 => Self::BT2020,
            10 => Self::SmpteSt428_1,
            11 => Self::SmpteRp432_2,
            12 => Self::SmpteEg432_2,
            22 => Self::EbuTech3213EJedecP22Phosphors,
            other => Self::Other(other),
        }
    }

    /// Inverse of [`Primaries::from_raw`]: return the raw integer this
    /// variant maps to. Used by the muxer to write `Primaries` (RFC 9559
    /// §5.1.4.1.28.27, Table 17) verbatim, including the
    /// [`Primaries::Other`] forward-compat variant for values registered
    /// after RFC 9559. Note the table's gap between `12` and `22` —
    /// `EbuTech3213EJedecP22Phosphors` maps back to `22`, not `13`.
    pub fn to_raw(self) -> u64 {
        match self {
            Self::Reserved0 => 0,
            Self::BT709 => 1,
            Self::Unspecified => 2,
            Self::Reserved3 => 3,
            Self::BT470M => 4,
            Self::BT470Bg => 5,
            Self::BT601_525Smpte170M => 6,
            Self::Smpte240M => 7,
            Self::Film => 8,
            Self::BT2020 => 9,
            Self::SmpteSt428_1 => 10,
            Self::SmpteRp432_2 => 11,
            Self::SmpteEg432_2 => 12,
            Self::EbuTech3213EJedecP22Phosphors => 22,
            Self::Other(v) => v,
        }
    }
}

/// `MasteringMetadata` (RFC 9559 §5.1.4.1.28.30..§5.1.4.1.28.40): the
/// SMPTE 2086 mastering-display description that accompanies HDR content.
/// All fields default to `None` when the file omitted them; the typed
/// surface preserves which sub-elements were actually present (the spec
/// does not require all-or-nothing — a file may carry only LuminanceMax,
/// for example).
///
/// `Primary{R,G,B}Chromaticity{X,Y}` and `WhitePointChromaticity{X,Y}` are
/// CIE-1931 chromaticities in the range `[0.0, 1.0]` (RFC 9559 ranges them
/// `0x0p+0..0x1p+0`). `Luminance{Max,Min}` are in cd/m² and ranged `>= 0`.
/// The parser does not validate range — values that fall outside the spec
/// range still surface so callers can detect them.
#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub struct MasteringMetadata {
    primary_r_chromaticity_x: Option<f64>,
    primary_r_chromaticity_y: Option<f64>,
    primary_g_chromaticity_x: Option<f64>,
    primary_g_chromaticity_y: Option<f64>,
    primary_b_chromaticity_x: Option<f64>,
    primary_b_chromaticity_y: Option<f64>,
    white_point_chromaticity_x: Option<f64>,
    white_point_chromaticity_y: Option<f64>,
    luminance_max: Option<f64>,
    luminance_min: Option<f64>,
}

impl MasteringMetadata {
    /// Red X chromaticity coordinate (RFC 9559 §5.1.4.1.28.31), defined by
    /// CIE-1931. Range `[0.0, 1.0]`.
    pub fn primary_r_chromaticity_x(&self) -> Option<f64> {
        self.primary_r_chromaticity_x
    }

    /// Red Y chromaticity coordinate (RFC 9559 §5.1.4.1.28.32).
    pub fn primary_r_chromaticity_y(&self) -> Option<f64> {
        self.primary_r_chromaticity_y
    }

    /// Green X chromaticity coordinate (RFC 9559 §5.1.4.1.28.33).
    pub fn primary_g_chromaticity_x(&self) -> Option<f64> {
        self.primary_g_chromaticity_x
    }

    /// Green Y chromaticity coordinate (RFC 9559 §5.1.4.1.28.34).
    pub fn primary_g_chromaticity_y(&self) -> Option<f64> {
        self.primary_g_chromaticity_y
    }

    /// Blue X chromaticity coordinate (RFC 9559 §5.1.4.1.28.35).
    pub fn primary_b_chromaticity_x(&self) -> Option<f64> {
        self.primary_b_chromaticity_x
    }

    /// Blue Y chromaticity coordinate (RFC 9559 §5.1.4.1.28.36).
    pub fn primary_b_chromaticity_y(&self) -> Option<f64> {
        self.primary_b_chromaticity_y
    }

    /// White-point X chromaticity coordinate (RFC 9559 §5.1.4.1.28.37).
    pub fn white_point_chromaticity_x(&self) -> Option<f64> {
        self.white_point_chromaticity_x
    }

    /// White-point Y chromaticity coordinate (RFC 9559 §5.1.4.1.28.38).
    pub fn white_point_chromaticity_y(&self) -> Option<f64> {
        self.white_point_chromaticity_y
    }

    /// Maximum luminance, in cd/m² (RFC 9559 §5.1.4.1.28.39, range `>= 0`).
    pub fn luminance_max(&self) -> Option<f64> {
        self.luminance_max
    }

    /// Minimum luminance, in cd/m² (RFC 9559 §5.1.4.1.28.40, range `>= 0`).
    pub fn luminance_min(&self) -> Option<f64> {
        self.luminance_min
    }
}

/// A track's `ContentEncodings` (RFC 9559 §5.1.4.1.31): the ordered list of
/// transformations applied to the track's frame data and/or `CodecPrivate`
/// before the bytes were written into Blocks.
///
/// This is purely the *description* of how a track's data was encoded — the
/// container does not decompress or decrypt anything. A reader that wants
/// the raw codec bytes back must undo the encodings itself, in the order
/// the spec defines: highest [`ContentEncoding::order`] first, lowest last
/// (§5.1.4.1.31.2).
///
/// `encodings` is returned sorted by descending `order` so iterating it
/// front-to-back is the spec-mandated *decode* order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContentEncodings {
    /// Each [`ContentEncoding`], sorted by descending
    /// [`ContentEncoding::order`] (decode order — apply the first entry
    /// first).
    pub encodings: Vec<ContentEncoding>,
}

impl ContentEncodings {
    /// True when the track declares no content encodings (an empty or absent
    /// `ContentEncodings` master).
    pub fn is_empty(&self) -> bool {
        self.encodings.is_empty()
    }
}

/// Compute the byte prefix to prepend to every de-laced frame in order to
/// undo a track's Block-scoped Header-Stripping compression (RFC 9559
/// §5.1.4.1.31.6 algo 3, §5.1.4.1.31.7).
///
/// Header Stripping is the only [`ContentEncoding`] transform the container
/// can reverse without a compression/encryption codec: the
/// `ContentCompSettings` bytes were removed from the front of each frame on
/// write, so prepending them restores the original frame.
///
/// The full chain is undone highest-`ContentEncodingOrder` first
/// (§5.1.4.1.31.2). `enc.encodings` is already pre-sorted into that decode
/// order, so iterating it front-to-back and prepending each step's stripped
/// bytes ahead of the bytes accumulated so far yields the correct combined
/// prefix.
///
/// This only fires when *every* Block-scoped (`ContentEncodingScope` bit
/// `0x1`) encoding is Header Stripping. If any Block-scoped step is a
/// different compression (zlib / bzlib / lzo1x) or an encryption, the
/// container cannot reconstruct the raw bytes and returns `None` — the
/// caller must undo the whole chain itself and the demuxer leaves packets
/// encoded. Non-Block-scoped encodings (e.g. `CodecPrivate`-only, scope
/// `0x2`) are ignored here since they never touch frame data.
fn compute_header_strip_prefix(enc: &ContentEncodings) -> Option<Vec<u8>> {
    let mut prefix: Vec<u8> = Vec::new();
    let mut saw_strip = false;
    for e in &enc.encodings {
        if !e.scope.block() {
            // Doesn't touch Block frame data — irrelevant to packet bytes.
            continue;
        }
        match &e.transform {
            ContentEncodingTransform::Compression {
                algo: ContentCompAlgo::HeaderStripping,
                settings,
            } => {
                // Decode order: this (higher-order) step is undone before the
                // ones already accumulated, so its bytes go in front.
                let mut combined = settings.clone();
                combined.extend_from_slice(&prefix);
                prefix = combined;
                saw_strip = true;
            }
            // Any other Block-scoped transform (real compression or
            // encryption) is something the container can't undo — bail so the
            // whole chain is left to the caller rather than corrupting frames.
            _ => return None,
        }
    }
    if saw_strip { Some(prefix) } else { None }
}

/// One `ContentEncoding` (RFC 9559 §5.1.4.1.31.1): a single compression or
/// encryption step in a track's [`ContentEncodings`] chain.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContentEncoding {
    /// `ContentEncodingOrder` (§5.1.4.1.31.2, default 0). Encodings are
    /// applied to the data on *write* from lowest order to highest, so a
    /// reader undoes them from highest to lowest.
    pub order: u64,
    /// `ContentEncodingScope` bit field (§5.1.4.1.31.3, default 0x1) naming
    /// which parts of the track this encoding touches.
    pub scope: ContentEncodingScope,
    /// The transformation itself — compression or encryption settings.
    pub transform: ContentEncodingTransform,
}

impl ContentEncoding {
    /// Build `ContentEncoding` from every field, in declaration order.
    pub fn new(
        order: u64,
        scope: ContentEncodingScope,
        transform: ContentEncodingTransform,
    ) -> Self {
        Self {
            order,
            scope,
            transform,
        }
    }
}

/// `ContentEncodingScope` (RFC 9559 §5.1.4.1.31.3, Table 21): a bit field
/// describing which elements of the track an encoding was applied to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContentEncodingScope(pub u64);

impl ContentEncodingScope {
    /// `0x1` — applies to all frame contents, excluding lacing data.
    pub fn block(self) -> bool {
        self.0 & ids::CONTENT_ENCODING_SCOPE_BLOCK != 0
    }
    /// `0x2` — applies to the track's `CodecPrivate` data.
    pub fn private(self) -> bool {
        self.0 & ids::CONTENT_ENCODING_SCOPE_PRIVATE != 0
    }
    /// `0x4` — applies to the next `ContentEncoding`'s settings. The spec
    /// says this SHOULD NOT be used; surfaced for completeness.
    pub fn next(self) -> bool {
        self.0 & ids::CONTENT_ENCODING_SCOPE_NEXT != 0
    }
}

/// The kind of transformation a [`ContentEncoding`] performs, selected by
/// `ContentEncodingType` (RFC 9559 §5.1.4.1.31.4, Table 22).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentEncodingTransform {
    /// `ContentEncodingType = 0` — compression (§5.1.4.1.31.5). Carries the
    /// algorithm and, for header stripping, the stripped octets.
    Compression {
        /// `ContentCompAlgo` (§5.1.4.1.31.6).
        algo: ContentCompAlgo,
        /// `ContentCompSettings` (§5.1.4.1.31.7). For
        /// [`ContentCompAlgo::HeaderStripping`] these are the bytes removed
        /// from the front of each frame, to be prepended back on decode.
        /// Empty when the element is absent.
        settings: Vec<u8>,
    },
    /// `ContentEncodingType = 1` — encryption (§5.1.4.1.31.8). The container
    /// surfaces the cipher description only; it does not decrypt.
    Encryption {
        /// `ContentEncAlgo` (§5.1.4.1.31.9).
        algo: ContentEncAlgo,
        /// `ContentEncKeyID` (§5.1.4.1.31.10) — the public-key ID for
        /// public-key algorithms. Empty when absent.
        key_id: Vec<u8>,
        /// `AESSettingsCipherMode` (§5.1.4.1.31.12) inside
        /// `ContentEncAESSettings` (§5.1.4.1.31.11). Only meaningful when
        /// `algo` is [`ContentEncAlgo::Aes`]; `None` otherwise.
        aes_cipher_mode: Option<AesCipherMode>,
        /// The reclaimed content-signing quartet that lives directly inside
        /// `ContentEncryption` (RFC 9559 Appendix A.33..A.36). These describe
        /// a cryptographic signature over the encrypted contents; the
        /// container surfaces them verbatim and never verifies a signature.
        signing: ContentSigning,
    },
}

/// The reclaimed content-signing quartet inside `ContentEncryption`
/// (RFC 9559 Appendix A.33..A.36): `ContentSignature` (`0x47E3`),
/// `ContentSigKeyID` (`0x47E4`), `ContentSigAlgo` (`0x47E5`) and
/// `ContentSigHashAlgo` (`0x47E6`). The appendix documents each element's
/// type only and enumerates no values and no defaults, so every field is an
/// `Option` whose `None` means "the element was absent on disk" — mirroring
/// the way the reclaimed Appendix-A `AspectRatioType` element surfaces a raw
/// `Option<u64>` rather than a synthesised enum. The container is a pure
/// carrier: it never computes, verifies, or interprets a signature.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContentSigning {
    /// `ContentSignature` (Appendix A.33, id `0x47E3`, binary): the
    /// cryptographic signature of the contents. `None` when absent.
    pub signature: Option<Vec<u8>>,
    /// `ContentSigKeyID` (Appendix A.34, id `0x47E4`, binary): the ID of the
    /// private key the data was signed with. `None` when absent.
    pub key_id: Option<Vec<u8>>,
    /// `ContentSigAlgo` (Appendix A.35, id `0x47E5`, uinteger): the algorithm
    /// used for the signature. Surfaced raw — the appendix names no values.
    /// `None` when absent.
    pub algo: Option<u64>,
    /// `ContentSigHashAlgo` (Appendix A.36, id `0x47E6`, uinteger): the hash
    /// algorithm used for the signature. Surfaced raw — the appendix names no
    /// values. `None` when absent.
    pub hash_algo: Option<u64>,
}

impl ContentSigning {
    /// `true` when none of the four signing elements were present on disk —
    /// the common case (signing is rarely used).
    pub fn is_empty(&self) -> bool {
        self.signature.is_none()
            && self.key_id.is_none()
            && self.algo.is_none()
            && self.hash_algo.is_none()
    }
}

/// `ContentCompAlgo` (RFC 9559 §5.1.4.1.31.6, Table 23).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContentCompAlgo {
    /// `0` — zlib (RFC 1950).
    Zlib,
    /// `1` — bzip2. SHOULD NOT be used (see spec usage notes).
    Bzlib,
    /// `2` — LZO1X. SHOULD NOT be used (licensing).
    Lzo1x,
    /// `3` — header stripping: octets in `ContentCompSettings` were removed
    /// from the front of each frame.
    HeaderStripping,
    /// A value registered in the IANA "Matroska Compression Algorithms"
    /// registry (§27.2) that this build doesn't name.
    Other(u64),
}

impl ContentCompAlgo {
    /// Map a raw `ContentCompAlgo` integer onto the enum.
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::CONTENT_COMP_ALGO_ZLIB => ContentCompAlgo::Zlib,
            ids::CONTENT_COMP_ALGO_BZLIB => ContentCompAlgo::Bzlib,
            ids::CONTENT_COMP_ALGO_LZO1X => ContentCompAlgo::Lzo1x,
            ids::CONTENT_COMP_ALGO_HEADER_STRIPPING => ContentCompAlgo::HeaderStripping,
            other => ContentCompAlgo::Other(other),
        }
    }

    /// Inverse of [`ContentCompAlgo::from_raw`]: the raw `ContentCompAlgo`
    /// integer (RFC 9559 §5.1.4.1.31.6, Table 23) for this variant. Lets the
    /// muxer round-trip every named algorithm plus the `Other(u64)`
    /// forward-compat passthrough (the §27.2 "Matroska Compression
    /// Algorithms" registry stays open).
    pub fn to_raw(self) -> u64 {
        match self {
            ContentCompAlgo::Zlib => ids::CONTENT_COMP_ALGO_ZLIB,
            ContentCompAlgo::Bzlib => ids::CONTENT_COMP_ALGO_BZLIB,
            ContentCompAlgo::Lzo1x => ids::CONTENT_COMP_ALGO_LZO1X,
            ContentCompAlgo::HeaderStripping => ids::CONTENT_COMP_ALGO_HEADER_STRIPPING,
            ContentCompAlgo::Other(v) => v,
        }
    }
}

/// `ContentEncAlgo` (RFC 9559 §5.1.4.1.31.9, Table 24).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ContentEncAlgo {
    /// `0` — not encrypted (signals only signing, per spec).
    None,
    /// `1` — DES. SHOULD be avoided.
    Des,
    /// `2` — 3DES. SHOULD be avoided.
    TripleDes,
    /// `3` — Twofish.
    Twofish,
    /// `4` — Blowfish. SHOULD be avoided.
    Blowfish,
    /// `5` — AES.
    Aes,
    /// A value registered in the IANA "Matroska Encryption Algorithms"
    /// registry (§27.3) that this build doesn't name.
    Other(u64),
}

impl ContentEncAlgo {
    /// Map a raw `ContentEncAlgo` integer onto the enum.
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::CONTENT_ENC_ALGO_NONE => ContentEncAlgo::None,
            ids::CONTENT_ENC_ALGO_DES => ContentEncAlgo::Des,
            ids::CONTENT_ENC_ALGO_3DES => ContentEncAlgo::TripleDes,
            ids::CONTENT_ENC_ALGO_TWOFISH => ContentEncAlgo::Twofish,
            ids::CONTENT_ENC_ALGO_BLOWFISH => ContentEncAlgo::Blowfish,
            ids::CONTENT_ENC_ALGO_AES => ContentEncAlgo::Aes,
            other => ContentEncAlgo::Other(other),
        }
    }

    /// Inverse of [`ContentEncAlgo::from_raw`]: the raw `ContentEncAlgo`
    /// integer (RFC 9559 §5.1.4.1.31.9, Table 24) for this variant. Lets the
    /// muxer round-trip every named algorithm plus the `Other(u64)`
    /// forward-compat passthrough (the §27.3 "Matroska Encryption
    /// Algorithms" registry stays open).
    pub fn to_raw(self) -> u64 {
        match self {
            ContentEncAlgo::None => ids::CONTENT_ENC_ALGO_NONE,
            ContentEncAlgo::Des => ids::CONTENT_ENC_ALGO_DES,
            ContentEncAlgo::TripleDes => ids::CONTENT_ENC_ALGO_3DES,
            ContentEncAlgo::Twofish => ids::CONTENT_ENC_ALGO_TWOFISH,
            ContentEncAlgo::Blowfish => ids::CONTENT_ENC_ALGO_BLOWFISH,
            ContentEncAlgo::Aes => ids::CONTENT_ENC_ALGO_AES,
            ContentEncAlgo::Other(v) => v,
        }
    }
}

/// `AESSettingsCipherMode` (RFC 9559 §5.1.4.1.31.12, Table 26).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum AesCipherMode {
    /// `1` — AES-CTR (counter mode).
    Ctr,
    /// `2` — AES-CBC (cipher block chaining).
    Cbc,
    /// A value registered in the IANA "Matroska AES Cipher Modes" registry
    /// (§27.4) that this build doesn't name.
    Other(u64),
}

impl AesCipherMode {
    /// Map a raw `AESSettingsCipherMode` integer onto the enum.
    pub fn from_raw(v: u64) -> Self {
        match v {
            ids::AES_CIPHER_MODE_CTR => AesCipherMode::Ctr,
            ids::AES_CIPHER_MODE_CBC => AesCipherMode::Cbc,
            other => AesCipherMode::Other(other),
        }
    }

    /// Inverse of [`AesCipherMode::from_raw`]: the raw
    /// `AESSettingsCipherMode` integer (RFC 9559 §5.1.4.1.31.12, Table 26)
    /// for this variant. Lets the muxer round-trip both named modes plus the
    /// `Other(u64)` forward-compat passthrough (the §27.4 "Matroska AES
    /// Cipher Modes" registry stays open).
    pub fn to_raw(self) -> u64 {
        match self {
            AesCipherMode::Ctr => ids::AES_CIPHER_MODE_CTR,
            AesCipherMode::Cbc => ids::AES_CIPHER_MODE_CBC,
            AesCipherMode::Other(v) => v,
        }
    }
}

/// One `Segment\Chapters\EditionEntry` (RFC 9559 §5.1.7.1) — a complete
/// chapter edition with its tree of [`Chapter`] atoms. Surfaced via
/// [`MkvDemuxer::chapters`].
///
/// The flat [`Demuxer::metadata`] view collapses every edition into one
/// 1-indexed `chapter:N:*` namespace and keeps only the first display
/// string; this typed view preserves the edition grouping, edition flags,
/// nested chapters, and *all* multilingual [`ChapterDisplay`] rows.
#[derive(Clone, Debug, Default, PartialEq)]
#[non_exhaustive]
pub struct Edition {
    /// `EditionUID` (RFC 9559 §5.1.7.1.1). `None` when the element was
    /// absent (it's optional); never zero (the spec bars 0).
    pub uid: Option<u64>,
    /// `EditionFlagDefault` (RFC 9559 §5.1.7.1.2). `true` when this edition
    /// SHOULD be used as the default. Defaults to `false`.
    pub default: bool,
    /// `EditionFlagOrdered` (RFC 9559 §5.1.7.1.3). `true` for an ordered
    /// edition (chapter playback order is enforced). Defaults to `false`.
    pub ordered: bool,
    /// `EditionFlagHidden` (id `0x45BD`) — a legacy pre-RFC element RFC
    /// 9559 dropped without a registry row (see the staged
    /// `legacy-element-ids.md` mapping): "Set to 1 if an edition is
    /// hidden. Hidden editions SHOULD NOT be available to the user
    /// interface." Historical default `0` materialised as `false` when
    /// the element is absent, mirroring the sibling flags. Read-only:
    /// the muxer never emits the element (the ID is formally unassigned
    /// in the IANA registry).
    pub hidden: bool,
    /// `EditionDisplay` masters (Matroska v5 element `0x4520` — staged
    /// `post-rfc9559-elements.md`; no RFC and no IANA registry row define
    /// it), in on-disk order: the edition-level analogue of
    /// [`ChapterDisplay`] — one entry per language variant, each pairing
    /// one `EditionString` with zero or more `EditionLanguageIETF` BCP 47
    /// tags. The schema says nothing about how a player picks among
    /// multiple entries, so the full list is surfaced and the caller
    /// selects by language. A malformed master missing its mandatory
    /// `EditionString` child (`minOccurs: 1`) is dropped at parse time;
    /// a present-but-empty string is kept (the schema does not prohibit
    /// it). Empty for every pre-v5 file.
    pub displays: Vec<EditionDisplay>,
    /// Top-level `ChapterAtom`s in on-disk order. Nested chapters live in
    /// each [`Chapter::children`].
    pub chapters: Vec<Chapter>,
}

impl Edition {
    /// Resolve the effective `ChapterSkipType` classification at
    /// timestamp `ns` (Matroska Ticks — nanoseconds, the same unit as
    /// [`Chapter::time_start_ns`]), applying the v5 implicit-range rule
    /// from the staged `post-rfc9559-elements.md`: "If the `ChapterAtom`
    /// doesn't contain a `ChapterTimeEnd`, the value of the
    /// `ChapterSkipType` is only valid until the next `ChapterAtom` with
    /// a `ChapterSkipType` value or the end of the file." Resolving this
    /// genuinely needs a forward scan over sibling atoms — an interval
    /// lookup over `[start, end)` pairs alone is wrong for end-less
    /// atoms — which is why it is a method here rather than a caller
    /// exercise.
    ///
    /// Semantics, precisely:
    ///
    /// * Only atoms that *carry* a `ChapterSkipType` govern (an atom
    ///   without one carries no assertion and neither classifies nor
    ///   terminates a predecessor's open-ended range).
    /// * A governing atom with `ChapterTimeEnd` classifies
    ///   `[time_start_ns, time_end_ns)`.
    /// * A governing atom without one classifies from `time_start_ns`
    ///   until the `time_start_ns` of the **next governing atom in
    ///   document order**, or EOF.
    /// * When several governing ranges cover `ns` (a bounded atom
    ///   overlapping a later one), the latest-starting governing atom in
    ///   document order wins. The staged text defines no precedence for
    ///   overlaps — this deterministic tie-break is this Reader's
    ///   choice, not spec.
    ///
    /// Only the edition's **top-level** atoms are scanned: the staged
    /// rule speaks of sibling atoms, and a nested atom's classification
    /// interacts with its ancestor chain (the nesting MUST-NOT rule)
    /// rather than the timeline scan — callers wanting nested resolution
    /// walk [`Chapter::children`] themselves. Returns `None` when no
    /// governing range covers `ns` — including for every pre-v5 file
    /// (no atom carries the element).
    pub fn skip_type_at(&self, ns: u64) -> Option<ChapterSkipType> {
        let mut winner: Option<ChapterSkipType> = None;
        for (i, atom) in self.chapters.iter().enumerate() {
            let Some(st) = atom.skip_type else {
                continue;
            };
            if ns < atom.time_start_ns {
                continue;
            }
            let end = match atom.time_end_ns {
                Some(e) => e,
                None => self.chapters[i + 1..]
                    .iter()
                    .find(|c| c.skip_type.is_some())
                    .map(|c| c.time_start_ns)
                    .unwrap_or(u64::MAX),
            };
            // Document order: a later governing atom covering `ns`
            // replaces an earlier one.
            if ns < end || end == u64::MAX {
                winner = Some(st);
            }
        }
        winner
    }
}

/// One `EditionDisplay` master (Matroska v5 element `0x4520`, staged
/// `post-rfc9559-elements.md`) — a human-readable edition name in one or
/// more languages. Part of [`Edition::displays`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct EditionDisplay {
    /// `EditionString` (v5 element `0x4521`, utf-8, exactly one per
    /// `EditionDisplay`) — "the string to use as the edition name". May
    /// legally be empty (the schema does not prohibit an empty string).
    pub string: String,
    /// `EditionLanguageIETF` values (v5 element `0x45E4`, ASCII string,
    /// unbounded), in on-disk order — RFC 5646 (BCP 47) language tags for
    /// the string. Note the upstream `…IETF` spelling (every other BCP 47
    /// element is named `…BCP47`). There is no default and no `und`
    /// fallback specified: an empty list genuinely means "unspecified
    /// language" — the reader must not synthesise `und`.
    pub languages: Vec<String>,
}

/// `ChapterSkipType` values (Matroska v5 element `0x4588`, staged
/// `post-rfc9559-elements.md`) — what type of content the `ChapterAtom`
/// contains, so a player can skip it automatically. The schema's
/// enumeration is closed at 0..=7 (there is no `enum source` registry
/// extension, so no FCFS path exists); values 8+ are undefined and
/// surface as [`ChapterSkipType::Unknown`] — decode them as
/// "unrecognised, do not skip" rather than erroring (the restriction is
/// a constraint on writers; RFC 8794 §11.1.4.2 treats out-of-restriction
/// values as invalid but a robust reader degrades).
///
/// The element carries **no default**: absence is not `NoSkipping` —
/// value `0` is the positive assertion "this content should not be
/// skipped", whereas absence carries no assertion at all. Hence
/// [`Chapter::skip_type`] is an `Option`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ChapterSkipType {
    /// `0` — "Content which should not be skipped."
    NoSkipping,
    /// `1` — "Credits usually found at the beginning of the content."
    OpeningCredits,
    /// `2` — "Credits usually found at the end of the content."
    EndCredits,
    /// `3` — "Recap of previous episodes of the content, usually found
    /// around the beginning."
    Recap,
    /// `4` — "Preview of the next episode of the content, usually found
    /// around the end. It may contain spoilers the user wants to avoid."
    NextPreview,
    /// `5` — "Preview of the current episode of the content, usually
    /// found around the beginning. It may contain spoilers the user want
    /// to avoid."
    Preview,
    /// `6` — "Advertisement within the content."
    Advertisement,
    /// `7` — "A pause of content between main parts of the content."
    /// (Added to the schema after RFC 9559 was published — a parser
    /// written against a 2024 schema snapshot will not know this value.)
    Intermission,
    /// A value outside the closed 0..=7 enumeration. Undefined; treat as
    /// "unrecognised, do not skip". Carries the raw integer verbatim.
    Unknown(u64),
}

impl ChapterSkipType {
    /// Map a raw `ChapterSkipType` payload onto the enum, preserving
    /// out-of-enumeration values via [`ChapterSkipType::Unknown`].
    pub fn from_raw(v: u64) -> Self {
        match v {
            0 => ChapterSkipType::NoSkipping,
            1 => ChapterSkipType::OpeningCredits,
            2 => ChapterSkipType::EndCredits,
            3 => ChapterSkipType::Recap,
            4 => ChapterSkipType::NextPreview,
            5 => ChapterSkipType::Preview,
            6 => ChapterSkipType::Advertisement,
            7 => ChapterSkipType::Intermission,
            other => ChapterSkipType::Unknown(other),
        }
    }

    /// Inverse of [`ChapterSkipType::from_raw`] — round-trip the enum
    /// back to its on-disk integer.
    pub fn to_raw(self) -> u64 {
        match self {
            ChapterSkipType::NoSkipping => 0,
            ChapterSkipType::OpeningCredits => 1,
            ChapterSkipType::EndCredits => 2,
            ChapterSkipType::Recap => 3,
            ChapterSkipType::NextPreview => 4,
            ChapterSkipType::Preview => 5,
            ChapterSkipType::Advertisement => 6,
            ChapterSkipType::Intermission => 7,
            ChapterSkipType::Unknown(v) => v,
        }
    }

    /// `true` for the values a player is meant to offer skipping for —
    /// every *known* value except [`ChapterSkipType::NoSkipping`].
    /// [`ChapterSkipType::Unknown`] returns `false` (undefined values
    /// must not trigger a skip).
    pub fn is_skippable(self) -> bool {
        !matches!(
            self,
            ChapterSkipType::NoSkipping | ChapterSkipType::Unknown(_)
        )
    }
}

/// One `ChapterAtom` (RFC 9559 §5.1.7.1.4) — recursive: a chapter MAY
/// contain nested child chapters. Part of [`Edition::chapters`].
///
/// `Default::default()` materialises the spec-defined defaults: `enabled`
/// is `true` (RFC 9559 §5.1.7.1.4 default = 1) and `hidden` is `false`
/// (default = 0); every other field is the zero-value equivalent of
/// "element absent."
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct Chapter {
    /// 1-based index across the whole `Chapters` element, assigned in
    /// document order (top-level then nested, depth-first). Matches the
    /// `chapter:N:*` keys in the flat [`Demuxer::metadata`] view and the
    /// `chapter_index` carried by a resolved [`TargetUid::Chapter`].
    pub index: u32,
    /// `ChapterUID` (RFC 9559 §5.1.7.1.4.1). Mandatory per spec; `None`
    /// only for a malformed atom that omits it. Never zero.
    pub uid: Option<u64>,
    /// `ChapterStringUID` (RFC 9559 §5.1.7.1.4.2) — a unique string ID,
    /// e.g. a WebVTT cue identifier. `None` when absent.
    pub string_uid: Option<String>,
    /// `ChapterTimeStart` (RFC 9559 §5.1.7.1.4.3) in **nanoseconds**
    /// (Matroska Ticks — independent of the segment `TimecodeScale`).
    pub time_start_ns: u64,
    /// `ChapterTimeEnd` (RFC 9559 §5.1.7.1.4.4) in **nanoseconds**. `None`
    /// when absent (mandatory only for ordered editions / parent chapters).
    pub time_end_ns: Option<u64>,
    /// `ChapterFlagHidden` (RFC 9559 §5.1.7.1.4.5). Defaults to `false`.
    pub hidden: bool,
    /// `ChapterFlagEnabled` (id `0x4598`) — a legacy pre-RFC Matroska
    /// schema element. RFC 9559 dropped it (Table 53 leaves `0x4598`
    /// unassigned and the ChapterAtom sections jump from
    /// ChapterFlagHidden §5.1.7.1.4.5 to ChapterSegmentUUID
    /// §5.1.7.1.4.6), but historical files still carry it, so it is
    /// read as an ecosystem element. Its historical default is `1`
    /// (enabled); when the element is absent we materialise that
    /// default as `true` so consumers don't special-case the missing
    /// element. A `false` value means the chapter should NOT be
    /// available for playback.
    pub enabled: bool,
    /// `ChapterSegmentUUID` (RFC 9559 §5.1.7.1.4.6) — the 16-byte
    /// SegmentUUID of another Segment to play during this chapter, used
    /// for Medium-Linking Segments (Section 17.2). `None` when absent.
    /// Length is exactly 16 bytes when present.
    pub segment_uuid: Option<Vec<u8>>,
    /// `ChapterSegmentEditionUID` (RFC 9559 §5.1.7.1.4.7) — the
    /// `EditionUID` to play from the Segment named by `segment_uuid`.
    /// `None` when absent (no specific edition selected). Never zero.
    pub segment_edition_uid: Option<u64>,
    /// `ChapterPhysicalEquiv` (RFC 9559 §5.1.7.1.4.8) — the physical
    /// equivalent of this atom (e.g. "DVD" = 60, "SIDE" = 50). See
    /// Section 20.4 for the full table. `None` when absent.
    pub physical_equiv: Option<u64>,
    /// `ChapterDisplay` rows (RFC 9559 §5.1.7.1.4.9), in on-disk order —
    /// one per language. Empty when the atom carries no display string.
    pub displays: Vec<ChapterDisplay>,
    /// `ChapProcess` masters (RFC 9559 §5.1.7.1.4.14), in on-disk order —
    /// the chapter-codec commands (DVD-menu / Matroska-Script) attached to
    /// this atom. Empty when the atom carries no process commands.
    pub chap_processes: Vec<ChapProcess>,
    /// TrackUIDs from the legacy `ChapterTrack` master (id `0x8F`) — the
    /// "list of tracks on which the chapter applies; if this element is
    /// not present, all tracks apply". RFC 9559 dropped the master and
    /// its `ChapterTrackUID` child (id `0x89` — the element the pre-2016
    /// schema and the WebM guidelines spell `ChapterTrackNumber`; the
    /// payload has always been a TrackUID) without registry rows; see
    /// the staged `legacy-element-ids.md` mapping. Values are surfaced
    /// verbatim in on-disk order with spec-illegal zeros dropped (range
    /// "not 0"); an empty list means "applies to all tracks". Read-only:
    /// the muxer never emits the elements (the IDs are formally
    /// unassigned in the IANA registry).
    pub track_uids: Vec<u64>,
    /// `ChapterSkipType` (Matroska v5 element `0x4588` — staged
    /// `post-rfc9559-elements.md`): what type of content this atom
    /// contains and might be skipped. **No default is materialised** —
    /// `None` (absent) carries no assertion at all, distinct from
    /// `Some(NoSkipping)` (the positive assertion "do not skip this").
    ///
    /// Two v5 usage rules the container surfaces but leaves to the
    /// caller / validator: a nested atom inside an atom with a set skip
    /// type MUST NOT carry the same value (see the schema validator's
    /// nesting finding); and when the atom has no `ChapterTimeEnd`, the
    /// classification runs until the next atom carrying a
    /// `ChapterSkipType`, or EOF — resolving "the skip type at timestamp
    /// T" needs a forward scan over sibling atoms, not an interval
    /// lookup.
    pub skip_type: Option<ChapterSkipType>,
    /// Nested `ChapterAtom`s (RFC 9559 §5.1.7.1.4 is `recursive`).
    pub children: Vec<Chapter>,
}

impl Default for Chapter {
    fn default() -> Self {
        Self {
            index: 0,
            uid: None,
            string_uid: None,
            time_start_ns: 0,
            time_end_ns: None,
            hidden: false,
            // Legacy ChapterFlagEnabled (0x4598, outside the RFC 9559
            // registry): historical default 1.
            enabled: true,
            segment_uuid: None,
            segment_edition_uid: None,
            physical_equiv: None,
            displays: Vec::new(),
            chap_processes: Vec::new(),
            track_uids: Vec::new(),
            skip_type: None,
            children: Vec::new(),
        }
    }
}

/// One `ChapterDisplay` master (RFC 9559 §5.1.7.1.4.9) — a chapter title
/// in one language. Part of [`Chapter::displays`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChapterDisplay {
    /// `ChapString` (RFC 9559 §5.1.7.1.4.10) — the title text.
    pub string: String,
    /// `ChapLanguage` (RFC 9559 §5.1.7.1.4.11). Defaults to `"eng"` per
    /// spec; materialised so consumers don't special-case the absent
    /// element. MUST be ignored when [`language_bcp47`](Self::language_bcp47)
    /// is present.
    pub language: String,
    /// `ChapLanguageBCP47` (RFC 9559 §5.1.7.1.4.12). When present, both
    /// `language` and `country` MUST be ignored per spec.
    pub language_bcp47: Option<String>,
    /// `ChapCountry` (RFC 9559 §5.1.7.1.4.13). `None` when absent. MUST be
    /// ignored when `language_bcp47` is present.
    pub country: Option<String>,
}

/// One `ChapProcess` master (RFC 9559 §5.1.7.1.4.14) — the set of
/// chapter-codec commands attached to a [`Chapter`]. The
/// [`codec_id`](Self::codec_id) selects how the private/command bytes are
/// interpreted (`0` = Matroska Script, `1` = DVD-menu; see Table 31). The
/// container surfaces the raw payloads only — it never executes a chapter
/// command. Part of [`Chapter::chap_processes`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChapProcess {
    /// `ChapProcessCodecID` (RFC 9559 §5.1.7.1.4.15) — the chapter-codec
    /// type. Spec default is `0` (Matroska Script); materialised so
    /// consumers don't special-case the absent (mandatory) element.
    pub codec_id: u64,
    /// `ChapProcessPrivate` (RFC 9559 §5.1.7.1.4.16) — optional data
    /// attached to the codec id (for `codec_id == 1` this is the "DVD
    /// level" equivalent). `None` when absent. Raw bytes, never decoded.
    pub private: Option<Vec<u8>>,
    /// `ChapProcessCommand` masters (RFC 9559 §5.1.7.1.4.17), in on-disk
    /// order. Each is a timing (when to run) plus a binary command
    /// payload. Empty when the process carries no commands.
    pub commands: Vec<ChapProcessCommand>,
}

/// One `ChapProcessCommand` master (RFC 9559 §5.1.7.1.4.17) — a single
/// chapter-codec command and when it should run. Part of
/// [`ChapProcess::commands`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChapProcessCommand {
    /// `ChapProcessTime` (RFC 9559 §5.1.7.1.4.18) — when the command
    /// SHOULD be handled: `0` during the whole chapter, `1` before
    /// starting playback, `2` after playback (Table 32). Mandatory per
    /// spec; defaults to `0` when the (malformed) element is absent.
    pub time: u64,
    /// `ChapProcessData` (RFC 9559 §5.1.7.1.4.19) — the command
    /// information, interpreted per the owning [`ChapProcess::codec_id`]
    /// (for `codec_id == 1` these are the binary DVD cell pre/post
    /// commands). Raw bytes, never decoded.
    pub data: Vec<u8>,
}

/// Parse a `Chapters` master element. Populates two views in one pass:
///
/// * The flat [`Demuxer::metadata`] view — each `ChapterAtom` lifts to
///   `chapter:N:start_ms`, `chapter:N:end_ms` (when present), and
///   `chapter:N:title` (first non-empty `ChapterDisplay\ChapString`).
///   Chapters are 1-indexed to match ffprobe's display order.
/// * The typed [`Edition`] / [`Chapter`] tree returned via `editions`,
///   surfaced by [`MkvDemuxer::chapters`].
///
/// `ChapterTimeStart` / `ChapterTimeEnd` carry **nanoseconds**, not
/// timecode-scale ticks — that's spec-defined and independent of the
/// segment's `TimecodeScale`. The flat view surfaces them as integer
/// milliseconds; the typed view keeps the raw nanoseconds.
#[allow(clippy::too_many_arguments)]
fn parse_chapters_typed(
    r: &mut dyn ReadSeek,
    end: u64,
    metadata: &mut Vec<(String, String)>,
    chapter_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    edition_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    editions: &mut Vec<Edition>,
) -> Result<()> {
    // Shared 1-based counter across the whole Chapters element (every
    // EditionEntry, every nesting level), assigned depth-first in document
    // order. Keeps the `chapter:N:*` flat keys and `TagChapterUID`
    // resolution stable while extending indexing to nested atoms.
    let mut chapter_index: u32 = 0;
    let mut edition_index: u32 = 0;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::EDITION_ENTRY => {
                let ee_end = r.stream_position()?.saturating_add(e.size);
                edition_index += 1;
                let edition = parse_edition_entry(
                    r,
                    ee_end,
                    metadata,
                    &mut chapter_index,
                    edition_index,
                    chapter_uid_to_index,
                    edition_uid_to_index,
                )?;
                editions.push(edition);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn parse_edition_entry(
    r: &mut dyn ReadSeek,
    end: u64,
    metadata: &mut Vec<(String, String)>,
    chapter_index: &mut u32,
    edition_index: u32,
    chapter_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    edition_uid_to_index: &mut std::collections::HashMap<u64, u32>,
) -> Result<Edition> {
    let mut edition = Edition::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::EDITION_UID => {
                let uid = read_uint(r, e.size as usize)?;
                if uid != 0 {
                    edition_uid_to_index.insert(uid, edition_index);
                    edition.uid = Some(uid);
                }
            }
            ids::EDITION_FLAG_DEFAULT => edition.default = read_uint(r, e.size as usize)? != 0,
            ids::EDITION_FLAG_ORDERED => edition.ordered = read_uint(r, e.size as usize)? != 0,
            // Legacy EditionFlagHidden (0x45BD, outside the RFC 9559
            // registry — staged legacy-element-ids.md): historical
            // default 0, uinteger 0-1.
            ids::EDITION_FLAG_HIDDEN => edition.hidden = read_uint(r, e.size as usize)? != 0,
            // EditionDisplay (Matroska v5 0x4520, staged
            // post-rfc9559-elements.md): repeatable master pairing one
            // mandatory EditionString with 0..n EditionLanguageIETF
            // tags. A master missing its EditionString is malformed
            // (minOccurs: 1, no default) and dropped.
            ids::EDITION_DISPLAY => {
                let ed_end = r.stream_position()?.saturating_add(e.size);
                if let Some(disp) = parse_edition_display(r, ed_end)? {
                    edition.displays.push(disp);
                }
            }
            ids::CHAPTER_ATOM => {
                let ca_end = r.stream_position()?.saturating_add(e.size);
                let atom = parse_chapter_atom(
                    r,
                    ca_end,
                    metadata,
                    chapter_index,
                    chapter_uid_to_index,
                    0,
                )?;
                edition.chapters.push(atom);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(edition)
}

/// Maximum recursion depth for nested `ChapterAtom` elements. RFC 9559
/// permits arbitrary nesting via the spec's recursive `ChapterAtom`
/// definition (a chapter atom may carry child `ChapterAtom` elements);
/// real files never go more than a couple of levels deep, but a crafted
/// input can pile thousands of nested headers in a few KB and blow the
/// (small, libfuzzer-sized) call stack. Cap at a value comfortably
/// beyond any legitimate use.
const MAX_CHAPTER_NESTING: u32 = 64;

fn parse_chapter_atom(
    r: &mut dyn ReadSeek,
    end: u64,
    metadata: &mut Vec<(String, String)>,
    chapter_index: &mut u32,
    chapter_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    depth: u32,
) -> Result<Chapter> {
    if depth >= MAX_CHAPTER_NESTING {
        return Err(Error::invalid(format!(
            "MKV: ChapterAtom nesting exceeds {MAX_CHAPTER_NESTING}"
        )));
    }
    // Reserve this atom's index *before* descending into children so the
    // numbering is depth-first document order (parent before its kids).
    *chapter_index += 1;
    let index = *chapter_index;
    let mut atom = Chapter {
        index,
        ..Chapter::default()
    };
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CHAPTER_UID => {
                let uid = read_uint(r, e.size as usize)?;
                if uid != 0 {
                    chapter_uid_to_index.insert(uid, index);
                    atom.uid = Some(uid);
                }
            }
            ids::CHAPTER_STRING_UID => {
                atom.string_uid = Some(read_string(r, e.size as usize)?);
            }
            ids::CHAPTER_TIME_START => atom.time_start_ns = read_uint(r, e.size as usize)?,
            ids::CHAPTER_TIME_END => atom.time_end_ns = Some(read_uint(r, e.size as usize)?),
            ids::CHAPTER_FLAG_HIDDEN => atom.hidden = read_uint(r, e.size as usize)? != 0,
            ids::CHAPTER_FLAG_ENABLED => atom.enabled = read_uint(r, e.size as usize)? != 0,
            ids::CHAPTER_SEGMENT_UUID => {
                // RFC 9559 §5.1.7.1.4.6: length is exactly 16 bytes.
                // A malformed file may carry a different length; we read
                // exactly what's there and let the consumer treat any
                // value with `len() != 16` as malformed.
                atom.segment_uuid = Some(crate::ebml::read_bytes(r, e.size as usize)?);
            }
            ids::CHAPTER_SEGMENT_EDITION_UID => {
                let v = read_uint(r, e.size as usize)?;
                // Spec range "not 0" — drop zero values silently rather
                // than store a sentinel the consumer would have to filter.
                if v != 0 {
                    atom.segment_edition_uid = Some(v);
                }
            }
            ids::CHAPTER_PHYSICAL_EQUIV => {
                atom.physical_equiv = Some(read_uint(r, e.size as usize)?);
            }
            // ChapterSkipType (Matroska v5 0x4588, staged
            // post-rfc9559-elements.md): uinteger with NO default —
            // absence stays observable (`None`), never collapsed into
            // NoSkipping. Out-of-enumeration values surface as
            // Unknown(v) per the robust-reader rule.
            ids::CHAPTER_SKIP_TYPE => {
                atom.skip_type = Some(ChapterSkipType::from_raw(read_uint(r, e.size as usize)?));
            }
            ids::CHAPTER_DISPLAY => {
                let cd_end = r.stream_position()?.saturating_add(e.size);
                if let Some(disp) = parse_chapter_display(r, cd_end)? {
                    atom.displays.push(disp);
                }
            }
            ids::CHAP_PROCESS => {
                let cp_end = r.stream_position()?.saturating_add(e.size);
                atom.chap_processes.push(parse_chap_process(r, cp_end)?);
            }
            // Legacy ChapterTrack master (0x8F, outside the RFC 9559
            // registry — staged legacy-element-ids.md): collect its
            // ChapterTrackUID children (0x89, "not 0", unbounded) in
            // on-disk order; zeros are spec-illegal and dropped.
            ids::CHAPTER_TRACK => {
                let ct_end = r.stream_position()?.saturating_add(e.size);
                while r.stream_position()? < ct_end {
                    let c = read_element_header(r)?;
                    match c.id {
                        ids::CHAPTER_TRACK_UID => {
                            let v = read_uint(r, c.size as usize)?;
                            if v != 0 {
                                atom.track_uids.push(v);
                            }
                        }
                        _ => skip(r, c.size)?,
                    }
                }
            }
            ids::CHAPTER_ATOM => {
                let ca_end = r.stream_position()?.saturating_add(e.size);
                let child = parse_chapter_atom(
                    r,
                    ca_end,
                    metadata,
                    chapter_index,
                    chapter_uid_to_index,
                    depth + 1,
                )?;
                atom.children.push(child);
            }
            _ => skip(r, e.size)?,
        }
    }
    // Flat metadata view: only top-of-atom fields, keyed by the 1-based
    // index. `title` is the first non-empty display string (back-compat
    // with the pre-typed behaviour).
    metadata.push((
        format!("chapter:{index}:start_ms"),
        (atom.time_start_ns / 1_000_000).to_string(),
    ));
    if let Some(ns) = atom.time_end_ns {
        metadata.push((
            format!("chapter:{index}:end_ms"),
            (ns / 1_000_000).to_string(),
        ));
    }
    if let Some(t) = atom
        .displays
        .iter()
        .map(|d| &d.string)
        .find(|s| !s.is_empty())
    {
        metadata.push((format!("chapter:{index}:title"), t.clone()));
    }
    Ok(atom)
}

/// Parse one `EditionDisplay` master (Matroska v5 `0x4520`, staged
/// `post-rfc9559-elements.md`) into a typed [`EditionDisplay`]. Returns
/// `None` when the mandatory `EditionString` child (`minOccurs: 1`, no
/// default) is absent — a malformed master. Unlike `ChapterDisplay`
/// (whose empty `ChapString` rows the flat view always dropped), a
/// present-but-*empty* `EditionString` is kept: the schema does not
/// prohibit an empty string and there is no legacy flat-view behaviour
/// to preserve. Unknown children are skipped per the normal EBML rule.
fn parse_edition_display(r: &mut dyn ReadSeek, end: u64) -> Result<Option<EditionDisplay>> {
    let mut string: Option<String> = None;
    let mut languages: Vec<String> = Vec::new();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::EDITION_STRING => {
                let v = read_string(r, e.size as usize)?;
                // maxOccurs: 1 — first occurrence wins on a malformed
                // duplicate, mirroring the ChapString handling.
                if string.is_none() {
                    string = Some(v);
                }
            }
            ids::EDITION_LANGUAGE_IETF => {
                languages.push(read_string(r, e.size as usize)?);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(string.map(|string| EditionDisplay { string, languages }))
}

/// Parse one `ChapterDisplay` master into a typed [`ChapterDisplay`].
/// Returns `None` only when the master carries no (or an empty) `ChapString`
/// — an unusable row the flat view always dropped. `ChapLanguage` defaults
/// to `"eng"` per RFC 9559 §5.1.7.1.4.11.
fn parse_chapter_display(r: &mut dyn ReadSeek, end: u64) -> Result<Option<ChapterDisplay>> {
    let mut string: Option<String> = None;
    let mut language: Option<String> = None;
    let mut language_bcp47: Option<String> = None;
    let mut country: Option<String> = None;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CHAP_STRING => {
                let v = read_string(r, e.size as usize)?;
                if string.is_none() {
                    string = Some(v);
                }
            }
            ids::CHAP_LANGUAGE => language = Some(read_string(r, e.size as usize)?),
            ids::CHAP_LANGUAGE_BCP47 => language_bcp47 = Some(read_string(r, e.size as usize)?),
            ids::CHAP_COUNTRY => country = Some(read_string(r, e.size as usize)?),
            _ => skip(r, e.size)?,
        }
    }
    let string = match string {
        Some(s) if !s.is_empty() => s,
        _ => return Ok(None),
    };
    Ok(Some(ChapterDisplay {
        string,
        language: language.unwrap_or_else(|| "eng".to_string()),
        language_bcp47,
        country,
    }))
}

/// Parse one `ChapProcess` master (RFC 9559 §5.1.7.1.4.14) into a typed
/// [`ChapProcess`]. `ChapProcessCodecID` defaults to `0` (Matroska Script)
/// per §5.1.7.1.4.15; the private data and command payloads are surfaced
/// as raw bytes — the container never executes a chapter command.
fn parse_chap_process(r: &mut dyn ReadSeek, end: u64) -> Result<ChapProcess> {
    let mut proc = ChapProcess::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CHAP_PROCESS_CODEC_ID => proc.codec_id = read_uint(r, e.size as usize)?,
            ids::CHAP_PROCESS_PRIVATE => {
                proc.private = Some(crate::ebml::read_bytes(r, e.size as usize)?);
            }
            ids::CHAP_PROCESS_COMMAND => {
                let cc_end = r.stream_position()?.saturating_add(e.size);
                proc.commands.push(parse_chap_process_command(r, cc_end)?);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(proc)
}

/// Parse one `ChapProcessCommand` master (RFC 9559 §5.1.7.1.4.17) into a
/// typed [`ChapProcessCommand`]. `ChapProcessTime` defaults to `0` ("during
/// the whole chapter") when the (mandatory) element is absent; the
/// `ChapProcessData` payload is surfaced as raw bytes.
fn parse_chap_process_command(r: &mut dyn ReadSeek, end: u64) -> Result<ChapProcessCommand> {
    let mut cmd = ChapProcessCommand::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CHAP_PROCESS_TIME => cmd.time = read_uint(r, e.size as usize)?,
            ids::CHAP_PROCESS_DATA => cmd.data = crate::ebml::read_bytes(r, e.size as usize)?,
            _ => skip(r, e.size)?,
        }
    }
    Ok(cmd)
}

/// Parse an `Attachments` master element. Each `AttachedFile` surfaces in
/// two places: the flat `Demuxer::metadata` view (up to four keys per
/// attachment — `attachment:N:filename`, `attachment:N:mime_type`,
/// `attachment:N:size_bytes`, `attachment:N:description`), and the typed
/// [`MkvDemuxer::attachments`] accessor (full [`Attachment`] record with
/// the on-disk byte range of the `FileData` payload so callers can pull
/// the bytes on demand via [`MkvDemuxer::attachment_data`]).
///
/// File payloads are skipped via seek during the up-front walk so we don't
/// pull megabytes of data into memory just to expose a filename. Sizes are
/// reported from the `FileData` element header so the `size_bytes` value
/// is the on-disk size (no compression decoded).
fn parse_attachments(
    r: &mut dyn ReadSeek,
    end: u64,
    metadata: &mut Vec<(String, String)>,
    attachment_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    attachments: &mut Vec<Attachment>,
) -> Result<()> {
    let mut idx: u32 = 0;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::ATTACHED_FILE => {
                let af_end = r.stream_position()?.saturating_add(e.size);
                idx += 1;
                parse_attached_file(
                    r,
                    af_end,
                    metadata,
                    idx,
                    attachment_uid_to_index,
                    attachments,
                )?;
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

fn parse_attached_file(
    r: &mut dyn ReadSeek,
    end: u64,
    metadata: &mut Vec<(String, String)>,
    index: u32,
    attachment_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    attachments: &mut Vec<Attachment>,
) -> Result<()> {
    let mut filename: Option<String> = None;
    let mut mime: Option<String> = None;
    let mut description: Option<String> = None;
    let mut uid: u64 = 0;
    let mut data_offset: u64 = 0;
    let mut data_size: u64 = 0;
    let mut has_data = false;
    // Reclaimed DivX-font AttachedFile children (RFC 9559 Appendix
    // A.40..A.42). Read verbatim for faithful re-mux; the container assigns
    // them no playback semantics.
    let mut referral: Option<Vec<u8>> = None;
    let mut used_start_time: Option<u64> = None;
    let mut used_end_time: Option<u64> = None;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::FILE_NAME => filename = Some(read_string(r, e.size as usize)?),
            ids::FILE_MIME_TYPE => mime = Some(read_string(r, e.size as usize)?),
            ids::FILE_DESCRIPTION => description = Some(read_string(r, e.size as usize)?),
            ids::FILE_UID => {
                let v = read_uint(r, e.size as usize)?;
                if v != 0 {
                    uid = v;
                    attachment_uid_to_index.insert(v, index);
                }
            }
            ids::FILE_REFERRAL => {
                // Bounded allocation (`ebml::read_bytes` discipline): the
                // size is attacker-controlled — a forged value (or the
                // unknown-size sentinel, whose `as usize` cast exceeds
                // `isize::MAX`) must not reach `vec![0u8; n]`, which would
                // panic on capacity overflow before any read failed.
                // Fuzz-found 2026-08.
                referral = Some(crate::ebml::read_bytes(r, e.size as usize)?);
            }
            ids::FILE_USED_START_TIME => {
                used_start_time = Some(read_uint(r, e.size as usize)?);
            }
            ids::FILE_USED_END_TIME => {
                used_end_time = Some(read_uint(r, e.size as usize)?);
            }
            ids::FILE_DATA => {
                // Record the on-disk byte range of the payload before skipping
                // past it. `stream_position()` here is the byte right after
                // the `FileData` element's id+size header — i.e. the first
                // byte of the payload itself. `attachment_data` re-reads from
                // this offset on demand.
                data_offset = r.stream_position()?;
                data_size = e.size;
                has_data = true;
                skip(r, e.size)?;
            }
            _ => skip(r, e.size)?,
        }
    }
    if let Some(ref n) = filename
        && !n.is_empty()
    {
        metadata.push((format!("attachment:{index}:filename"), n.clone()));
    }
    if let Some(ref m) = mime
        && !m.is_empty()
    {
        metadata.push((format!("attachment:{index}:mime_type"), m.clone()));
    }
    if has_data {
        metadata.push((
            format!("attachment:{index}:size_bytes"),
            data_size.to_string(),
        ));
    }
    if let Some(ref d) = description
        && !d.is_empty()
    {
        metadata.push((format!("attachment:{index}:description"), d.clone()));
    }
    attachments.push(Attachment {
        index,
        filename: filename.unwrap_or_default(),
        mime_type: mime.unwrap_or_default(),
        description: description.unwrap_or_default(),
        uid,
        data_offset,
        data_size,
        referral,
        used_start_time,
        used_end_time,
    });
    Ok(())
}

/// One `Attachments\AttachedFile` (RFC 9559 §5.1.6) parsed from the
/// Segment.
///
/// Embedded fonts, cover art, lyrics, scripts, and other auxiliary files
/// can be packed into a Matroska/WebM file as attachments. The demuxer
/// walks the `Attachments` master up front, captures each attachment's
/// metadata (filename / MIME / description / UID) and the on-disk byte
/// range of its `FileData` payload, but does **not** read the payload
/// bytes — pulling a multi-megabyte font into RAM just to see its
/// filename would be wasteful. Use [`MkvDemuxer::attachment_data`] to
/// fetch the payload on demand.
///
/// Returned in segment order. The 1-based [`Attachment::index`] is the
/// same `N` used by the flat `attachment:N:*` metadata keys and by
/// `tag:attachment:N:<name>` Tag scopes, so a caller can correlate the
/// three views.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct Attachment {
    /// 1-based position of this attachment within the Segment's
    /// `Attachments` element. Matches the `N` in the corresponding
    /// `attachment:N:filename` / `attachment:N:mime_type` /
    /// `attachment:N:size_bytes` / `attachment:N:description` metadata
    /// keys and in any `tag:attachment:N:<name>` Tag scope.
    pub index: u32,
    /// `FileName` (RFC 9559 §5.1.6.2). Empty string when the attachment
    /// had no `FileName` child — spec marks it as mandatory but the
    /// demuxer tolerates the omission rather than rejecting the whole
    /// file.
    pub filename: String,
    /// `FileMimeType` (RFC 9559 §5.1.6.3). Empty string when absent.
    pub mime_type: String,
    /// `FileDescription` (RFC 9559 §5.1.6.1) — optional human-readable
    /// description of the attachment's contents. Empty string when
    /// absent.
    pub description: String,
    /// `FileUID` (RFC 9559 §5.1.6.5). `0` when the attachment had no
    /// `FileUID` child or the value was an explicit `0` (which the spec
    /// reserves as "not present"). Non-zero UIDs are what
    /// `Tags.Targets.TagAttachmentUID` references, and the demuxer uses
    /// them to map `tag:attachment:N:<name>` scopes back to this slot.
    pub uid: u64,
    /// Absolute byte offset of the `FileData` payload's first byte in
    /// the input stream. Combined with [`Attachment::data_size`], this is
    /// the byte range [`MkvDemuxer::attachment_data`] reads from.
    pub data_offset: u64,
    /// Length in bytes of the `FileData` payload as it sits on disk (no
    /// compression decoded). `0` when the attachment had no `FileData`
    /// child (which would be unusual — the spec marks the element as
    /// mandatory).
    pub data_size: u64,
    /// `FileReferral` (RFC 9559 Appendix A.40, binary) — a reclaimed
    /// legacy element carrying a binary value a track/codec can refer to
    /// when the attachment is needed. `None` when absent (the common
    /// case). Surfaced verbatim for faithful re-mux of historical DivX
    /// streams; the container does not interpret the bytes.
    pub referral: Option<Vec<u8>>,
    /// `FileUsedStartTime` (RFC 9559 Appendix A.41, uinteger) — a
    /// reclaimed Segment-Tick timestamp at which an optimized font
    /// attachment comes into context. `None` when absent. A present
    /// explicit `0` surfaces as `Some(0)` so a re-muxer reproduces it.
    pub used_start_time: Option<u64>,
    /// `FileUsedEndTime` (RFC 9559 Appendix A.42, uinteger) — a
    /// reclaimed Segment-Tick timestamp at which an optimized font
    /// attachment goes out of context. `None` when absent; present
    /// explicit `0` surfaces as `Some(0)`.
    pub used_end_time: Option<u64>,
}

/// Format a unix timestamp (seconds since 1970-01-01 UTC) as an ISO-8601 date.
/// Roughly ffprobe-compatible; ignores leap seconds.
fn format_iso8601(unix_secs: i64) -> String {
    let (y, m, d, hh, mm, ss) = civil_from_days_seconds(unix_secs);
    format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z", y, m, d, hh, mm, ss)
}

fn civil_from_days_seconds(unix_secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400) as u32;
    // Howard Hinnant's date algorithms — shift so that era 0 starts 0000-03-01.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    let hh = secs_of_day / 3600;
    let mm = (secs_of_day % 3600) / 60;
    let ss = secs_of_day % 60;
    (year, m, d, hh, mm, ss)
}

/// One Cues → CuePoint entry, denormalised to (track, time, cluster_offset)
/// where `cluster_offset` is a byte offset relative to the Segment payload
/// start (i.e. add it to `segment_data_start` to get an absolute file pos).
#[derive(Clone, Debug)]
struct CueEntry {
    track: u64,
    /// Timestamp in Matroska ticks (timecode_scale ns per tick).
    time: u64,
    cluster_offset: u64,
    /// `CueRelativePosition` (RFC 9559 §5.1.5.1.2.3) — byte offset of the
    /// referenced `SimpleBlock` / `BlockGroup` inside the Cluster, with `0`
    /// being the first possible position for an element inside that Cluster
    /// (i.e. immediately after the Cluster element's id+size header). `None`
    /// when the cue carried no `CueRelativePosition` child (legal — the
    /// element is optional, only `maxOccurs: 1`).
    relative_position: Option<u64>,
    /// `CueBlockNumber` (RFC 9559 §5.1.5.1.2.5) — the 1-based number of the
    /// referenced Block within the Cluster. Used by `seek_to` as a fallback
    /// when `relative_position` is absent: a file indexed by block number
    /// but not byte offset still seeks precisely to the right Block. `None`
    /// when the cue carried no `CueBlockNumber` child.
    block_number: Option<u64>,
}

/// One `Cues > CuePoint` (RFC 9559 §5.1.5.1) as it appears on disk,
/// preserving the full seek-index tree the flat seek path
/// ([`MkvDemuxer::seek_to`]) collapses.
///
/// Surfaced through [`MkvDemuxer::cue_points`] in document order. A
/// `CuePoint` pairs the absolute `CueTime` (§5.1.5.1.1) with one or more
/// `CueTrackPositions` (§5.1.5.1.2) — the spec marks the latter
/// `minOccurs: 1` with no `maxOccurs`, so a single seek timestamp can index
/// blocks on several tracks at once, and each entry is preserved here in
/// on-disk order.
///
/// Timestamps are in Segment Ticks (the file's `TimestampScale`,
/// §11.1) — the same raw unit the on-disk `CueTime` element carries —
/// not converted to microseconds, so a re-muxer reproduces the value
/// bit-exactly. Use the demuxer's `TimestampScale` (1 ms on our own muxer)
/// to convert.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CuePoint {
    /// `CueTime` (RFC 9559 §5.1.5.1.1, id `0xB3`) — absolute timestamp of
    /// the seek point in Segment Ticks. `minOccurs: 1`; defaults to `0`
    /// only if a malformed file omits it.
    pub time: u64,
    /// `CueTrackPositions` (RFC 9559 §5.1.5.1.2, id `0xB7`) entries for this
    /// seek point, in on-disk order. At least one is required by the spec;
    /// a malformed `CuePoint` with none surfaces as an empty `Vec`.
    pub track_positions: Vec<CueTrackPositions>,
}

/// One `Cues > CuePoint > CueTrackPositions` (RFC 9559 §5.1.5.1.2): the
/// position of a Block on one track at the parent [`CuePoint`]'s timestamp.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CueTrackPositions {
    /// `CueTrack` (RFC 9559 §5.1.5.1.2.1, id `0xF7`, `range: not 0`) — the
    /// track number this position is for.
    pub track: u64,
    /// `CueClusterPosition` (RFC 9559 §5.1.5.1.2.2, id `0xF1`) — the Segment
    /// Position (§16) of the Cluster containing the referenced Block. The
    /// spec marks it `minOccurs: 1`; `None` only when a malformed cue omits
    /// it (such an entry is dropped from the flat seek index but preserved
    /// here verbatim).
    pub cluster_position: Option<u64>,
    /// `CueRelativePosition` (RFC 9559 §5.1.5.1.2.3, id `0xF0`, `minver: 4`)
    /// — the relative byte position inside the Cluster of the referenced
    /// `SimpleBlock` / `BlockGroup`, `0` being the first possible element
    /// position. `None` when absent (`maxOccurs: 1`, optional).
    pub relative_position: Option<u64>,
    /// `CueDuration` (RFC 9559 §5.1.5.1.2.4, id `0xB2`, `minver: 4`) — the
    /// duration of the referenced Block in Segment Ticks. `None` when
    /// absent; per spec, absence means no cue-level duration is available
    /// (the track's `DefaultDuration` does not apply).
    pub duration: Option<u64>,
    /// `CueBlockNumber` (RFC 9559 §5.1.5.1.2.5, id `0x5378`, `range: not 0`)
    /// — the 1-based number of the Block within the referenced Cluster.
    /// `None` when absent (`maxOccurs: 1`, optional).
    pub block_number: Option<u64>,
    /// `CueCodecState` (RFC 9559 §5.1.5.1.2.6, id `0xEA`, `minver: 2`,
    /// default `0`) — the Segment Position of the Codec State for this cue;
    /// `0` (the spec default) means "taken from the initial `TrackEntry`".
    /// The default `0` is materialised on absence, mirroring how the typed
    /// surfaces elsewhere treat spec defaults.
    pub codec_state: u64,
    /// `CueReference` (RFC 9559 §5.1.5.1.2.7, id `0xDB`, `minver: 2`) — the
    /// Clusters containing Blocks the referenced Block depends on, in
    /// on-disk order. Empty when the cue carries none (the common case for
    /// keyframe cues, which by definition reference nothing).
    pub references: Vec<CueReference>,
}

/// One `Cues > CuePoint > CueTrackPositions > CueReference` (RFC 9559
/// §5.1.5.1.2.7): a reference to a Block the cue's Block depends on.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CueReference {
    /// `CueRefTime` (RFC 9559 §5.1.5.1.2.8, id `0x96`, `minOccurs: 1`) —
    /// the timestamp of the referenced Block in Segment Ticks. Defaults to
    /// `0` only if a malformed reference omits the mandatory element.
    pub ref_time: u64,
    /// `CueRefCluster` (RFC 9559 Appendix A.37 reclaimed, id `0x97`) — the
    /// Segment Position of the Cluster containing the referenced Block.
    /// `None` when absent.
    pub ref_cluster: Option<u64>,
    /// `CueRefNumber` (RFC 9559 Appendix A.38 reclaimed, id `0x535F`) — the
    /// number of the referenced Block in that Cluster. `None` when absent.
    pub ref_number: Option<u64>,
    /// `CueRefCodecState` (RFC 9559 Appendix A.39 reclaimed, id `0xEB`) —
    /// the Segment Position of the Codec State for the referenced element;
    /// `0` means "taken from the initial `TrackEntry`". `None` when absent
    /// (the reclaimed appendix lists no default, so absence is observable).
    pub ref_codec_state: Option<u64>,
}

fn parse_cues(
    r: &mut dyn ReadSeek,
    end: u64,
    out: &mut Vec<CueEntry>,
    typed: &mut Vec<CuePoint>,
) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            // Past the cap the rest of the index is stepped over: the
            // seek then works from the entries kept, as it would from a
            // sparser index.
            ids::CUE_POINT if typed.len() < MAX_CUE_POINTS => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                parse_cue_point(r, body_end, out, typed)?;
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// `CuePoint`s kept from one `Cues` element. An index is a few bytes
/// per entry on disk and several times that in memory, so the count —
/// not just the byte size — is bounded: four million entries is a cue
/// every second for a month and a half.
const MAX_CUE_POINTS: usize = 1 << 22;

/// `Seek` entries kept across the Segment's SeekHeads (the schema allows
/// two SeekHeads; real ones hold a handful of entries).
const MAX_SEEK_ENTRIES: usize = 1 << 16;

/// Cluster records ([`MkvDemuxer::cluster_records`]) and per-Cluster
/// CRC-32 checks kept. Both grow by one per Cluster read, and a stream
/// may never end (or may be nothing but empty Clusters), so past this
/// many the walk goes on without recording.
const MAX_CLUSTER_RECORDS: usize = 1 << 16;

/// Bytes of `EncryptedBlock` payload kept on the Cluster records.
const MAX_ENCRYPTED_BLOCK_BYTES: u64 = 16 << 20;

/// [`DamageEvent`]s kept; the count of all of them is
/// [`MkvDemuxer::damage_events_total`].
const MAX_DAMAGE_EVENTS: usize = 4096;

fn parse_cue_point(
    r: &mut dyn ReadSeek,
    end: u64,
    out: &mut Vec<CueEntry>,
    typed: &mut Vec<CuePoint>,
) -> Result<()> {
    let mut time: u64 = 0;
    let mut point = CuePoint::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CUE_TIME => {
                time = read_uint(r, e.size as usize)?;
                point.time = time;
            }
            ids::CUE_TRACK_POSITIONS => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                parse_cue_track_positions(r, body_end, time, out, &mut point.track_positions)?;
            }
            _ => skip(r, e.size)?,
        }
    }
    typed.push(point);
    Ok(())
}

fn parse_cue_track_positions(
    r: &mut dyn ReadSeek,
    end: u64,
    time: u64,
    out: &mut Vec<CueEntry>,
    typed: &mut Vec<CueTrackPositions>,
) -> Result<()> {
    let mut track: u64 = 0;
    let mut cluster_offset: Option<u64> = None;
    let mut relative_position: Option<u64> = None;
    let mut block_number: Option<u64> = None;
    let mut tp = CueTrackPositions::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CUE_TRACK => {
                track = read_uint(r, e.size as usize)?;
                tp.track = track;
            }
            ids::CUE_CLUSTER_POSITION => {
                let v = read_uint(r, e.size as usize)?;
                cluster_offset = Some(v);
                tp.cluster_position = Some(v);
            }
            ids::CUE_RELATIVE_POSITION => {
                let v = read_uint(r, e.size as usize)?;
                relative_position = Some(v);
                tp.relative_position = Some(v);
            }
            ids::CUE_DURATION => tp.duration = Some(read_uint(r, e.size as usize)?),
            ids::CUE_BLOCK_NUMBER => {
                let v = read_uint(r, e.size as usize)?;
                block_number = Some(v);
                tp.block_number = Some(v);
            }
            ids::CUE_CODEC_STATE => tp.codec_state = read_uint(r, e.size as usize)?,
            ids::CUE_REFERENCE => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                let reference = parse_cue_reference(r, body_end)?;
                tp.references.push(reference);
            }
            _ => skip(r, e.size)?,
        }
    }
    if let Some(off) = cluster_offset {
        out.push(CueEntry {
            track,
            time,
            cluster_offset: off,
            relative_position,
            block_number,
        });
    }
    // One entry per CuePoint is the common case: no room for four.
    if typed.capacity() == 0 {
        typed.reserve_exact(1);
    }
    typed.push(tp);
    Ok(())
}

fn parse_cue_reference(r: &mut dyn ReadSeek, end: u64) -> Result<CueReference> {
    let mut reference = CueReference::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CUE_REF_TIME => reference.ref_time = read_uint(r, e.size as usize)?,
            ids::CUE_REF_CLUSTER => reference.ref_cluster = Some(read_uint(r, e.size as usize)?),
            ids::CUE_REF_NUMBER => reference.ref_number = Some(read_uint(r, e.size as usize)?),
            ids::CUE_REF_CODEC_STATE => {
                reference.ref_codec_state = Some(read_uint(r, e.size as usize)?)
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(reference)
}

/// Best-effort scan of the byte range `[start, end)` looking for a top-level
/// Cues element whose header we can find intact. Used when the Cues element
/// appears after the last Cluster in the file (the common single-pass layout
/// when muxing in a single pass with index-at-end, and also what our own
/// muxer emits).
///
/// Unknown-size Clusters are walked element-by-element until a sibling
/// top-level element terminates them, so Cues that sit after an
/// unknown-size final Cluster are still found.
/// Follow one SeekHead entry (RFC 9559 §6.3) to a Top-Level master the
/// pre-Cluster walk never reached (the single-pass-mux layout stores
/// `Tags` / `Chapters` / `Attachments` / `Cues` after the Cluster run).
///
/// Trust-but-verify: the element header at the target must carry exactly
/// the ID the `SeekID` promised and a bounded body inside the Segment,
/// or the entry is ignored. The parse lands in *temporary* collections
/// that are merged only when the whole parse succeeds — a hostile or
/// stale SeekPosition can never leave partially-parsed state behind.
/// The caller restores the reader position afterwards.
#[allow(clippy::too_many_arguments)]
fn follow_seek_target(
    r: &mut dyn ReadSeek,
    id: u32,
    abs: u64,
    segment_data_end: u64,
    crc_status: &mut Vec<CrcStatus>,
    cues: &mut Vec<CueEntry>,
    cue_points: &mut Vec<CuePoint>,
    pending_tags: &mut Vec<RawTag>,
    metadata: &mut Vec<(String, String)>,
    chapter_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    edition_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    editions: &mut Vec<Edition>,
    attachment_uid_to_index: &mut std::collections::HashMap<u64, u32>,
    attachments: &mut Vec<Attachment>,
) -> Result<()> {
    r.seek(SeekFrom::Start(abs))?;
    let e = read_element_header(r)?;
    if e.id != id || e.size == VINT_UNKNOWN_SIZE {
        // The SeekID promise doesn't hold at the target (stale or hostile
        // index), or the body is unbounded and can't be safely parsed
        // out-of-line.
        return Ok(());
    }
    let body_start = r.stream_position()?;
    let end = body_start.saturating_add(e.size);
    if end > segment_data_end {
        return Ok(());
    }
    // Validate a leading CRC-32 like the in-line walk does, but merge the
    // status only when the parse below succeeds.
    let crc = validate_top_level_crc(r, e.id, body_start, end)?;
    match e.id {
        ids::CUES => {
            // Parsed into lists of their own and then moved: the lists
            // the demuxer keeps are allocated once, at their final
            // size (growing them in place left a process that opens
            // many large files with several times the memory).
            let mut tmp_cues = Vec::new();
            let mut tmp_points = Vec::new();
            parse_cues(r, end, &mut tmp_cues, &mut tmp_points)?;
            cues.extend(tmp_cues);
            cue_points.extend(tmp_points);
        }
        ids::TAGS => {
            let mut tmp = Vec::new();
            parse_tags(r, end, &mut tmp)?;
            pending_tags.extend(tmp);
        }
        ids::CHAPTERS => {
            // The chase only runs when no `Chapters` was parsed yet, so
            // fresh maps number editions / chapters from 1 exactly like
            // the in-line walk would have.
            let mut tmp_meta = Vec::new();
            let mut tmp_chap_map = std::collections::HashMap::new();
            let mut tmp_ed_map = std::collections::HashMap::new();
            let mut tmp_editions = Vec::new();
            parse_chapters_typed(
                r,
                end,
                &mut tmp_meta,
                &mut tmp_chap_map,
                &mut tmp_ed_map,
                &mut tmp_editions,
            )?;
            metadata.extend(tmp_meta);
            chapter_uid_to_index.extend(tmp_chap_map);
            edition_uid_to_index.extend(tmp_ed_map);
            editions.extend(tmp_editions);
        }
        ids::ATTACHMENTS => {
            let mut tmp_meta = Vec::new();
            let mut tmp_att_map = std::collections::HashMap::new();
            let mut tmp_atts = Vec::new();
            parse_attachments(r, end, &mut tmp_meta, &mut tmp_att_map, &mut tmp_atts)?;
            metadata.extend(tmp_meta);
            attachment_uid_to_index.extend(tmp_att_map);
            attachments.extend(tmp_atts);
        }
        _ => return Ok(()),
    }
    if let Some(status) = crc {
        crc_status.push(status);
    }
    Ok(())
}

fn scan_cues_from(
    r: &mut dyn ReadSeek,
    start: u64,
    end: u64,
    out: &mut Vec<CueEntry>,
    typed: &mut Vec<CuePoint>,
    crc_status: &mut Vec<CrcStatus>,
) -> Result<()> {
    r.seek(SeekFrom::Start(start))?;
    while r.stream_position()? < end {
        let pos = r.stream_position()?;
        let e = read_element_header(r)?;
        if e.id == ids::CUES {
            let body_start = r.stream_position()?;
            let body_end = if e.size == VINT_UNKNOWN_SIZE {
                end
            } else {
                body_start.saturating_add(e.size)
            };
            if body_end > end {
                r.seek(SeekFrom::Start(pos))?;
                return Ok(());
            }
            // Validate a leading CRC-32 child on the late-Cues path too
            // (RFC 9559 §6.2 — Cues SHOULD carry CRC-32 like every other
            // Top-Level master, and the muxer we ship does). The helper
            // rewinds the reader to `body_start` before returning, so
            // `parse_cues` proceeds unaffected — and if the leading child
            // happens to be a `CRC-32` rather than a `CuePoint`,
            // `parse_cues` skips it the same way the early-Cues path
            // does, since it tolerates unknown ids inside Cues.
            if e.size != VINT_UNKNOWN_SIZE
                && let Some(s) = validate_top_level_crc(r, ids::CUES, body_start, body_end)?
            {
                crc_status.push(s);
            }
            parse_cues(r, body_end, out, typed)?;
            return Ok(());
        }
        if e.size == VINT_UNKNOWN_SIZE {
            if e.id == ids::CLUSTER {
                // Walk cluster children until we meet a sibling top-level
                // element (another Cluster, Cues, Tags, ...). Push any
                // skip we can't interpret up to the parent loop's guard.
                if !walk_unknown_cluster(r, end)? {
                    return Ok(());
                }
                continue;
            }
            // Unknown-size, non-cluster element we can't interpret — stop.
            r.seek(SeekFrom::Start(pos))?;
            return Ok(());
        }
        let body_start = r.stream_position()?;
        let body_end = body_start.saturating_add(e.size);
        if body_end > end {
            r.seek(SeekFrom::Start(pos))?;
            return Ok(());
        }
        r.seek(SeekFrom::Start(body_end))?;
    }
    Ok(())
}

/// Walk the children of an unknown-size Cluster starting at the current
/// reader position. Returns `true` after positioning the reader on the
/// next top-level element (so the outer scan can continue from there) and
/// `false` if we hit EOF / end of segment before finding one. Any non-child
/// element id that's a valid Segment child terminates the walk.
fn walk_unknown_cluster(r: &mut dyn ReadSeek, end: u64) -> Result<bool> {
    while r.stream_position()? < end {
        let pos = r.stream_position()?;
        let e = match read_element_header(r) {
            Ok(v) => v,
            Err(_) => return Ok(false),
        };
        // Cluster children we know and can size correctly.
        let is_cluster_child = matches!(
            e.id,
            ids::TIMECODE
                | ids::SIMPLE_BLOCK
                | ids::BLOCK_GROUP
                | ids::BLOCK
                | ids::BLOCK_DURATION
                | ids::REFERENCE_BLOCK
                | ids::VOID
                | ids::CRC32
        );
        if !is_cluster_child {
            // Treat as a sibling of Cluster — rewind and let caller handle.
            r.seek(SeekFrom::Start(pos))?;
            return Ok(true);
        }
        if e.size == VINT_UNKNOWN_SIZE {
            // Unexpected inside a cluster; bail.
            return Ok(false);
        }
        let body_end = r.stream_position()?.saturating_add(e.size);
        if body_end > end {
            return Ok(false);
        }
        r.seek(SeekFrom::Start(body_end))?;
    }
    Ok(false)
}

fn parse_tracks(r: &mut dyn ReadSeek, end: u64, out: &mut Vec<TrackEntry>) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TRACK_ENTRY => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                let mut t = TrackEntry::default();
                parse_track_entry(r, body_end, &mut t)?;
                out.push(t);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

fn parse_track_entry(r: &mut dyn ReadSeek, end: u64, t: &mut TrackEntry) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TRACK_NUMBER => t.number = read_uint(r, e.size as usize)?,
            ids::TRACK_UID => t.uid = read_uint(r, e.size as usize)?,
            ids::TRACK_TYPE => t.track_type = read_uint(r, e.size as usize)?,
            ids::CODEC_ID => t.codec_id_string = read_string(r, e.size as usize)?,
            ids::CODEC_PRIVATE => t.codec_private = read_bytes(r, e.size as usize)?,
            ids::LANGUAGE => t.language = Some(read_string(r, e.size as usize)?),
            // Track identity strings (RFC 9559 §5.1.4.1.18 / .20 / .23). `Name`
            // and `CodecName` are utf-8; `LanguageBCP47` is an ASCII `string`.
            // Each is `maxOccurs: 1` and carries no spec default — absence stays
            // observable as `None` on the typed [`TrackIdentity`] surface.
            ids::NAME => t.name = Some(read_string(r, e.size as usize)?),
            ids::CODEC_NAME => t.codec_name = Some(read_string(r, e.size as usize)?),
            ids::LANGUAGE_BCP47 => t.language_bcp47 = Some(read_string(r, e.size as usize)?),
            // Track-selection / behaviour flags (RFC 9559 §5.1.4.1.4 / .5 / .12).
            // All three are 0-or-1 uintegers with spec default `1`; the on-disk
            // presence is preserved as `Some(_)` so the typed surface can
            // distinguish "writer was silent" (default `1` materialised) from
            // "writer explicitly cleared the flag" (`Some(0)`).
            ids::FLAG_ENABLED => t.flag_enabled = Some(read_uint(r, e.size as usize)?),
            ids::FLAG_DEFAULT => t.flag_default = Some(read_uint(r, e.size as usize)?),
            ids::FLAG_LACING => t.flag_lacing = Some(read_uint(r, e.size as usize)?),
            // `AttachmentLink` (RFC 9559 §5.1.4.1.24, `maxver: 3`). Range
            // "not 0" — a spec-illegal `0` is dropped so the typed surface
            // never reports a zero attachment UID. Collected as a list per
            // errata ID 8615 (the printed `maxOccurs: 1` is bogus; a
            // TrackEntry can reference several attachments).
            ids::ATTACHMENT_LINK => {
                let v = read_uint(r, e.size as usize)?;
                if v != 0 {
                    t.attachment_links.push(v);
                }
            }
            ids::AUDIO => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                parse_audio(r, body_end, t)?;
            }
            ids::VIDEO => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                parse_video(r, body_end, t)?;
            }
            ids::TRACK_OPERATION => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                let mut op = RawTrackOperation::default();
                parse_track_operation(r, body_end, &mut op)?;
                t.track_operation = Some(op);
            }
            ids::CONTENT_ENCODINGS => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                t.content_encodings = Some(parse_content_encodings(r, body_end)?);
            }
            ids::BLOCK_ADDITION_MAPPING => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                let mapping = parse_block_addition_mapping(r, body_end)?;
                t.block_addition_mappings.push(mapping);
            }
            // TrackTranslate (RFC 9559 §5.1.4.1.27) — the chapter-codec
            // track-mapping master. Unbounded, so we push each one in on-disk
            // order. A master missing its mandatory `TrackTranslateTrackID`
            // (binary) or `TrackTranslateCodec` (uinteger) is still surfaced
            // verbatim (empty bytes / `0` codec) so a caller inspecting a
            // malformed file sees what the writer emitted, mirroring the
            // tolerant `ChapterTranslate` parse.
            ids::TRACK_TRANSLATE => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                let tt = parse_track_translate(r, body_end)?;
                t.track_translates.push(tt);
            }
            // Reclaimed Appendix-A `TrackEntry`-level legacy elements (RFC 9559
            // Appendix A.19..A.23 + A.28..A.32). Each is surfaced verbatim onto
            // the [`TrackLegacy`] accumulator: the appendix gives no defaults
            // or ranges, so absence stays observable and no synthetic value is
            // materialised. `CodecInfoURL` / `CodecDownloadURL` / `TrackOverlay`
            // are unbounded and order-preserving (TrackOverlay's order is
            // load-bearing per A.23), so they accumulate in on-disk order; the
            // rest are singletons where a duplicate keeps the last on-disk value.
            ids::CODEC_SETTINGS => {
                t.legacy.codec_settings = Some(read_string(r, e.size as usize)?);
            }
            ids::CODEC_INFO_URL => {
                t.legacy
                    .codec_info_urls
                    .push(read_string(r, e.size as usize)?);
            }
            ids::CODEC_DOWNLOAD_URL => {
                t.legacy
                    .codec_download_urls
                    .push(read_string(r, e.size as usize)?);
            }
            ids::CODEC_DECODE_ALL => {
                t.legacy.decode_all = Some(read_uint(r, e.size as usize)?);
            }
            ids::MIN_CACHE => {
                t.legacy.min_cache = Some(read_uint(r, e.size as usize)?);
            }
            ids::MAX_CACHE => {
                t.legacy.max_cache = Some(read_uint(r, e.size as usize)?);
            }
            ids::TRACK_OFFSET => {
                t.legacy.track_offset = Some(read_int(r, e.size as usize)?);
            }
            ids::TRACK_OVERLAY => {
                t.legacy.track_overlays.push(read_uint(r, e.size as usize)?);
            }
            ids::TRICK_TRACK_UID => {
                t.legacy.trick_track_uid = Some(read_uint(r, e.size as usize)?);
            }
            ids::TRICK_TRACK_SEGMENT_UID => {
                t.legacy.trick_track_segment_uid = Some(read_bytes(r, e.size as usize)?);
            }
            ids::TRICK_TRACK_FLAG => {
                t.legacy.trick_track_flag = Some(read_uint(r, e.size as usize)?);
            }
            ids::TRICK_MASTER_TRACK_UID => {
                t.legacy.trick_master_track_uid = Some(read_uint(r, e.size as usize)?);
            }
            ids::TRICK_MASTER_TRACK_SEGMENT_UID => {
                t.legacy.trick_master_track_segment_uid = Some(read_bytes(r, e.size as usize)?);
            }
            // RFC 9559 §5.1.4.1.16 — maximum BlockAddID value the track's
            // Blocks may carry. Default 0 = "no BlockAdditions"; absence
            // and explicit 0 decode identically, so the raw field holds
            // the materialised value directly.
            ids::MAX_BLOCK_ADDITION_ID => t.max_block_addition_id = read_uint(r, e.size as usize)?,
            // Track timing (RFC 9559 §5.1.4.1.13..§5.1.4.1.15). `DefaultDuration`
            // and `DefaultDecodedFieldDuration` are nanosecond uintegers with a
            // "not 0" range — a malformed explicit `0` is dropped (treated as
            // absent) so the typed surface never reports a zero frame interval.
            // `TrackTimestampScale` is a float with range "> 0x0p+0"; a
            // non-finite or non-positive value is likewise dropped so it
            // can't poison the typed scale (which the demuxer otherwise folds
            // to the spec default `1.0`).
            ids::DEFAULT_DURATION => {
                let v = read_uint(r, e.size as usize)?;
                if v != 0 {
                    t.timing_raw.default_duration = Some(v);
                }
            }
            ids::DEFAULT_DECODED_FIELD_DURATION => {
                let v = read_uint(r, e.size as usize)?;
                if v != 0 {
                    t.timing_raw.default_decoded_field_duration = Some(v);
                }
            }
            ids::TRACK_TIMESTAMP_SCALE => {
                let v = read_float(r, e.size as usize)?;
                if v.is_finite() && v > 0.0 {
                    t.timing_raw.track_timestamp_scale = Some(v);
                }
            }
            // Codec timing in Matroska Ticks (= nanoseconds) — `CodecDelay`
            // (RFC 9559 §5.1.4.1.25) and `SeekPreRoll` (§5.1.4.1.26). Both are
            // plain `uinteger`s with spec default `0` and *no* "not 0" range,
            // so an explicit `0` is a legal value distinct from "absent": the
            // on-disk presence is preserved as `Some(_)` and the default is
            // materialised on the typed [`TrackCodecTiming`] builder instead.
            ids::CODEC_DELAY => {
                t.codec_timing_raw.0 = Some(read_uint(r, e.size as usize)?);
            }
            ids::SEEK_PRE_ROLL => {
                t.codec_timing_raw.1 = Some(read_uint(r, e.size as usize)?);
            }
            // Audience flags (RFC 9559 §5.1.4.1.6..§5.1.4.1.11). All six are
            // 0-or-1 uintegers; absence is captured as `None` so the typed
            // surface can distinguish "no element on disk" from "the writer
            // explicitly set 0". The `FlagForced` (§5.1.4.1.6) default of `0`
            // is materialised later, on the typed builder, so the raw record
            // stays a pure on-disk projection.
            ids::FLAG_FORCED => t.audience_flags_raw.forced = Some(read_uint(r, e.size as usize)?),
            ids::FLAG_HEARING_IMPAIRED => {
                t.audience_flags_raw.hearing_impaired = Some(read_uint(r, e.size as usize)?)
            }
            ids::FLAG_VISUAL_IMPAIRED => {
                t.audience_flags_raw.visual_impaired = Some(read_uint(r, e.size as usize)?)
            }
            ids::FLAG_TEXT_DESCRIPTIONS => {
                t.audience_flags_raw.text_descriptions = Some(read_uint(r, e.size as usize)?)
            }
            ids::FLAG_ORIGINAL => {
                t.audience_flags_raw.original = Some(read_uint(r, e.size as usize)?)
            }
            ids::FLAG_COMMENTARY => {
                t.audience_flags_raw.commentary = Some(read_uint(r, e.size as usize)?)
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse a `ContentEncodings` master (RFC 9559 §5.1.4.1.31) into the typed
/// [`ContentEncodings`]. Each `ContentEncoding` child is decoded into a
/// [`ContentEncoding`]; the list is then sorted by **descending**
/// `ContentEncodingOrder` so iterating it is the spec-mandated decode order
/// (§5.1.4.1.31.2: start with the highest order, work down).
///
/// Parse-only: the compression/encryption *settings* are surfaced, but no
/// frame is ever decompressed or decrypted here.
fn parse_content_encodings(r: &mut dyn ReadSeek, end: u64) -> Result<ContentEncodings> {
    let mut encodings: Vec<ContentEncoding> = Vec::new();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CONTENT_ENCODING => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                encodings.push(parse_content_encoding(r, body_end)?);
            }
            _ => skip(r, e.size)?,
        }
    }
    // Stable-sort by descending order so equal-order entries keep on-disk
    // order. The spec says order MUST be unique within a ContentEncodings,
    // but a stable sort tolerates a malformed duplicate gracefully.
    encodings.sort_by_key(|e| std::cmp::Reverse(e.order));
    Ok(ContentEncodings { encodings })
}

/// Parse one `ContentEncoding` master (RFC 9559 §5.1.4.1.31.1).
///
/// `ContentEncodingType` (§5.1.4.1.31.4) selects whether the
/// `ContentCompression` or `ContentEncryption` child is the meaningful one:
/// type 0 → compression, type 1 → encryption. The spec requires the
/// matching child be present and the other absent, but we tolerate either
/// by keying off the type and defaulting a missing compression to zlib /
/// missing encryption to "not encrypted" per the element defaults.
fn parse_content_encoding(r: &mut dyn ReadSeek, end: u64) -> Result<ContentEncoding> {
    let mut order: u64 = 0; // §5.1.4.1.31.2 default
    let mut scope: u64 = ids::CONTENT_ENCODING_SCOPE_BLOCK; // §5.1.4.1.31.3 default 0x1
    let mut enc_type: u64 = ids::CONTENT_ENCODING_TYPE_COMPRESSION; // §5.1.4.1.31.4 default 0
    let mut comp: Option<(u64, Vec<u8>)> = None;
    let mut encr: Option<(u64, Vec<u8>, Option<u64>, ContentSigning)> = None;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CONTENT_ENCODING_ORDER => order = read_uint(r, e.size as usize)?,
            ids::CONTENT_ENCODING_SCOPE => scope = read_uint(r, e.size as usize)?,
            ids::CONTENT_ENCODING_TYPE => enc_type = read_uint(r, e.size as usize)?,
            ids::CONTENT_COMPRESSION => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                comp = Some(parse_content_compression(r, body_end)?);
            }
            ids::CONTENT_ENCRYPTION => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                encr = Some(parse_content_encryption(r, body_end)?);
            }
            _ => skip(r, e.size)?,
        }
    }
    let transform = if enc_type == ids::CONTENT_ENCODING_TYPE_ENCRYPTION {
        let (algo, key_id, mode, signing) = encr.unwrap_or((
            ids::CONTENT_ENC_ALGO_NONE,
            Vec::new(),
            None,
            ContentSigning::default(),
        ));
        ContentEncodingTransform::Encryption {
            algo: ContentEncAlgo::from_raw(algo),
            key_id,
            aes_cipher_mode: mode.map(AesCipherMode::from_raw),
            signing,
        }
    } else {
        // Type 0 (compression) and any unknown type fall through to the
        // compression branch with the §5.1.4.1.31.6 default algo (zlib).
        let (algo, settings) = comp.unwrap_or((ids::CONTENT_COMP_ALGO_ZLIB, Vec::new()));
        ContentEncodingTransform::Compression {
            algo: ContentCompAlgo::from_raw(algo),
            settings,
        }
    };
    Ok(ContentEncoding {
        order,
        scope: ContentEncodingScope(scope),
        transform,
    })
}

/// Parse a `ContentCompression` master (RFC 9559 §5.1.4.1.31.5) into
/// `(ContentCompAlgo, ContentCompSettings)`.
fn parse_content_compression(r: &mut dyn ReadSeek, end: u64) -> Result<(u64, Vec<u8>)> {
    let mut algo: u64 = ids::CONTENT_COMP_ALGO_ZLIB; // §5.1.4.1.31.6 default 0
    let mut settings: Vec<u8> = Vec::new();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CONTENT_COMP_ALGO => algo = read_uint(r, e.size as usize)?,
            ids::CONTENT_COMP_SETTINGS => settings = read_bytes(r, e.size as usize)?,
            _ => skip(r, e.size)?,
        }
    }
    Ok((algo, settings))
}

/// Parse a `ContentEncryption` master (RFC 9559 §5.1.4.1.31.8) into
/// `(ContentEncAlgo, ContentEncKeyID, AESSettingsCipherMode, ContentSigning)`.
/// The cipher mode is read from the nested `ContentEncAESSettings` master; the
/// reclaimed signing quartet (Appendix A.33..A.36) sits directly inside the
/// `ContentEncryption` master as four direct children.
fn parse_content_encryption(
    r: &mut dyn ReadSeek,
    end: u64,
) -> Result<(u64, Vec<u8>, Option<u64>, ContentSigning)> {
    let mut algo: u64 = ids::CONTENT_ENC_ALGO_NONE; // §5.1.4.1.31.9 default 0
    let mut key_id: Vec<u8> = Vec::new();
    let mut cipher_mode: Option<u64> = None;
    let mut signing = ContentSigning::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::CONTENT_ENC_ALGO => algo = read_uint(r, e.size as usize)?,
            ids::CONTENT_ENC_KEY_ID => key_id = read_bytes(r, e.size as usize)?,
            ids::CONTENT_ENC_AES_SETTINGS => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                cipher_mode = parse_aes_settings(r, body_end)?;
            }
            // Reclaimed content-signing quartet (Appendix A.33..A.36). The
            // appendix defines no defaults, so each element surfaces verbatim
            // and absence stays `None`.
            ids::CONTENT_SIGNATURE => signing.signature = Some(read_bytes(r, e.size as usize)?),
            ids::CONTENT_SIG_KEY_ID => signing.key_id = Some(read_bytes(r, e.size as usize)?),
            ids::CONTENT_SIG_ALGO => signing.algo = Some(read_uint(r, e.size as usize)?),
            ids::CONTENT_SIG_HASH_ALGO => signing.hash_algo = Some(read_uint(r, e.size as usize)?),
            _ => skip(r, e.size)?,
        }
    }
    Ok((algo, key_id, cipher_mode, signing))
}

/// Parse a `ContentEncAESSettings` master (RFC 9559 §5.1.4.1.31.11) and
/// return its `AESSettingsCipherMode` (§5.1.4.1.31.12), if present.
fn parse_aes_settings(r: &mut dyn ReadSeek, end: u64) -> Result<Option<u64>> {
    let mut mode: Option<u64> = None;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::AES_SETTINGS_CIPHER_MODE => mode = Some(read_uint(r, e.size as usize)?),
            _ => skip(r, e.size)?,
        }
    }
    Ok(mode)
}

/// Parse `TrackOperation` (RFC 9559 §5.1.4.1.30): a virtual track built
/// from other tracks via `TrackCombinePlanes` (3D plane combining) and/or
/// `TrackJoinBlocks` (block timeline joining).
fn parse_track_operation(r: &mut dyn ReadSeek, end: u64, op: &mut RawTrackOperation) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TRACK_COMBINE_PLANES => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                parse_combine_planes(r, body_end, op)?;
            }
            ids::TRACK_JOIN_BLOCKS => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                parse_join_blocks(r, body_end, op)?;
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse `TrackCombinePlanes` (RFC 9559 §5.1.4.1.30.1) — a list of
/// `TrackPlane` masters, each carrying a `TrackPlaneUID` + `TrackPlaneType`.
fn parse_combine_planes(r: &mut dyn ReadSeek, end: u64, op: &mut RawTrackOperation) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TRACK_PLANE => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                let mut uid: Option<u64> = None;
                // Default per Table 20 / §5.1.4.1.30.4: absent type means 0
                // (left eye), but we only keep it when a UID is present.
                let mut plane_type: u64 = ids::TRACK_PLANE_TYPE_LEFT_EYE;
                while r.stream_position()? < body_end {
                    let ce = read_element_header(r)?;
                    match ce.id {
                        ids::TRACK_PLANE_UID => uid = Some(read_uint(r, ce.size as usize)?),
                        ids::TRACK_PLANE_TYPE => plane_type = read_uint(r, ce.size as usize)?,
                        _ => skip(r, ce.size)?,
                    }
                }
                // TrackPlaneUID is mandatory (minOccurs=1) and "not 0"; a
                // plane without one is malformed and dropped.
                if let Some(u) = uid
                    && u != 0
                {
                    op.planes.push((u, plane_type));
                }
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse `TrackJoinBlocks` (RFC 9559 §5.1.4.1.30.5) — a list of
/// `TrackJoinUID`s naming tracks whose Blocks are joined into this one.
fn parse_join_blocks(r: &mut dyn ReadSeek, end: u64, op: &mut RawTrackOperation) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TRACK_JOIN_UID => {
                let u = read_uint(r, e.size as usize)?;
                // "not 0" per §5.1.4.1.30.6.
                if u != 0 {
                    op.join_uids.push(u);
                }
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse one `BlockAdditionMapping` master (RFC 9559 §5.1.4.1.17) into the
/// typed [`BlockAdditionMapping`]. `BlockAddIDType` (§5.1.4.1.17.3) has
/// spec default `0` (codec-defined) which is materialised here so an empty
/// mapping master decodes to a fully-typed "codec-defined" record;
/// `BlockAddIDValue` / `BlockAddIDName` / `BlockAddIDExtraData` carry no
/// defaults (`maxOccurs == 1`, no `default:` clause) so they stay
/// `Option<…>` and an absent child surfaces as `None`. Unknown children
/// are skipped — forward-compat with future schema extensions.
fn parse_block_addition_mapping(r: &mut dyn ReadSeek, end: u64) -> Result<BlockAdditionMapping> {
    let mut value: Option<u64> = None;
    let mut name: Option<String> = None;
    // §5.1.4.1.17.3 default is `0` (codec-defined): "If BlockAddIDType is
    // 0, the BlockAddIDValue and corresponding BlockAddID values MUST be 1."
    let mut addid_type: u64 = 0;
    let mut extra_data: Option<Vec<u8>> = None;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::BLOCK_ADD_ID_VALUE => value = Some(read_uint(r, e.size as usize)?),
            ids::BLOCK_ADD_ID_NAME => name = Some(read_string(r, e.size as usize)?),
            ids::BLOCK_ADD_ID_TYPE => addid_type = read_uint(r, e.size as usize)?,
            ids::BLOCK_ADD_ID_EXTRA_DATA => extra_data = Some(read_bytes(r, e.size as usize)?),
            _ => skip(r, e.size)?,
        }
    }
    Ok(BlockAdditionMapping {
        value,
        name,
        addid_type,
        extra_data,
    })
}

/// Parse a `BlockAdditions` master (RFC 9559 §5.1.3.5.2) into a list of
/// typed [`BlockAddition`]s, in on-disk `BlockMore` order.
///
/// Per-child handling:
///
/// * `BlockAddID` (§5.1.3.5.2.3) defaults to `1` (codec-defined) when the
///   child is absent — `minOccurs: 1` plus a `default:` clause means an
///   omitted element is assumed at its default.
/// * A `BlockMore` with no `BlockAdditional` child is dropped — the
///   payload is mandatory (§5.1.3.5.2.2, `minOccurs: 1`, no default), so
///   there is nothing to surface.
/// * A `BlockAddID` of `0` is dropped — the spec ranges the element as
///   "not 0".
/// * A `BlockMore` whose `BlockAddID` repeats an earlier sibling's is
///   dropped, keeping the first occurrence — §5.1.3.5.2.3's usage note
///   makes id uniqueness within one `BlockAdditions` a MUST, so a later
///   duplicate is the invalid one.
/// * Unknown children are skipped (forward-compat).
fn parse_block_additions(r: &mut dyn ReadSeek, end: u64) -> Result<Vec<BlockAddition>> {
    let mut out: Vec<BlockAddition> = Vec::new();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::BLOCK_MORE => {
                let bm_end = r.stream_position()?.saturating_add(e.size);
                // §5.1.3.5.2.3 default: BlockAddID = 1 (codec-defined).
                let mut id: u64 = 1;
                let mut data: Option<Vec<u8>> = None;
                while r.stream_position()? < bm_end {
                    let c = read_element_header(r)?;
                    match c.id {
                        ids::BLOCK_ADD_ID => id = read_uint(r, c.size as usize)?,
                        ids::BLOCK_ADDITIONAL => data = Some(read_bytes(r, c.size as usize)?),
                        _ => skip(r, c.size)?,
                    }
                }
                if let Some(data) = data
                    && id != 0
                    && !out.iter().any(|a| a.id == id)
                {
                    out.push(BlockAddition { id, data });
                }
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(out)
}

/// Parse a `Slices` master (RFC 9559 Appendix A.5, id `0x8E`) into its
/// `TimeSlice` (A.6, id `0xE8`) children, appending each to `out` in
/// on-disk order. Each `TimeSlice` folds the five reclaimed per-lace
/// timing fields (A.7..A.11). A `TimeSlice` that carried none of them
/// still surfaces (an empty record) so a re-mux can preserve the element
/// count. Non-`TimeSlice` children of `Slices` are skipped.
fn parse_slices(r: &mut dyn ReadSeek, end: u64, out: &mut Vec<TimeSlice>) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::TIME_SLICE => {
                let ts_end = r.stream_position()?.saturating_add(e.size);
                let mut ts = TimeSlice::default();
                while r.stream_position()? < ts_end {
                    let c = read_element_header(r)?;
                    match c.id {
                        ids::LACE_NUMBER => ts.lace_number = Some(read_uint(r, c.size as usize)?),
                        ids::FRAME_NUMBER => ts.frame_number = Some(read_uint(r, c.size as usize)?),
                        ids::TIME_SLICE_BLOCK_ADDITION_ID => {
                            ts.block_addition_id = Some(read_uint(r, c.size as usize)?)
                        }
                        ids::DELAY => ts.delay = Some(read_uint(r, c.size as usize)?),
                        ids::SLICE_DURATION => {
                            ts.slice_duration = Some(read_uint(r, c.size as usize)?)
                        }
                        _ => skip(r, c.size)?,
                    }
                }
                out.push(ts);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse a `ReferenceFrame` master (RFC 9559 Appendix A.12, id `0xC8`)
/// into its `ReferenceOffset` (A.13, id `0xC9`) and `ReferenceTimestamp`
/// (A.14, id `0xCA`) uinteger children. Any other child is skipped.
fn parse_reference_frame(r: &mut dyn ReadSeek, end: u64) -> Result<ReferenceFrame> {
    let mut rf = ReferenceFrame::default();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::REFERENCE_OFFSET => rf.reference_offset = Some(read_uint(r, e.size as usize)?),
            ids::REFERENCE_TIMESTAMP => {
                rf.reference_timestamp = Some(read_uint(r, e.size as usize)?)
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(rf)
}

/// Parse a `SilentTracks` master (RFC 9559 Appendix A.1, id `0x5854`) into
/// its `SilentTrackNumber` (A.2, id `0x58D7`) values in on-disk order. Any
/// other child element is skipped.
fn parse_silent_tracks(r: &mut dyn ReadSeek, end: u64) -> Result<Vec<u64>> {
    let mut out: Vec<u64> = Vec::new();
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::SILENT_TRACK_NUMBER => out.push(read_uint(r, e.size as usize)?),
            _ => skip(r, e.size)?,
        }
    }
    Ok(out)
}

fn parse_audio(r: &mut dyn ReadSeek, end: u64, t: &mut TrackEntry) -> Result<()> {
    // Materialise the typed staging record on first call. An `Audio` master
    // with no children still surfaces a record so the typed builder
    // ([`build_typed_track_audio`]) can fold the §5.1.4.1.29.1 / .3 defaults
    // (`SamplingFrequency = 8000.0`, `Channels = 1`); the existing flat
    // `t.sample_rate` / `t.channels` / `t.bit_depth` legacy fields keep
    // their previous semantics so non-typed callers don't regress.
    // ChannelPositions (RFC 9559 Appendix A.27) is a reclaimed Audio child
    // surfaced on `TrackLegacy`; stage it locally so it can be written back
    // after the `t.audio_raw` borrow below is released.
    let mut channel_positions: Option<Vec<u8>> = None;
    let raw = t.audio_raw.get_or_insert_with(RawTrackAudio::default);
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::SAMPLING_FREQUENCY => {
                let v = read_float(r, e.size as usize)?;
                raw.sampling_frequency = Some(v);
                t.sample_rate = v;
            }
            ids::OUTPUT_SAMPLING_FREQUENCY => {
                raw.output_sampling_frequency = Some(read_float(r, e.size as usize)?);
            }
            ids::CHANNELS => {
                let v = read_uint(r, e.size as usize)?;
                raw.channels = Some(v);
                t.channels = v;
            }
            ids::BIT_DEPTH => {
                let v = read_uint(r, e.size as usize)?;
                raw.bit_depth = Some(v);
                t.bit_depth = v;
            }
            ids::CHANNEL_POSITIONS => {
                channel_positions = Some(read_bytes(r, e.size as usize)?);
            }
            // Emphasis (Matroska v5 0x52F1, staged
            // post-rfc9559-elements.md): mandatory-but-defaulted `0`.
            // Kept raw so the typed surface can distinguish an explicit
            // on-disk `0` from the materialised default.
            ids::EMPHASIS => {
                raw.emphasis = Some(read_uint(r, e.size as usize)?);
            }
            _ => skip(r, e.size)?,
        }
    }
    if let Some(cp) = channel_positions {
        t.legacy.channel_positions = Some(cp);
    }
    Ok(())
}

/// Parse one `DocTypeExtension` master (RFC 8794 §11.2.9) from the EBML
/// header. Returns `Some` only when both mandatory children are present and
/// valid: `DocTypeExtensionName` (§11.2.10, string, `minOccurs: 1`, length
/// `>0`) and `DocTypeExtensionVersion` (§11.2.11, uinteger, `minOccurs: 1`,
/// range "not 0"). A malformed extension missing either mandatory child — or
/// carrying an empty name / zero version — is dropped rather than surfaced,
/// since the spec makes both load-bearing (the name is the lookup key, the
/// version selects the element set). Unknown children are skipped
/// (forward-compat).
fn parse_doc_type_extension(r: &mut dyn ReadSeek, end: u64) -> Result<Option<DocTypeExtension>> {
    let mut name: Option<String> = None;
    let mut version: Option<u64> = None;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::DOC_TYPE_EXTENSION_NAME => name = Some(read_string(r, e.size as usize)?),
            ids::DOC_TYPE_EXTENSION_VERSION => version = Some(read_uint(r, e.size as usize)?),
            _ => skip(r, e.size)?,
        }
    }
    match (name, version) {
        // Both mandatory children present, name non-empty, version "not 0".
        (Some(n), Some(v)) if !n.is_empty() && v != 0 => Ok(Some(DocTypeExtension {
            name: n,
            version: v,
        })),
        _ => Ok(None),
    }
}

fn parse_video(r: &mut dyn ReadSeek, end: u64, t: &mut TrackEntry) -> Result<()> {
    // The `Video` master was seen. Materialise the spec defaults for
    // FlagInterlaced (§5.1.4.1.28.1, default 0 = undetermined) and
    // FieldOrder (§5.1.4.1.28.2, default 2 = undetermined); explicit
    // children below override them.
    let mut flag_interlaced: u64 = ids::FLAG_INTERLACED_UNDETERMINED;
    let mut field_order: u64 = ids::FIELD_ORDER_UNDETERMINED;
    // Geometry quartet (RFC 9559 §5.1.4.1.28.8..§5.1.4.1.28.14):
    // PixelCrop* defaults are `0` per §5.1.4.1.28.8..11; DisplayUnit
    // default is `0` per §5.1.4.1.28.14 (pixels). DisplayWidth /
    // DisplayHeight have no fixed default — the spec ranges them as
    // "not 0", so a `0` here means "absent from file" and the typed
    // surface will fall back to the §5.1.4.1.28.12 / .13 derived defaults
    // (only valid when DisplayUnit == 0).
    let mut crop_top: u64 = 0;
    let mut crop_bottom: u64 = 0;
    let mut crop_left: u64 = 0;
    let mut crop_right: u64 = 0;
    let mut display_width: u64 = 0;
    let mut display_height: u64 = 0;
    let mut display_unit: u64 = ids::DISPLAY_UNIT_PIXELS;
    // StereoMode (§5.1.4.1.28.3, default 0 = mono). A `Video` master with
    // no explicit `StereoMode` decodes to `Mono` on the typed surface.
    let mut stereo_mode: u64 = ids::STEREO_MODE_MONO;
    // OldStereoMode (§5.1.4.1.28.5, id 0x53B9, maxver 2). No spec default is
    // materialised — stays `None` unless the legacy element is physically
    // present, because a modern file has no `OldStereoMode` at all.
    let mut old_stereo_mode: Option<u64> = None;
    // AlphaMode (§5.1.4.1.28.4, default 0 = none).
    let mut alpha_mode: u64 = ids::ALPHA_MODE_NONE;
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::PIXEL_WIDTH => t.width = read_uint(r, e.size as usize)?,
            ids::PIXEL_HEIGHT => t.height = read_uint(r, e.size as usize)?,
            ids::FLAG_INTERLACED => flag_interlaced = read_uint(r, e.size as usize)?,
            ids::FIELD_ORDER => field_order = read_uint(r, e.size as usize)?,
            ids::STEREO_MODE => stereo_mode = read_uint(r, e.size as usize)?,
            ids::OLD_STEREO_MODE => old_stereo_mode = Some(read_uint(r, e.size as usize)?),
            ids::ALPHA_MODE => alpha_mode = read_uint(r, e.size as usize)?,
            ids::GAMMA_VALUE => {
                // RFC 9559 Appendix A.25 — reclaimed Video gamma value.
                t.legacy.gamma_value = Some(read_float(r, e.size as usize)?);
            }
            ids::FRAME_RATE => {
                // RFC 9559 Appendix A.26 — reclaimed informational fps.
                t.legacy.frame_rate = Some(read_float(r, e.size as usize)?);
            }
            ids::ASPECT_RATIO_TYPE => {
                // Reclaimed Appendix A.24 element — no spec default; surface only
                // when the file actually carries it.
                t.aspect_ratio_type_raw = Some(read_uint(r, e.size as usize)?)
            }
            ids::UNCOMPRESSED_FOURCC => {
                // 4-byte binary FourCC (§5.1.4.1.28.15). Preserve verbatim;
                // the typed `fourcc()` accessor rejects payloads whose length
                // isn't exactly 4.
                t.uncompressed_fourcc_raw = Some(read_bytes(r, e.size as usize)?)
            }
            ids::PIXEL_CROP_TOP => crop_top = read_uint(r, e.size as usize)?,
            ids::PIXEL_CROP_BOTTOM => crop_bottom = read_uint(r, e.size as usize)?,
            ids::PIXEL_CROP_LEFT => crop_left = read_uint(r, e.size as usize)?,
            ids::PIXEL_CROP_RIGHT => crop_right = read_uint(r, e.size as usize)?,
            ids::DISPLAY_WIDTH => display_width = read_uint(r, e.size as usize)?,
            ids::DISPLAY_HEIGHT => display_height = read_uint(r, e.size as usize)?,
            ids::DISPLAY_UNIT => display_unit = read_uint(r, e.size as usize)?,
            ids::COLOUR => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                // Spec defaults — set up front so an empty `Colour` master
                // still surfaces the §5.1.4.1.28.17 / §5.1.4.1.28.26 /
                // §5.1.4.1.28.27 default `2`s and the §5.1.4.1.28.23..
                // §5.1.4.1.28.25 default `0`s. `parse_colour` overrides only
                // the children the file actually carries.
                let mut c = RawColour {
                    matrix_coefficients: 2,
                    transfer_characteristics: 2,
                    primaries: 2,
                    chroma_siting_horz: ids::CHROMA_SITING_UNSPECIFIED,
                    chroma_siting_vert: ids::CHROMA_SITING_UNSPECIFIED,
                    range: ids::COLOUR_RANGE_UNSPECIFIED,
                    bits_per_channel: 0,
                    ..Default::default()
                };
                parse_colour(r, body_end, &mut c)?;
                t.colour_raw = Some(c);
            }
            ids::PROJECTION => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                // Spec defaults — `ProjectionType` defaults to 0 (rectangular)
                // per §5.1.4.1.28.42; the three pose floats default to
                // 0x0p+0 per §5.1.4.1.28.44..46. `parse_projection` overrides
                // only the children the file actually carries, so an empty
                // `Projection` master surfaces an identity rectangular
                // projection.
                let mut p = RawProjection {
                    projection_type_raw: ids::PROJECTION_TYPE_RECTANGULAR,
                    ..Default::default()
                };
                parse_projection(r, body_end, &mut p)?;
                t.projection_raw = Some(p);
            }
            _ => skip(r, e.size)?,
        }
    }
    t.interlacing_raw = Some((flag_interlaced, field_order));
    t.geometry_raw = Some((
        crop_top,
        crop_bottom,
        crop_left,
        crop_right,
        display_width,
        display_height,
        display_unit,
    ));
    t.stereo_mode_raw = Some(stereo_mode);
    t.old_stereo_mode_raw = old_stereo_mode;
    t.alpha_mode_raw = Some(alpha_mode);
    Ok(())
}

/// Parse the `Video > Colour` master (RFC 9559 §5.1.4.1.28.16). `c` is
/// pre-populated by `parse_video` with the spec defaults for every
/// child that has one — this routine overrides only the children the file
/// actually carries, so an empty `Colour` master surfaces exactly the spec
/// defaults.
fn parse_colour(r: &mut dyn ReadSeek, end: u64, c: &mut RawColour) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::MATRIX_COEFFICIENTS => c.matrix_coefficients = read_uint(r, e.size as usize)?,
            ids::BITS_PER_CHANNEL => c.bits_per_channel = read_uint(r, e.size as usize)?,
            ids::CHROMA_SUBSAMPLING_HORZ => {
                c.chroma_subsampling_horz = Some(read_uint(r, e.size as usize)?)
            }
            ids::CHROMA_SUBSAMPLING_VERT => {
                c.chroma_subsampling_vert = Some(read_uint(r, e.size as usize)?)
            }
            ids::CB_SUBSAMPLING_HORZ => {
                c.cb_subsampling_horz = Some(read_uint(r, e.size as usize)?)
            }
            ids::CB_SUBSAMPLING_VERT => {
                c.cb_subsampling_vert = Some(read_uint(r, e.size as usize)?)
            }
            ids::CHROMA_SITING_HORZ => c.chroma_siting_horz = read_uint(r, e.size as usize)?,
            ids::CHROMA_SITING_VERT => c.chroma_siting_vert = read_uint(r, e.size as usize)?,
            ids::COLOUR_RANGE => c.range = read_uint(r, e.size as usize)?,
            ids::TRANSFER_CHARACTERISTICS => {
                c.transfer_characteristics = read_uint(r, e.size as usize)?
            }
            ids::PRIMARIES => c.primaries = read_uint(r, e.size as usize)?,
            ids::MAX_CLL => c.max_cll = Some(read_uint(r, e.size as usize)?),
            ids::MAX_FALL => c.max_fall = Some(read_uint(r, e.size as usize)?),
            ids::MASTERING_METADATA => {
                let body_end = r.stream_position()?.saturating_add(e.size);
                let mut m = MasteringMetadata::default();
                parse_mastering_metadata(r, body_end, &mut m)?;
                c.mastering_metadata = Some(m);
            }
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse the `Colour > MasteringMetadata` master (RFC 9559
/// §5.1.4.1.28.30..§5.1.4.1.28.40). Each sub-element is independently
/// optional — the spec does not require any of them to appear together.
fn parse_mastering_metadata(
    r: &mut dyn ReadSeek,
    end: u64,
    m: &mut MasteringMetadata,
) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::PRIMARY_R_CHROMATICITY_X => {
                m.primary_r_chromaticity_x = Some(read_float(r, e.size as usize)?)
            }
            ids::PRIMARY_R_CHROMATICITY_Y => {
                m.primary_r_chromaticity_y = Some(read_float(r, e.size as usize)?)
            }
            ids::PRIMARY_G_CHROMATICITY_X => {
                m.primary_g_chromaticity_x = Some(read_float(r, e.size as usize)?)
            }
            ids::PRIMARY_G_CHROMATICITY_Y => {
                m.primary_g_chromaticity_y = Some(read_float(r, e.size as usize)?)
            }
            ids::PRIMARY_B_CHROMATICITY_X => {
                m.primary_b_chromaticity_x = Some(read_float(r, e.size as usize)?)
            }
            ids::PRIMARY_B_CHROMATICITY_Y => {
                m.primary_b_chromaticity_y = Some(read_float(r, e.size as usize)?)
            }
            ids::WHITE_POINT_CHROMATICITY_X => {
                m.white_point_chromaticity_x = Some(read_float(r, e.size as usize)?)
            }
            ids::WHITE_POINT_CHROMATICITY_Y => {
                m.white_point_chromaticity_y = Some(read_float(r, e.size as usize)?)
            }
            ids::LUMINANCE_MAX => m.luminance_max = Some(read_float(r, e.size as usize)?),
            ids::LUMINANCE_MIN => m.luminance_min = Some(read_float(r, e.size as usize)?),
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

/// Parse the `Video > Projection` master (RFC 9559 §5.1.4.1.28.41). `p` is
/// pre-populated by `parse_video` with the spec defaults for every child
/// that has one — this routine overrides only the children the file actually
/// carries. Unknown elements are skipped (forward-compat).
fn parse_projection(r: &mut dyn ReadSeek, end: u64, p: &mut RawProjection) -> Result<()> {
    while r.stream_position()? < end {
        let e = read_element_header(r)?;
        match e.id {
            ids::PROJECTION_TYPE => p.projection_type_raw = read_uint(r, e.size as usize)?,
            ids::PROJECTION_PRIVATE => p.private = Some(read_bytes(r, e.size as usize)?),
            ids::PROJECTION_POSE_YAW => p.pose_yaw = read_float(r, e.size as usize)?,
            ids::PROJECTION_POSE_PITCH => p.pose_pitch = read_float(r, e.size as usize)?,
            ids::PROJECTION_POSE_ROLL => p.pose_roll = read_float(r, e.size as usize)?,
            _ => skip(r, e.size)?,
        }
    }
    Ok(())
}

// --- Demuxer state machine ------------------------------------------------

#[derive(Clone, Copy)]
enum ClusterState {
    /// Not inside a cluster; the next read must start with a Cluster header.
    Idle,
    /// Inside a Cluster, reading children. `body_end` is where the cluster
    /// ends. `body_start` is the absolute file offset of the byte right
    /// after the Cluster's id+size header — used as the dedup key on
    /// [`MkvDemuxer::cluster_records`] so a `Position` / `PrevSize` child
    /// seen during the walk attaches to the correct record even when a
    /// back-then-forward seek re-enters the same Cluster.
    InCluster {
        body_start: u64,
        body_end: u64,
        cluster_timecode: i64,
        /// The Cluster used the unknown-size VINT: it ends at the next
        /// Top-Level (or Root-Level) element, and `body_end` is only the
        /// input length measured so far — re-measured when the walk
        /// reaches it, so a file that is still being written keeps
        /// yielding Blocks.
        unknown_size: bool,
    },
}

/// One de-laced packet waiting in the demuxer's output queue, paired with
/// the per-Block side channels that must surface alongside it when it is
/// returned by `next_packet`:
///
/// * `additions` — the Block's `BlockAdditions` (RFC 9559 §5.1.3.5.2).
///   `None` for `SimpleBlock` packets (the element only exists on
///   `BlockGroup`) and for Blocks that carried no additions. Shared via
///   `Arc` because every frame de-laced from one Block shares the Block's
///   single `BlockAdditions` master.
/// * `meta` — the non-`Block` `BlockGroup` children (`ReferenceBlock` /
///   `ReferencePriority` / `CodecState` / `DiscardPadding` plus the
///   reclaimed Appendix-A children). Same sharing rule.
struct QueuedPacket {
    packet: Packet,
    additions: Option<std::sync::Arc<Vec<BlockAddition>>>,
    meta: Option<std::sync::Arc<BlockGroupMeta>>,
    /// `Some` when the packet was synthesised by TrackOperation
    /// application (RFC 9559 §18.8) rather than read from its own track's
    /// Block — see [`MkvDemuxer::virtual_packet_origin`].
    origin: Option<VirtualPacketOrigin>,
}

/// Matroska / WebM demuxer.
///
/// Constructed via [`open`] (returning a boxed [`Demuxer`] trait object,
/// the common path used by the container registry) or [`open_typed`]
/// (returning this struct directly so consumers can call typed accessors
/// like [`MkvDemuxer::tags`] that the trait does not expose).
pub struct MkvDemuxer {
    input: Box<crate::bufio::BufInput>,
    /// The parsed EBML header (RFC 8794 §11.2) — `DocType`, the version trio,
    /// and any `DocTypeExtension` declarations. See [`MkvDemuxer::ebml_header`].
    ebml_header: EbmlHeader,
    streams: Vec<StreamInfo>,
    track_index_by_number: std::collections::HashMap<u64, u32>,
    /// Reverse of `track_index_by_number`: stream index → MKV TrackNumber.
    track_number_by_index: Vec<u64>,
    /// Byte offset of the Segment payload start (immediately after the
    /// Segment element's header). Cue `cluster_offset` values are relative
    /// to this position.
    segment_data_start: u64,
    segment_data_end: u64,
    cluster_state: ClusterState,
    /// De-laced packets waiting to be returned by
    /// [`Demuxer::next_packet`], each carried as a [`QueuedPacket`]
    /// record pairing the `Packet` with its per-Block side channels.
    out_queue: std::collections::VecDeque<QueuedPacket>,
    time_base: TimeBase,
    metadata: Vec<(String, String)>,
    duration_micros: i64,
    /// `Segment\Info\Duration` (RFC 9559 §5.1.2.10) in Segment Ticks,
    /// when present. Used only to place the first Cues-less seek probe
    /// (interpolation needs a Timestamp for the Segment end); never
    /// trusted for a landing.
    segment_duration_ticks: Option<u64>,
    /// Cue index entries, sorted by (track, time). Empty if the file has
    /// no Cues element — `seek_to` returns `Error::Unsupported` in that
    /// case.
    cues: Vec<CueEntry>,
    /// Typed `Cues > CuePoint` tree (RFC 9559 §5.1.5.1) in document order —
    /// see [`MkvDemuxer::cue_points`]. Preserves the full per-CuePoint
    /// sub-element set the denormalised `cues` seek index collapses. Empty
    /// when the file has no `Cues` element.
    cue_points: Vec<CuePoint>,
    /// Nanoseconds per Matroska timecode tick (the Segment\Info\TimecodeScale
    /// value, defaulted to 1_000_000 when absent).
    timecode_scale_ns: u64,
    /// Linked-Segment Info metadata (RFC 9559 §5.1.2.1..§5.1.2.8) — see
    /// [`MkvDemuxer::segment_linking`]. Empty (all-`None`) for the common
    /// standalone Segment.
    segment_linking: SegmentLinking,
    /// Typed `Tags\Tag` collection (RFC 9559 §5.1.8.1) — see
    /// [`MkvDemuxer::tags`].
    tags: Vec<Tag>,
    /// Typed `Chapters\EditionEntry` tree (RFC 9559 §5.1.7) — see
    /// [`MkvDemuxer::chapters`]. Empty when the file carries no
    /// `Chapters` element.
    editions: Vec<Edition>,
    /// Typed `Attachments\AttachedFile` list (RFC 9559 §5.1.6) — see
    /// [`MkvDemuxer::attachments`]. Empty when the file carries no
    /// `Attachments` element. Each entry records the on-disk byte range
    /// of its `FileData` payload so [`MkvDemuxer::attachment_data`] can
    /// pull it on demand without paying for it at open time.
    attachments: Vec<Attachment>,
    /// Typed `SeekHead\Seek` index (RFC 9559 §5.1.1) in document order —
    /// see [`MkvDemuxer::seek_entries`]. Empty when the file carries no
    /// `SeekHead` element. Accumulates entries from both SeekHeads when a
    /// file uses the `maxOccurs: 2` two-SeekHead layout (§6.3).
    seek_entries: Vec<SeekEntry>,
    /// Per-Top-Level-element `CRC-32` validation results (RFC 8794
    /// §11.3.1) — see [`MkvDemuxer::crc_status`]. Holds both the up-front
    /// statuses captured for `Info` / `Tracks` / `Tags` / `Cues` /
    /// `Chapters` / `Attachments` / `SeekHead` at open time **and** the
    /// statuses captured per `Cluster` as the demuxer first encounters each
    /// one through [`MkvDemuxer::next_packet`] / [`Demuxer::seek_to`]. The
    /// element id distinguishes the two (e.g. [`ids::CLUSTER`] for the
    /// per-Cluster checks).
    crc_status: Vec<CrcStatus>,
    /// Body-start offsets of Cluster elements whose `CRC-32` child has
    /// already been validated and recorded in [`Self::crc_status`]. Used
    /// to dedup the per-Cluster check across the multiple code paths that
    /// open a Cluster (the legacy `advance()` walk and the Cue-driven
    /// [`Self::apply_cue_relative_position`]) and across repeated visits
    /// to the same Cluster (a back-then-forward seek lands on the same
    /// Cluster more than once). Membership keyed by the absolute file
    /// offset of the Cluster's *body* (the byte after its id+size header).
    validated_cluster_starts: std::collections::HashSet<u64>,
    /// Per-stream `TrackOperation` (RFC 9559 §5.1.4.1.30), indexed by
    /// stream index. `None` for tracks that aren't virtual tracks — see
    /// [`MkvDemuxer::track_operations`].
    track_operations: Vec<Option<TrackOperation>>,
    /// Whether TrackOperation application (RFC 9559 §18.8) is enabled —
    /// see [`MkvDemuxer::set_apply_track_operations`]. Off by default:
    /// virtual tracks are then only *described* (via
    /// [`MkvDemuxer::track_operations`]) and yield no synthesised packets.
    apply_track_operations: bool,
    /// Per-source-stream list of virtual-track references that consume the
    /// source's Blocks when application is enabled, indexed by source
    /// stream index and precomputed at open from `track_operations`. Each
    /// entry is the [`VirtualPacketOrigin`] the synthesised copy will
    /// carry. Order within a source's list: virtual tracks by ascending
    /// stream index; within one `TrackOperation`, `TrackCombinePlanes`
    /// references before `TrackJoinBlocks` references, each in on-disk
    /// order. Unresolved (dangling-UID) and self-referential entries are
    /// not consumers — there is nothing to copy from / no distinct stream
    /// to copy to.
    virtual_consumers: Vec<Vec<VirtualPacketOrigin>>,
    /// The [`VirtualPacketOrigin`] of the most recently returned packet —
    /// `Some` only when that packet was synthesised by TrackOperation
    /// application. See [`MkvDemuxer::virtual_packet_origin`].
    last_virtual_origin: Option<VirtualPacketOrigin>,
    /// Per-stream `ContentEncodings` (RFC 9559 §5.1.4.1.31), indexed by
    /// stream index. `None` for tracks with no encodings — see
    /// [`MkvDemuxer::content_encodings`].
    content_encodings: Vec<Option<ContentEncodings>>,
    /// Per-stream Header-Stripping prefix (RFC 9559 §5.1.4.1.31.6 algo 3,
    /// §5.1.4.1.31.7), indexed by stream index. When a track's *entire*
    /// Block-scoped `ContentEncodings` chain is composed only of
    /// Header-Stripping compressions, this holds the bytes to prepend to
    /// every de-laced frame so emitted packets carry the original frame
    /// data. Empty `Vec` when there is nothing to prepend (the common case,
    /// or when the chain contains a step this container can't undo — zlib /
    /// encryption — in which case packets pass through encoded). See
    /// [`compute_header_strip_prefix`].
    header_strip_prefixes: Vec<Vec<u8>>,
    /// Streams carried under `V_PRORES`, whose Blocks hold a ProRes
    /// frame without its `frame_size` / `frame_identifier` head — see
    /// [`crate::codec_id::prores_frame_from_block`].
    prores_streams: Vec<bool>,
    /// Per-stream `VideoInterlacing` (RFC 9559 §5.1.4.1.28.1 +
    /// §5.1.4.1.28.2), indexed by stream index. `None` for non-video tracks
    /// and for video tracks whose `TrackEntry` carried no `Video` master —
    /// see [`MkvDemuxer::video_interlacing`].
    video_interlacings: Vec<Option<VideoInterlacing>>,
    /// Per-stream `VideoGeometry` (RFC 9559 §5.1.4.1.28.8..§5.1.4.1.28.14)
    /// — the `PixelCrop{Top,Bottom,Left,Right}` window plus the
    /// `DisplayWidth` / `DisplayHeight` / `DisplayUnit` render-size triple —
    /// indexed by stream index. `None` for non-video tracks and for video
    /// tracks whose `TrackEntry` carried no `Video` master. See
    /// [`MkvDemuxer::video_geometry`].
    video_geometries: Vec<Option<VideoGeometry>>,
    /// Per-stream `VideoColour` (RFC 9559 §5.1.4.1.28.16) — the chroma /
    /// range / transfer / primaries description plus the SMPTE 2086 mastering
    /// metadata — indexed by stream index. `None` for non-video tracks and
    /// for video tracks whose `Video` master carried no `Colour` child. See
    /// [`MkvDemuxer::video_colour`].
    video_colours: Vec<Option<VideoColour>>,
    /// Per-stream `StereoMode` (RFC 9559 §5.1.4.1.28.3) — the single-track
    /// stereo-3D packing — indexed by stream index. `None` for non-video
    /// tracks and for video tracks whose `TrackEntry` carried no `Video`
    /// master; the spec default `0` ([`StereoMode::Mono`]) is materialised
    /// for a `Video` master with no explicit child. See
    /// [`MkvDemuxer::video_stereo_mode`].
    video_stereo_modes: Vec<Option<StereoMode>>,
    /// Per-stream `OldStereoMode` (RFC 9559 §5.1.4.1.28.5, id `0x53B9`) — the
    /// legacy libmatroska-bug stereo-3D mode — indexed by stream index. `None`
    /// unless the legacy element was physically on disk (no spec default is
    /// materialised). Kept distinct from `video_stereo_modes` because the
    /// value spaces are incompatible (§18.10). See
    /// [`MkvDemuxer::video_old_stereo_mode`].
    video_old_stereo_modes: Vec<Option<OldStereoMode>>,
    /// Per-stream `Projection` (RFC 9559 §5.1.4.1.28.41) — the spherical /
    /// VR-video projection plus the yaw / pitch / roll pose triple —
    /// indexed by stream index. `None` for non-video tracks and for video
    /// tracks whose `Video` master carried no `Projection` child. See
    /// [`MkvDemuxer::video_projection`].
    video_projections: Vec<Option<Projection>>,
    /// Per-stream `AlphaMode` (RFC 9559 §5.1.4.1.28.4) — whether the track
    /// carries WebM-style alpha data in a `BlockAdditional` (`BlockAddID=1`).
    /// `None` for non-video tracks and for video tracks whose `TrackEntry`
    /// carried no `Video` master; the spec default `0` ([`AlphaMode::None`])
    /// is materialised for a `Video` master with no explicit child. See
    /// [`MkvDemuxer::video_alpha_mode`].
    video_alpha_modes: Vec<Option<AlphaMode>>,
    /// Per-stream `AspectRatioType` (RFC 9559 Appendix A.24, reclaimed),
    /// indexed by stream index. `None` when the file did not carry the
    /// element — the reclaimed appendix specifies no default. See
    /// [`MkvDemuxer::video_aspect_ratio_type`].
    video_aspect_ratio_types: Vec<Option<u64>>,
    /// Per-stream `UncompressedFourCC` (RFC 9559 §5.1.4.1.28.15) — the
    /// 4-byte FourCC identifying the uncompressed pixel layout, only
    /// meaningful when `CodecID == "V_UNCOMPRESSED"`. `None` when the
    /// element was absent. See [`MkvDemuxer::video_uncompressed_fourcc`].
    video_uncompressed_fourccs: Vec<Option<UncompressedFourCC>>,
    /// Per-stream `BlockAdditionMapping`s (RFC 9559 §5.1.4.1.17), indexed
    /// by stream index. Empty `Vec` for tracks that carry no
    /// `BlockAdditionMapping` child (the common case — the element only
    /// appears on tracks that use `BlockAdditional` to extend their
    /// on-disk format). See [`MkvDemuxer::block_addition_mappings`].
    block_addition_mappings: Vec<Vec<BlockAdditionMapping>>,
    /// Per-stream `TrackTranslate`s (RFC 9559 §5.1.4.1.27), indexed by stream
    /// index. Empty `Vec` for tracks with no chapter-codec mapping (the
    /// common case). See [`MkvDemuxer::track_translates`].
    track_translates: Vec<Vec<TrackTranslate>>,
    /// Per-stream reclaimed Appendix-A `TrackLegacy` records (RFC 9559
    /// Appendix A.19..A.23 + A.28..A.32), indexed by stream index. `None` for
    /// a track that carried none of the legacy elements (the common case for
    /// a modern file). See [`MkvDemuxer::track_legacy`].
    track_legacy: Vec<Option<TrackLegacy>>,
    /// Per-stream `MaxBlockAdditionID` (RFC 9559 §5.1.4.1.16), indexed
    /// by stream index, spec default `0` materialised — see
    /// [`MkvDemuxer::max_block_addition_id`].
    max_block_addition_ids: Vec<u64>,
    /// The `BlockAdditions` attached to the most recently returned
    /// packet — see [`MkvDemuxer::block_additions`]. `None` when that
    /// packet's Block carried none (or no packet has been returned yet,
    /// or a seek invalidated it).
    last_block_additions: Option<std::sync::Arc<Vec<BlockAddition>>>,
    /// The non-`Block` `BlockGroup` children (`ReferenceBlock`,
    /// `ReferencePriority`, `CodecState`, `DiscardPadding`) attached to the
    /// most recently returned packet — see
    /// [`MkvDemuxer::block_group_meta`]. `None` for packets from a
    /// `SimpleBlock` or a `BlockGroup` that carried only the `Block` (and
    /// possibly `BlockAdditions` / `BlockDuration`).
    last_block_group_meta: Option<std::sync::Arc<BlockGroupMeta>>,
    /// Per-stream [`TrackAudienceFlags`] (RFC 9559 §5.1.4.1.6..§5.1.4.1.11),
    /// indexed by stream index. Every track surfaces a record — `FlagForced`
    /// has a spec default of `0` and the §minver-4 flags carry no default
    /// (absence shows as `None` on the typed surface, observable through
    /// [`TrackAudienceFlags::hearing_impaired`] et al.). See
    /// [`MkvDemuxer::track_audience_flags`].
    track_audience_flags: Vec<TrackAudienceFlags>,
    /// Per-stream [`TrackAudio`] (RFC 9559 §5.1.4.1.29), indexed by stream
    /// index. `Some(...)` for tracks whose `TrackEntry` carried an `Audio`
    /// sub-master (typically every `TrackType::Audio` track); `None`
    /// otherwise (video / subtitle / button tracks and the pathological
    /// case of an audio track with no `Audio` master). See
    /// [`MkvDemuxer::track_audio`].
    track_audio: Vec<Option<TrackAudio>>,
    /// Per-stream [`TrackTiming`] (RFC 9559 §5.1.4.1.13..§5.1.4.1.15),
    /// indexed by stream index. One record per track — `DefaultDuration`,
    /// `DefaultDecodedFieldDuration`, and `TrackTimestampScale` folded
    /// together. See [`MkvDemuxer::track_timing`].
    track_timing: Vec<TrackTiming>,
    /// Per-stream [`TrackCodecTiming`] (RFC 9559 §5.1.4.1.25 + §5.1.4.1.26),
    /// indexed by stream index. One record per track — `CodecDelay` and
    /// `SeekPreRoll` folded together. See [`MkvDemuxer::track_codec_timing`].
    track_codec_timing: Vec<TrackCodecTiming>,
    /// Per-stream [`TrackIdentity`] (RFC 9559 §5.1.4.1.18 / .19 / .20 / .23 /
    /// .4 / .5 / .12 / .24), indexed by stream index. One record per track —
    /// `Name`, `CodecName`, the language pair, the three selection flags, and
    /// `AttachmentLink` folded together. See [`MkvDemuxer::track_identity`].
    track_identity: Vec<TrackIdentity>,
    /// Per-Cluster typed records (RFC 9559 §5.1.3.2 / §5.1.3.3 —
    /// `Position` / `PrevSize`), appended in first-encounter order as
    /// the demuxer opens each Cluster through [`Demuxer::next_packet`]
    /// or [`Demuxer::seek_to`]. See [`MkvDemuxer::cluster_records`].
    cluster_records: Vec<ClusterRecord>,
    /// Reverse index keyed by [`ClusterRecord::body_offset`] —
    /// position in [`Self::cluster_records`]. Lets the demuxer set
    /// `Position` / `PrevSize` on the right record when the child
    /// element is seen mid-walk, and dedups repeat opens (a
    /// back-then-forward seek revisits the same Cluster — the second
    /// open finds the record already present and reuses it instead of
    /// pushing a duplicate row).
    cluster_record_by_offset: std::collections::HashMap<u64, usize>,
    /// `true` when constructed via [`open_resilient`] /
    /// [`open_resilient_typed`] — a parse error in the Cluster stream
    /// triggers a resynchronisation scan instead of failing
    /// [`Demuxer::next_packet`]. See [`MkvDemuxer::is_resilient`].
    resilient: bool,
    /// Every recovery performed so far — open-time master skips first,
    /// then stream-time resyncs in the order they happened. See
    /// [`MkvDemuxer::damage_events`].
    damage_events: Vec<DamageEvent>,
    /// Progress guard for the resync scanner: the next scan starts at or
    /// after this offset, so repeated failures can never re-match the
    /// same bytes and loop.
    resync_floor: u64,
    /// Absolute offset of the first `Cluster` element header — the anchor
    /// for the Cues-less seek ([`MkvDemuxer::seek_cueless`] bisection,
    /// [`MkvDemuxer::seek_by_cluster_scan`] linear fallback). `None` for
    /// a legal zero-Cluster (metadata-only) Segment — the schema gives
    /// `Cluster` no `minOccurs` — in which case `next_packet` reports a
    /// clean `Error::Eof` and every seek path returns `Error::Unsupported`.
    first_cluster_offset: Option<u64>,
    /// Strategy the most recent successful `seek_to` used; see
    /// [`MkvDemuxer::seek_strategy`].
    last_seek_strategy: Option<SeekStrategy>,
    /// The Segment used the unknown-size VINT — the RFC 9559 §23.2 live
    /// stream shape. Together with "no SeekHead, no Cues" it is the
    /// §23.2 non-seekable signal the strict path honours.
    segment_unknown_size: bool,
    /// `TrackUID` → stream-index map, kept from the open-time walk so a
    /// mid-stream `Tags` element (RFC 9559 §23.2 live tagging) resolves
    /// its `TagTrackUID` scopes exactly like the open-time one.
    track_uid_to_index: std::collections::HashMap<u64, u32>,
    /// `ChapterUID` → 1-based chapter-index map (see above).
    chapter_uid_to_index: std::collections::HashMap<u64, u32>,
    /// `FileUID` → 1-based attachment-index map (see above).
    attachment_uid_to_index: std::collections::HashMap<u64, u32>,
    /// `EditionUID` → 1-based edition-index map (see above).
    edition_uid_to_index: std::collections::HashMap<u64, u32>,
    /// The flat-metadata entries contributed by the most recent `Tags`
    /// element — removed and re-added when a mid-stream `Tags` resets
    /// the tag state per RFC 9559 §23.2.
    tag_metadata_entries: Vec<(String, String)>,
    /// 0-based index of the Segment (EBML Document) the Cluster walk is
    /// in — see [`MkvDemuxer::current_segment`].
    segment_index: usize,
    /// One record per EBML Document met so far — see
    /// [`MkvDemuxer::segments`].
    segments: Vec<SegmentRecord>,
    /// Timestamp mapping of the Segment being read onto the first
    /// Segment's timeline; `None` while reading the first Segment (its
    /// ticks are the stream time base as they are).
    chain: Option<ChainState>,
    /// The first Segment's walk context, saved when the walk moves on to
    /// a chained Segment so seeks and index audits (which address the
    /// first Segment) can put it back.
    first_segment: Option<Box<SegmentCtx>>,
    /// A Root-Level position that was probed for a chained document and
    /// held something else — not probed again.
    chain_refused_at: Option<u64>,
    /// Per-stream Matroska `CodecID` string and `TrackType` of the first
    /// Segment, the identity a chained Segment's tracks are matched on.
    stream_track_identity: Vec<(String, u64)>,
    /// Per-stream `DefaultDuration` (RFC 9559 §5.1.4.1.13) in
    /// nanoseconds for the Segment being read.
    default_duration_ns: Vec<Option<u64>>,
    /// Furthest packet end (`pts + duration`) handed out so far, in the
    /// stream time base — where a chained Segment's timeline starts.
    max_end_out: i64,
    /// Bumped each time a chained Segment changed a stream's parameters —
    /// see [`MkvDemuxer::stream_params_generation`].
    stream_params_generation: u64,
    /// Offset of the unfinished element the last `next_packet` stopped
    /// in front of — see [`MkvDemuxer::incomplete_tail`].
    incomplete_tail: Option<u64>,
    /// `next_packet` has reported that the input stops short of the
    /// Segment's stated end; cleared by a seek.
    cut_reported: bool,
    /// Clusters of the first Segment met so far — by the Cues-less
    /// seek's probes and by the packet walk — keyed by (Timestamp,
    /// offset of the Element ID), each with the key of the Cluster that
    /// follows it when that is known. A later Cues-less seek starts
    /// from these instead of searching the file again. Bounded by
    /// [`MAX_CLUSTER_MAP`].
    cluster_map: std::collections::BTreeMap<(u64, u64), KnownCluster>,
    /// The Cluster the packet walk is in (offset of its Element ID, end
    /// of its body when sized), until its Timestamp is read.
    walk_cluster: Option<(u64, Option<u64>)>,
    /// Clusters the packet walk has passed since the last Cues-less
    /// seek, in walk order; the flag says the entry follows the one
    /// before it in the file (no seek in between). Appending here keeps
    /// the walk cheap; a Cues-less seek folds the log into
    /// `cluster_map`. Only kept for a file without Cues, and bounded by
    /// [`MAX_CLUSTER_MAP`].
    walk_log: Vec<(ClusterProbe, bool)>,
    /// The next logged Cluster follows the previous log entry.
    walk_contiguous: bool,
    /// Per-stream `CodecDelay` (RFC 9559 §5.1.4.1.25) in this Segment's
    /// ticks, rounded to nearest: what §11.2 subtracts from every Block
    /// timestamp of the track.
    codec_delay_ticks: Vec<i64>,
    /// `true`: packets carry the Block timestamps as written — see
    /// [`MkvDemuxer::set_timestamps_as_written`].
    timestamps_as_written: bool,
    /// Landing rule of `seek_to` — see [`MkvDemuxer::set_seek_precision`].
    seek_precision: SeekPrecision,
    /// Per-stream "the consumer reads this stream" flags from
    /// [`Demuxer::set_active_streams`]; `None` until the hint is given
    /// (every stream is read).
    active_streams: Option<Vec<bool>>,
    /// Every recovery performed, including those past the
    /// [`MAX_DAMAGE_EVENTS`] kept in `damage_events`.
    damage_events_total: u64,
    /// `EncryptedBlock` payload bytes held on the Cluster records.
    encrypted_bytes_kept: u64,
    /// Bytes of Cluster body read for CRC-32 checks so far.
    crc_bytes_checked: u64,
}

/// One Segment (EBML Document) of the input — see
/// [`MkvDemuxer::segments`].
///
/// A Matroska file is one EBML Document or an EBML Stream of several
/// concatenated ones (RFC 9559 §4.5, RFC 8794 §9); RFC 9559 §23.2 names
/// concatenated Segments as the livestreaming shape that allows a change
/// of codec parameters or resolution mid-stream. The demuxer reads them
/// as one continuous packet sequence: each later Segment's timestamps
/// are converted from its own `TimestampScale` into the stream time base
/// (the first Segment's scale) and shifted to start where the previous
/// Segment ended.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub struct SegmentRecord {
    document_offset: u64,
    data_offset: u64,
    unknown_size: bool,
    timestamp_scale_ns: u64,
    start_ns: u64,
    duration_ns: Option<u64>,
    track_map: Vec<(u64, Option<u32>)>,
}

impl SegmentRecord {
    /// Absolute offset of the document's EBML Header.
    pub fn document_offset(&self) -> u64 {
        self.document_offset
    }

    /// Absolute offset of the first byte of the Segment's data (the
    /// origin of its Segment Positions, RFC 9559 §16).
    pub fn data_offset(&self) -> u64 {
        self.data_offset
    }

    /// The Segment element used the unknown-size VINT (RFC 9559 §23.2).
    pub fn unknown_size(&self) -> bool {
        self.unknown_size
    }

    /// `Info\TimestampScale` of this Segment (RFC 9559 §5.1.2.9),
    /// nanoseconds per Segment Tick; the spec default `1_000_000` when
    /// the element is absent or not read yet.
    pub fn timestamp_scale_ns(&self) -> u64 {
        self.timestamp_scale_ns
    }

    /// Where this Segment's timestamp zero sits on the demuxer's
    /// timeline, in nanoseconds. `0` for the first Segment; for a later
    /// one, the end of everything read before it (the furthest packet
    /// end, or the previous Segment's declared `Duration` when that is
    /// later).
    pub fn start_ns(&self) -> u64 {
        self.start_ns
    }

    /// `Info\Duration` of this Segment in nanoseconds, when declared.
    pub fn duration_ns(&self) -> Option<u64> {
        self.duration_ns
    }

    /// `(TrackNumber, stream index)` for every `TrackEntry` of this
    /// Segment, in document order. A track of a later Segment maps onto
    /// the stream of the first Segment with the same `TrackType` and
    /// `CodecID` — the same `TrackNumber` when there is one, else the
    /// first such stream not yet taken; `None` when no stream fits (a
    /// track the first Segment did not have, or one whose codec
    /// changed), in which case its Blocks are not handed out.
    pub fn track_map(&self) -> &[(u64, Option<u32>)] {
        &self.track_map
    }
}

/// Timestamp mapping of a chained Segment onto the first Segment's
/// timeline (the stream time base).
#[derive(Clone, Copy, Debug)]
struct ChainState {
    /// Start of the Segment on the demuxer's timeline, nanoseconds.
    offset_ns: u64,
    /// The Segment's own `TimestampScale`.
    scale_ns: u64,
    /// The first Segment's `TimestampScale` (the stream time base).
    base_scale_ns: u64,
}

impl ChainState {
    /// A timestamp in this Segment's ticks, as stream-time-base ticks
    /// (nearest, RFC 9559 §11.3).
    fn timestamp(&self, ticks: i64) -> i64 {
        let ns = (self.offset_ns as i128)
            .saturating_add((ticks as i128).saturating_mul(self.scale_ns as i128));
        Self::to_base(ns, self.base_scale_ns)
    }

    /// A duration in this Segment's ticks, as stream-time-base ticks.
    fn duration(&self, ticks: i64) -> i64 {
        Self::to_base(
            (ticks as i128).saturating_mul(self.scale_ns as i128),
            self.base_scale_ns,
        )
    }

    fn to_base(ns: i128, base: u64) -> i64 {
        let base = base.max(1) as i128;
        let q = (ns.saturating_add(base / 2)).div_euclid(base);
        q.clamp(i64::MIN as i128, i64::MAX as i128) as i64
    }
}

/// The per-Segment part of the demuxer's walk state.
#[derive(Clone, Debug)]
struct SegmentCtx {
    segment_index: usize,
    segment_data_start: u64,
    segment_data_end: u64,
    segment_unknown_size: bool,
    track_index_by_number: std::collections::HashMap<u64, u32>,
    chain: Option<ChainState>,
}

/// Open-time counterpart of [`MkvDemuxer::record_damage`].
fn push_open_damage(events: &mut Vec<DamageEvent>, total: &mut u64, event: DamageEvent) {
    *total += 1;
    if events.len() < MAX_DAMAGE_EVENTS {
        events.push(event);
    }
}

/// A duration in nanoseconds as a whole number of samples at
/// `sample_rate` (nearest).
fn ns_to_samples(ns: u64, sample_rate: u32) -> u64 {
    let n = (ns as u128 * sample_rate as u128 + 500_000_000) / 1_000_000_000;
    n.min(u64::MAX as u128) as u64
}

/// `true` for the error a read past the end of the input produces — the
/// bytes are not there (yet), as opposed to being there and malformed.
fn is_short_read(e: &Error) -> bool {
    matches!(e, Error::Io(io) if io.kind() == std::io::ErrorKind::UnexpectedEof)
}

impl Demuxer for MkvDemuxer {
    fn format_name(&self) -> &str {
        "matroska"
    }

    fn streams(&self) -> &[StreamInfo] {
        &self.streams
    }

    /// The next packet, or [`Error::Eof`] at the end of the Segment.
    ///
    /// When the input stops before the end its Segment states (a
    /// partial download, a copy cut off), every whole Block comes
    /// first, then one [`Error::Io`] of kind
    /// [`UnexpectedEof`](std::io::ErrorKind::UnexpectedEof). A file of
    /// unknown size (a live capture) states no end: wherever it stops
    /// is its end, and [`MkvDemuxer::incomplete_tail`] says whether an
    /// element was left unfinished there.
    fn next_packet(&mut self) -> Result<Packet> {
        loop {
            if let Some(q) = self.out_queue.pop_front() {
                // Keep the Block's `BlockAdditions` (RFC 9559 §5.1.3.5.2)
                // and the `BlockGroup` meta children (§5.1.3.5.4..§5.1.3.5.7)
                // reachable through `block_additions()` / `block_group_meta()`
                // until the next packet is returned (or a seek invalidates
                // them).
                self.last_block_additions = q.additions;
                self.last_block_group_meta = q.meta;
                self.last_virtual_origin = q.origin;
                let mut packet = q.packet;
                let delay = self.codec_delay_of(packet.stream_index);
                if delay != 0 {
                    packet.pts = packet.pts.map(|t| t.saturating_sub(delay));
                    packet.dts = packet.dts.map(|t| t.saturating_sub(delay));
                }
                return Ok(packet);
            }
            if self.cut_reported {
                return Err(Error::Eof);
            }
            let before = self
                .input
                .stream_position()
                .unwrap_or(self.segment_data_end);
            match self.advance() {
                Ok(()) => {
                    self.incomplete_tail = None;
                }
                // `Error::Eof` is `advance`'s clean end-of-Segment signal,
                // not damage — always propagate.
                Err(Error::Eof) => return Err(Error::Eof),
                Err(e) => {
                    if !self.resilient {
                        // A file that is still being written (unknown-size
                        // Segment or Cluster, RFC 9559 §23.2) ends wherever
                        // the writer has got to — usually inside an
                        // element. That is the end of the data *so far*,
                        // not damage: step back to the start of the
                        // unfinished element and report a clean end. A
                        // later call re-reads it, so a reader following a
                        // growing file picks up where it stopped.
                        if self.live_shape() && is_short_read(&e) {
                            self.input.seek(SeekFrom::Start(before))?;
                            self.incomplete_tail = Some(before);
                            return Err(Error::Eof);
                        }
                        // A Segment of a stated size that the input
                        // does not hold was cut: an I/O error of its
                        // own kind tells it from the end of a whole
                        // file. Nothing after it can be read, least of
                        // all what is left of the half element.
                        //
                        // A Block whose stated size overruns its parent
                        // raises the same kind of error in a file that
                        // is all there; that one is damage, not a cut,
                        // and is reported as it always was.
                        if is_short_read(&e) && !self.input.has_bytes_to(self.segment_data_end)? {
                            self.cut_reported = true;
                            return Err(Error::Io(std::io::Error::new(
                                std::io::ErrorKind::UnexpectedEof,
                                format!(
                                    "MKV: the file ends inside the element at offset {before}; \
                                     its Segment runs to {}",
                                    self.segment_data_end
                                ),
                            )));
                        }
                        return Err(e);
                    }
                    // Damaged Cluster stream — resynchronise on the next
                    // Top-Level element (RFC 9559 §5.1.3.2 anticipates
                    // Cluster-level resynchronisation of damaged streams)
                    // and keep going. Unrecoverable → clean Eof.
                    self.resync_cluster_stream(before)?;
                }
            }
        }
    }

    fn metadata(&self) -> &[(String, String)] {
        &self.metadata
    }

    /// Blocks of streams outside `indices` are stepped over in the
    /// input — their payload is never read — instead of being handed
    /// out for the caller to drop. Applies to Blocks read after the
    /// call; while TrackOperation application is on, every stream stays
    /// active (a virtual track's packets are copies of its sources').
    fn set_active_streams(&mut self, indices: &[u32]) {
        let mut active = vec![false; self.streams.len()];
        for &i in indices {
            if let Some(slot) = active.get_mut(i as usize) {
                *slot = true;
            }
        }
        self.active_streams = Some(active);
    }

    fn duration_micros(&self) -> Option<i64> {
        if self.duration_micros > 0 {
            Some(self.duration_micros)
        } else {
            None
        }
    }

    fn seek_to(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        self.cut_reported = false;
        // Targets and landings are packet timestamps: §11.2 puts them
        // `CodecDelay` before the Block timestamps the index speaks in.
        let delay = self.codec_delay_of(stream_index);
        let pts = pts.saturating_add(delay);
        let landed = self.seek_by_index(stream_index, pts)?;
        let landed = match self.seek_precision {
            SeekPrecision::Index => landed,
            SeekPrecision::KeyFrame => self.refine_to_key_frame(stream_index, pts, landed),
        };
        Ok(landed.saturating_sub(delay))
    }
}

impl MkvDemuxer {
    /// The index-level seek: land where the `Cues` entry (or, without
    /// usable `Cues`, the Cluster search) says. Returns the `CueTime` /
    /// Cluster `Timestamp` landed on, in the stream time base.
    fn seek_by_index(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        if stream_index as usize >= self.streams.len() {
            return Err(Error::invalid(format!(
                "MKV: stream index {stream_index} out of range"
            )));
        }
        // Seek targets address the first Segment (chained Segments carry
        // no index, RFC 9559 §23.2).
        self.return_to_first_segment();
        if self.cues.is_empty() {
            // RFC 9559 §23.2: a stream with neither a SeekHead list nor a
            // Cues list at its beginning SHOULD be considered
            // non-seekable — the live-stream shape (unknown-size
            // Segment). The strict path honours that signal; the
            // resilient path, like a player that knows the capture has
            // ended, seeks anyway.
            if !self.resilient && self.segment_unknown_size && self.seek_entries.is_empty() {
                return Err(Error::unsupported(
                    "MKV: live stream (unknown-size Segment, no SeekHead, no Cues) is \
                     non-seekable (RFC 9559 §23.2) — open_resilient seeks it anyway",
                ));
            }
            // Cues-less (RFC 9559 §22.1 only RECOMMENDS a Cues element)
            // or damaged-Cues (resilient open skipped the master): bisect
            // the Cluster run on byte offset, landing on the last Cluster
            // whose Timestamp is at or before the target — same contract
            // as a Cues landing, ~log2(clusters) positioned reads.
            return self.seek_cueless(stream_index, pts);
        }
        let track_number = self.track_number_by_index[stream_index as usize];

        // Convert the stream's pts → Matroska ticks.
        //   pts_seconds  = pts * stream.time_base.num / stream.time_base.den
        //   ticks        = pts_seconds * 1e9 / timecode_scale_ns
        //                = pts * num * 1e9 / (den * timecode_scale_ns)
        // Every stream in this demuxer currently exposes the segment time
        // base (timecode_scale_ns / 1e9), so the conversion collapses to
        // a copy — but we still do the full calculation so behaviour is
        // correct when other time bases are supplied.
        let target_ticks: u64 = self.stream_pts_to_ticks(stream_index, pts);

        // Find last cue entry for this track with time <= target_ticks.
        // Cues are sorted by (track, time); use a manual scan of the
        // contiguous track block to keep the code obvious and panic-free.
        // The entries are sorted by (track, time): two binary searches
        // bound the track's rows, a third finds the last one at or
        // before the target — the first row for a target before it
        // (seek returns the actual landed pts).
        let rows = {
            let start = self.cues.partition_point(|c| c.track < track_number);
            let end = self.cues.partition_point(|c| c.track <= track_number);
            &self.cues[start..end]
        };
        let at = rows.partition_point(|c| c.time <= target_ticks);
        let best: Option<&CueEntry> = rows.get(at.saturating_sub(1));
        // Copy the fields out so the immutable borrow of `self.cues` can
        // be released before we re-borrow `self` mutably to drive the
        // input reader.
        let (cue_time, cue_cluster_offset, relative_position, block_number) = match best {
            Some(cue) => (
                cue.time,
                cue.cluster_offset,
                cue.relative_position,
                cue.block_number,
            ),
            // Cues-union fallback for a virtual track (RFC 9559 §18.8:
            // "The Cues elements corresponding to such a virtual track
            // SHOULD be the union of the Cues elements for each of the
            // tracks it's composed of") — files commonly index only the
            // real tracks, so when application is enabled and the target
            // stream is a virtual track with no Cues rows of its own,
            // seek through its source tracks' Cues instead.
            None => match self.virtual_seek_cue(stream_index, target_ticks) {
                Some(cue) => cue,
                // The index has no row for this track at all — the usual
                // shape of a file that indexes its video track only
                // (§22.1 leaves the choice of indexed tracks to the
                // writer). Any track's CuePoint still names the Cluster
                // the target lies in: land on that Cluster's start (the
                // CueRelativePosition / CueBlockNumber belong to the
                // other track's Block) and let the key-frame pass find
                // this track's frame from there.
                None => {
                    // A virtual track (§18.8) whose TrackOperation is
                    // not being applied has no Blocks to land on.
                    if self
                        .track_operations
                        .get(stream_index as usize)
                        .is_some_and(Option::is_some)
                    {
                        return Err(Error::unsupported(format!(
                            "MKV: no Cues entries for track {track_number} (stream {stream_index})"
                        )));
                    }
                    // Per indexed track (the rows are sorted by track,
                    // then time), its last row at or before the target;
                    // the latest of those.
                    let mut near: Option<&CueEntry> = None;
                    let mut start = 0;
                    while let Some(first) = self.cues.get(start) {
                        let track = first.track;
                        let len = self.cues[start..].partition_point(|c| c.track <= track);
                        let rows = &self.cues[start..start + len];
                        let at = rows.partition_point(|c| c.time <= target_ticks);
                        if let Some(c) = at.checked_sub(1).and_then(|i| rows.get(i))
                            && near.is_none_or(|n| c.time >= n.time)
                        {
                            near = Some(c);
                        }
                        start += len.max(1);
                    }
                    match near.or_else(|| self.cues.iter().min_by_key(|c| c.time)) {
                        Some(c) => (c.time, c.cluster_offset, None, None),
                        None => return self.seek_cueless(stream_index, pts),
                    }
                }
            },
        };

        // Trust-but-verify (resilient only): RFC 9559 §26 leaves error
        // handling to the Reader, and a Cues index can lie — the classic
        // real-world shape is a stale index (the file was edited or
        // truncated after the Cues element was written), the hostile
        // shape a forged CueClusterPosition. Before committing to the
        // jump, check that the promised offset lands on a parseable
        // `Cluster` header inside the Segment (§5.1.5.1.2.2 — the
        // Segment Position "of the Cluster containing the associated
        // Block") and that the landed Cluster's Timestamp doesn't prove
        // the promised CueTime impossible (§11.2 bounds a Block's
        // distance from its Cluster Timestamp at 32768 Track Ticks). A
        // lying cue records a `DamageKind::CueLie` event and the seek
        // falls back to the linear Cluster-Timestamp scan — landing
        // correctly instead of feeding `next_packet` garbage (packet
        // loss through resynchronisation) or silently overshooting the
        // target. The strict path stays byte-for-byte unchanged: it
        // trusts the index and surfaces whatever the landing yields.
        if self.resilient {
            let abs = self.segment_data_start.saturating_add(cue_cluster_offset);
            if self.cue_landing_lie(abs, cue_time)?.is_some() {
                let landed = self.seek_cueless(stream_index, pts);
                let resumed_at = match landed {
                    Ok(_) => Some(self.input.stream_position()?),
                    Err(_) => None,
                };
                self.record_damage(DamageEvent {
                    kind: DamageKind::CueLie,
                    offset: abs,
                    resumed_at,
                    bytes_skipped: 0,
                });
                return landed;
            }
        }

        // Saturating: a forged 8-octet CueClusterPosition near 2^64 must
        // not overflow the add (debug-build panic; fuzz-found 2026-08 the
        // moment a fixed-8-position seed entered the corpus). Saturation
        // parks the reader past EoF, where the next read reports a clean
        // end — same shape as every other hostile-size guard.
        let abs = self.segment_data_start.saturating_add(cue_cluster_offset);
        self.input.seek(SeekFrom::Start(abs))?;
        // Reset cluster reader state + any previously queued packets.
        // The "most recently returned packet" the block-additions
        // surface refers to is invalidated by the jump too.
        self.reset_after_seek();
        self.last_seek_strategy = Some(SeekStrategy::Cues);

        // RFC 9559 §5.1.5.1.2.3: when the Cues entry carries a
        // `CueRelativePosition`, the referenced SimpleBlock / BlockGroup
        // sits `relative_position` bytes into the Cluster's body (where
        // `0` is the first possible position for an element inside that
        // Cluster — i.e. immediately after the Cluster element's id+size
        // header). Honour it by pre-opening the Cluster, capturing its
        // Timestamp (RFC 9559 §5.1.3.1 SHOULD be the first child element
        // of the Cluster — Cluster timecode is mandatory for decoding
        // any Block timestamp), and then jumping the reader to the exact
        // block, skipping any earlier blocks the cue is not interested
        // in.
        //
        // Without a relative position we fall back to `CueBlockNumber`
        // (RFC 9559 §5.1.5.1.2.5) when the cue carries one — a file
        // indexed by block number but not byte offset still seeks
        // precisely. Failing both, we leave the reader at the Cluster
        // header and fall back to the regular `advance()` loop (which
        // walks every child from the start), preserving the legacy
        // behaviour byte-for-byte.
        if let Some(rel) = relative_position {
            self.apply_cue_relative_position(rel)?;
        } else if let Some(n) = block_number {
            self.apply_cue_block_number(n)?;
        }

        // Convert the landed ticks back into the stream's time base.
        Ok(self.ticks_to_stream_pts(stream_index, cue_time))
    }

    /// Second half of a [`SeekPrecision::KeyFrame`] seek. The index has
    /// put the reader on a `CuePoint`'s Block or at the start of a
    /// Cluster; neither is promised to be the answer `seek_to` owes its
    /// caller — the last key frame of the track at or before the target
    /// (RFC 9559 §10.4: a seek goes to the Cluster, reads its Timestamp
    /// and starts from the BlockGroup or SimpleBlock that is a RAP). An
    /// index usually lists one key frame per Cluster and track, a
    /// Cluster search none at all, and a Cluster need not begin on a key
    /// frame of every track.
    ///
    /// So: read Block headers forward from the landing (payloads are
    /// stepped over, nothing is queued) up to the target, remembering the
    /// last key frame of the track; if there is none, repeat from an
    /// earlier index landing — 1, 2, 4, ... ticks before the first one,
    /// and finally from the first Cluster. The reader is left on the
    /// Block found and its timestamp is returned. When the whole stretch
    /// from the first Cluster to the target holds no key frame of the
    /// track — the target lies before its first one — the track's first
    /// key frame is used; and when the search ends without an answer (a
    /// track without key frames, an unreadable stretch, the work budget
    /// spent), the index landing stands exactly as
    /// [`SeekPrecision::Index`] would have left it.
    fn refine_to_key_frame(&mut self, stream_index: u32, pts: i64, landed: i64) -> i64 {
        // A virtual track (TrackOperation) has no Blocks of its own.
        if self
            .track_operations
            .get(stream_index as usize)
            .is_some_and(|op| op.is_some())
        {
            return landed;
        }
        let track = self.track_number_by_index[stream_index as usize];
        let target = self.stream_pts_to_ticks(stream_index, pts);
        let index_landing = (self.input.stream_position().ok(), self.cluster_state);
        let index_strategy = self.last_seek_strategy;
        let mut budget = KEY_FRAME_SEARCH_ELEMENTS;
        let mut found: Option<KeyFrameHit> = None;
        let first_cluster = self.first_cluster_offset;
        // Where the pass about to run starts. Progress is judged on this
        // byte offset, never on timestamps: Clusters may share a
        // Timestamp, and a target before the first index entry is
        // answered with that first entry.
        let mut start = index_landing.0;
        let landed_ticks = self.stream_pts_to_ticks(stream_index, landed);
        // Ticks to step back from the index landing; doubled after every
        // pass that finds nothing, so a sparse track is reached in a few
        // passes whose total work is about twice the last one's.
        let mut back: u64 = 1;
        // The search has covered everything from the first Cluster to
        // the target.
        let mut exhaustive = false;
        for _ in 0..KEY_FRAME_SEARCH_PASSES {
            // Every pass runs up to the target itself.
            found = self.scan_for_key_frame(track, target, false, &mut budget);
            if found.is_some() || budget == 0 {
                break;
            }
            if start.is_some() && start == first_cluster {
                exhaustive = true;
                break;
            }
            // Find an earlier place to start from.
            let mut next: Option<u64> = None;
            while next.is_none() && back != 0 && landed_ticks.checked_sub(back).is_some() {
                let earlier = self.ticks_to_stream_pts(stream_index, landed_ticks - back);
                back = back.saturating_mul(2);
                if self.seek_by_index(stream_index, earlier).is_ok()
                    && let Ok(pos) = self.input.stream_position()
                    && start.is_none_or(|s| pos < s)
                {
                    next = Some(pos);
                }
                if back > landed_ticks {
                    back = 0;
                }
            }
            match next.or(first_cluster.filter(|&f| start.is_none_or(|s| f < s))) {
                Some(pos) if next.is_some() => start = Some(pos),
                // The index has nothing earlier: start at the first
                // Cluster.
                Some(first) => {
                    if self.input.seek(SeekFrom::Start(first)).is_err() {
                        break;
                    }
                    self.reset_after_seek();
                    start = Some(first);
                }
                None => {
                    // The last pass already began at or before the first
                    // Cluster.
                    exhaustive = true;
                    break;
                }
            }
        }
        if found.is_none() && exhaustive && budget > 0 {
            // No key frame of the track at or before the target: the
            // target is before its first one. Land on that.
            if let Some(first) = first_cluster
                && self.input.seek(SeekFrom::Start(first)).is_ok()
            {
                self.reset_after_seek();
                found = self.scan_for_key_frame(track, u64::MAX, true, &mut budget);
            }
        }
        self.last_seek_strategy = index_strategy;
        match found {
            Some(hit) if self.input.seek(SeekFrom::Start(hit.offset)).is_ok() => {
                self.reset_after_seek();
                self.register_cluster_record(hit.body_start);
                self.cluster_state = ClusterState::InCluster {
                    body_start: hit.body_start,
                    body_end: hit.body_end,
                    cluster_timecode: hit.cluster_timecode,
                    unknown_size: hit.unknown_size,
                };
                self.ticks_to_stream_pts(stream_index, hit.timestamp)
            }
            _ => {
                // Put the index landing back.
                if let (Some(pos), state) = index_landing
                    && self.input.seek(SeekFrom::Start(pos)).is_ok()
                {
                    self.reset_after_seek();
                    self.cluster_state = state;
                } else {
                    let _ = self.seek_by_index(stream_index, pts);
                }
                landed
            }
        }
    }

    /// Walk Block headers forward from the reader's position and Cluster
    /// state, without queuing anything, and report the last key frame of
    /// `track` whose timestamp is at or before `limit` (or, with
    /// `first`, the first key frame met). The walk ends at the first
    /// Block of the track past `limit`; at a Block of any track, or a
    /// Cluster Timestamp, more than one second past it (Blocks carry
    /// signed offsets, so a Cluster whose Timestamp is past the limit
    /// may still hold Blocks before it, and tracks interleave with some
    /// skew — but not without bound, which is what lets a sparse track
    /// stop); at the end of the Segment; on anything unreadable; or when
    /// `budget` (elements examined) runs out.
    fn scan_for_key_frame(
        &mut self,
        track: u64,
        limit: u64,
        first: bool,
        budget: &mut u32,
    ) -> Option<KeyFrameHit> {
        let mut best: Option<KeyFrameHit> = None;
        // A track whose every frame is a RAP (§10): each of its Blocks
        // is a key frame whatever its flags say.
        let every_frame_rap = self
            .track_index_by_number
            .get(&track)
            .is_some_and(|&i| self.every_frame_is_rap(i));
        // (body_start, body_end, timecode, unknown_size) of the Cluster
        // the walk is in.
        let mut cluster: Option<(u64, u64, i64, bool)> = match self.cluster_state {
            ClusterState::InCluster {
                body_start,
                body_end,
                cluster_timecode,
                unknown_size,
            } => Some((body_start, body_end, cluster_timecode, unknown_size)),
            ClusterState::Idle => None,
        };
        let seg_end = self.segment_data_end;
        // One second in Segment Ticks.
        let slack = (1_000_000_000 / self.timecode_scale_ns.max(1)).max(1);
        let far = limit.saturating_add(slack);
        // `None`: stop the walk. `Some(())`: go on.
        let step = |d: &mut Self,
                    cluster: &mut Option<(u64, u64, i64, bool)>,
                    best: &mut Option<KeyFrameHit>|
         -> Option<()> {
            let pos = d.input.stream_position().ok()?;
            let Some((body_start, body_end, timecode, unknown_size)) = *cluster else {
                if pos >= seg_end {
                    return None;
                }
                let e = read_element_header(&mut *d.input).ok()?;
                let body = d.input.stream_position().ok()?;
                if e.id == ids::CLUSTER {
                    let unknown = e.size == VINT_UNKNOWN_SIZE;
                    let end = if unknown {
                        seg_end
                    } else {
                        body.saturating_add(e.size).min(seg_end)
                    };
                    *cluster = Some((body, end, 0, unknown));
                    return Some(());
                }
                if e.size == VINT_UNKNOWN_SIZE || e.id == ids::EBML_HEADER {
                    return None;
                }
                d.input
                    .seek(SeekFrom::Start(body.saturating_add(e.size)))
                    .ok()?;
                return Some(());
            };
            if pos >= body_end {
                *cluster = None;
                return Some(());
            }
            let e = read_element_header(&mut *d.input).ok()?;
            let body = d.input.stream_position().ok()?;
            if e.size == VINT_UNKNOWN_SIZE {
                // Only a Cluster may leave its size open: a sibling
                // Cluster ends this one, anything else ends the walk.
                if e.id != ids::CLUSTER {
                    return None;
                }
            }
            let next = body.saturating_add(e.size);
            // (track, timestamp offset, key frame) of the Block met.
            let mut block: Option<(u64, i64, bool)> = None;
            match e.id {
                ids::TIMECODE => {
                    let ts = read_uint(&mut *d.input, e.size as usize).ok()?;
                    if ts > far && !first {
                        return None;
                    }
                    *cluster = Some((
                        body_start,
                        body_end,
                        ts.min(i64::MAX as u64) as i64,
                        unknown_size,
                    ));
                }
                ids::SIMPLE_BLOCK => {
                    let (t, rel, flags) = read_block_head(&mut *d.input, e.size)?;
                    block = Some((t, rel, flags & 0x80 != 0));
                }
                ids::BLOCK_GROUP => {
                    let mut head: Option<(u64, i64)> = None;
                    let mut referenced = false;
                    let mut at = body;
                    while at < next {
                        d.input.seek(SeekFrom::Start(at)).ok()?;
                        let c = read_element_header(&mut *d.input).ok()?;
                        let c_body = d.input.stream_position().ok()?;
                        if c.size == VINT_UNKNOWN_SIZE {
                            return None;
                        }
                        match c.id {
                            ids::BLOCK => {
                                let (t, rel, _) = read_block_head(&mut *d.input, c.size)?;
                                head = Some((t, rel));
                            }
                            ids::REFERENCE_BLOCK => referenced = true,
                            _ => {}
                        }
                        let c_next = c_body.saturating_add(c.size);
                        if c_next <= at {
                            return None;
                        }
                        at = c_next;
                    }
                    block = head.map(|(t, rel)| (t, rel, !referenced));
                }
                ids::CLUSTER
                | ids::CUES
                | ids::TAGS
                | ids::ATTACHMENTS
                | ids::CHAPTERS
                | ids::SEEK_HEAD
                | ids::INFO
                | ids::TRACKS
                | ids::SEGMENT => {
                    // A Top-Level element ends an unknown-size Cluster.
                    d.input.seek(SeekFrom::Start(pos)).ok()?;
                    *cluster = None;
                    return Some(());
                }
                ids::EBML_HEADER => return None,
                _ => {}
            }
            if let Some((_, rel, _)) = block
                && timecode.saturating_add(rel).max(0) as u64 > far
                && !first
            {
                return None;
            }
            if let Some((t, rel, key)) = block
                && t == track
            {
                let ts = timecode.saturating_add(rel).max(0) as u64;
                if ts > limit && !first {
                    return None;
                }
                if key || every_frame_rap {
                    *best = Some(KeyFrameHit {
                        offset: pos,
                        body_start,
                        body_end,
                        cluster_timecode: timecode,
                        unknown_size,
                        timestamp: ts,
                    });
                    if first {
                        return None;
                    }
                }
            }
            if next <= pos {
                return None;
            }
            d.input.seek(SeekFrom::Start(next)).ok()?;
            Some(())
        };
        while *budget > 0 {
            *budget -= 1;
            if step(self, &mut cluster, &mut best).is_none() {
                break;
            }
        }
        best
    }

    /// What RFC 9559 §11.2 subtracts from the Block timestamps of
    /// `stream_index`, in stream time base ticks; 0 while
    /// [`set_timestamps_as_written`](Self::set_timestamps_as_written)
    /// is on.
    fn codec_delay_of(&self, stream_index: u32) -> i64 {
        if self.timestamps_as_written {
            return 0;
        }
        self.codec_delay_ticks
            .get(stream_index as usize)
            .copied()
            .unwrap_or(0)
    }

    /// Choose between the two readings of a packet timestamp on a track
    /// with a `CodecDelay` (RFC 9559 §5.1.4.1.25).
    ///
    /// `false` (the default): `pts` / `dts` are the Block timestamp
    /// minus the track's `CodecDelay`, as §11.2 requires ("its value
    /// MUST be subtracted from each Block timestamp of that track") —
    /// the time the frame is played at. The first packets of such a
    /// track may come out with a negative timestamp: content that is
    /// decoded but not played. `seek_to` targets and landings are in
    /// the same terms.
    ///
    /// `true`: the Block timestamps exactly as stored, for a consumer
    /// that applies `CodecDelay` itself (`track:<n>:codec_delay_ns` in
    /// `metadata()`, [`TrackCodecTiming::codec_delay`]).
    ///
    /// Tracks without `CodecDelay` are not affected. The delay is
    /// rounded to the nearest tick of the stream time base.
    pub fn set_timestamps_as_written(&mut self, as_written: bool) {
        self.timestamps_as_written = as_written;
    }

    /// The reading in effect — see
    /// [`MkvDemuxer::set_timestamps_as_written`].
    pub fn timestamps_as_written(&self) -> bool {
        self.timestamps_as_written
    }

    /// Remember a Cluster of the first Segment, and — when `previous`
    /// names the Cluster found immediately before it — that the two are
    /// neighbours.
    fn learn_cluster(&mut self, at: ClusterProbe, previous: Option<(u64, u64)>) {
        let key = (at.timestamp, at.offset);
        if self.cluster_map.len() < MAX_CLUSTER_MAP || self.cluster_map.contains_key(&key) {
            self.cluster_map.entry(key).or_insert(KnownCluster {
                at,
                successor: None,
            });
        }
        if let Some(previous) = previous {
            self.link_clusters(previous, key);
        }
    }

    /// Record that the Cluster `next` directly follows `previous` (both
    /// must already be known).
    fn link_clusters(&mut self, previous: (u64, u64), next: (u64, u64)) {
        if previous.1 < next.1
            && self.cluster_map.contains_key(&next)
            && let Some(k) = self.cluster_map.get_mut(&previous)
        {
            k.successor = Some(next);
        }
    }

    /// How [`Demuxer::seek_to`] lands — see [`SeekPrecision`]. The
    /// default is [`SeekPrecision::KeyFrame`].
    pub fn set_seek_precision(&mut self, precision: SeekPrecision) {
        self.seek_precision = precision;
    }

    /// The landing rule in effect — see
    /// [`MkvDemuxer::set_seek_precision`].
    pub fn seek_precision(&self) -> SeekPrecision {
        self.seek_precision
    }
}

/// Elements one [`SeekPrecision::KeyFrame`] seek may examine while
/// looking for the key frame (Block headers, Cluster headers and
/// children alike), over all its passes.
const KEY_FRAME_SEARCH_ELEMENTS: u32 = 1 << 16;

/// Passes one [`SeekPrecision::KeyFrame`] seek may make, each from an
/// earlier starting point (the distance back doubles), before giving
/// the search up.
const KEY_FRAME_SEARCH_PASSES: u32 = 72;

/// A key frame Block found by [`MkvDemuxer::scan_for_key_frame`].
#[derive(Clone, Copy)]
struct KeyFrameHit {
    /// Offset of the `SimpleBlock` / `BlockGroup` element.
    offset: u64,
    body_start: u64,
    body_end: u64,
    cluster_timecode: i64,
    unknown_size: bool,
    /// Absolute timestamp in Segment Ticks.
    timestamp: u64,
}

/// The fixed part of a Block / SimpleBlock body (RFC 9559 §10.1 /
/// §10.2): track number, timestamp relative to the Cluster, flags.
fn read_block_head(r: &mut dyn ReadSeek, size: u64) -> Option<(u64, i64, u8)> {
    let (track, width) = read_vint(r, false).ok()?;
    if size < width as u64 + 3 {
        return None;
    }
    let mut rest = [0u8; 3];
    r.read_exact(&mut rest).ok()?;
    Some((
        track,
        i16::from_be_bytes([rest[0], rest[1]]) as i64,
        rest[2],
    ))
}

/// Where [`Demuxer::seek_to`] leaves the reader — see
/// [`MkvDemuxer::set_seek_precision`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum SeekPrecision {
    /// On the last key frame of the requested track at or before the
    /// target (the track's first key frame for an earlier target), and
    /// that key frame's timestamp is what `seek_to` returns. After the
    /// index (or the Cluster search) has landed, Block headers are read
    /// forward up to the target — a few positioned reads per Block that
    /// lies between the landing and the target.
    #[default]
    KeyFrame,
    /// Where the index says and no further: on the Block the `CuePoint`
    /// names (the start of its Cluster when it names none), or — without
    /// usable `Cues` — at the start of the last Cluster whose Timestamp
    /// is at or before the target. Costs the fewest reads, which is what
    /// an expensive transport (one request per positioned read) wants;
    /// the first packet of the track may then be earlier than its last
    /// key frame before the target, or not a key frame at all.
    Index,
}

impl MkvDemuxer {
    /// Typed `Tags\Tag` collection (RFC 9559 §5.1.8.1) parsed from the
    /// Segment, with every `Targets\Tag*UID` already resolved against the
    /// Segment's track / edition / chapter / attachment tables.
    ///
    /// Surfaces information the flattened [`Demuxer::metadata`] view drops:
    /// `TargetType` / `TargetTypeValue` informational hints
    /// ([`Targets::target_type`] / [`Targets::target_type_value`]),
    /// per-`SimpleTag` language ([`SimpleTag::language`] /
    /// [`SimpleTag::language_bcp47`]), the [`SimpleTag::default`] flag,
    /// binary tag payloads ([`SimpleTagValue::Binary`]), and the original
    /// case of [`SimpleTag::name`] (metadata keys are lower-cased).
    ///
    /// Returned in segment order. Tags whose `Targets` master had only
    /// dangling non-zero UIDs are dropped per RFC 9559 §5.1.8.1.1.3..6.
    pub fn tags(&self) -> &[Tag] {
        &self.tags
    }

    /// Every [`Tag`] whose `Targets` scope applies to the
    /// `BlockAdditionMapping` with `BlockAddIDValue == mapping_value` on
    /// the track at `stream_index` — the joint `TagBlockAddIDValue` ×
    /// `TagTrackUID` resolution from the staged
    /// `post-rfc9559-elements.md` usage notes (Matroska v5). Thin filter
    /// over [`tags`](Self::tags) using
    /// [`Targets::applies_to_block_addition`]; see that predicate for the
    /// 2×2 scope matrix. Note the wildcard cells make a global-scope Tag
    /// (no track UIDs, no non-zero selector) apply to *every* mapping, so
    /// callers typically also filter on
    /// [`Targets::block_addition_scoped`] when they want only the Tags
    /// that name mappings specifically.
    pub fn tags_for_block_addition_mapping(
        &self,
        stream_index: u32,
        mapping_value: u64,
    ) -> Vec<&Tag> {
        self.tags
            .iter()
            .filter(|t| {
                t.targets
                    .applies_to_block_addition(stream_index, mapping_value)
            })
            .collect()
    }

    /// Linked-Segment Info metadata (RFC 9559 §5.1.2.1..§5.1.2.8 +
    /// Section 17) parsed from this Segment's `Info` element.
    ///
    /// Returns the Segment's own UID, the previous / next Segment UIDs of a
    /// Hard-Linked chain, the shared SegmentFamily UID(s), the display
    /// filenames, and any `ChapterTranslate` mappings. For the common
    /// standalone Segment that participates in no linking,
    /// [`SegmentLinking::is_empty`] is `true` and every field is absent.
    ///
    /// This is a pure container surface: it records the UIDs and filenames
    /// verbatim and does not resolve or open neighbouring Segment files.
    pub fn segment_linking(&self) -> &SegmentLinking {
        &self.segment_linking
    }

    /// `CRC-32` validation results for the Top-Level master and
    /// `Cluster` elements that carried a checksum (RFC 8794 §11.3.1, RFC
    /// 9559 §6.2).
    ///
    /// Matroska files SHOULD put a `CRC-32` child as the first element
    /// of each Top-Level master (Info, Tracks, Tags, Cues, Chapters,
    /// Attachments, SeekHead) *and* each Cluster. When the demuxer
    /// parses an element with such a child, it recomputes the IEEE
    /// CRC-32 over the rest of the element and records a [`CrcStatus`].
    /// Elements without a `CRC-32` child are not represented — the
    /// spec lets a writer omit them.
    ///
    /// Up-front Top-Level masters land at open time. Cluster statuses
    /// are appended as the demuxer first walks each Cluster — either
    /// through [`Demuxer::next_packet`] driving the legacy `advance`
    /// loop, or through a cue-driven [`Demuxer::seek_to`] that opens a
    /// Cluster header. A Cluster is recorded at most once even if a
    /// back-then-forward seek revisits it. The element id on a Cluster
    /// status is [`ids::CLUSTER`]; Cluster bodies declared with the
    /// unknown-size VINT can't be CRC-checked (the spec requires a
    /// bounded body) and produce no status.
    ///
    /// Validation is informational: a mismatching CRC does **not** stop
    /// the demuxer from returning packets (the spec only says a reader
    /// *MAY* ignore the data). Callers that want strict integrity can
    /// inspect this slice and reject a file with any
    /// [`CrcStatus::is_valid`] == `false`.
    ///
    /// Returned in the order the elements were validated — Top-Level
    /// masters in Segment order at open time, then each Cluster in the
    /// order it was first opened by `next_packet` / `seek_to`.
    pub fn crc_status(&self) -> &[CrcStatus] {
        &self.crc_status
    }

    /// `true` when this demuxer was constructed via [`open_resilient`] /
    /// [`open_resilient_typed`] and will resynchronise on damaged input
    /// instead of failing `next_packet`.
    pub fn is_resilient(&self) -> bool {
        self.resilient
    }

    /// Every recovery a resilient demux has performed so far — open-time
    /// master skips first, then Cluster-stream resyncs in the order they
    /// happened (the slice grows as `next_packet` walks the file).
    ///
    /// Always empty for a strict [`open`] / [`open_typed`] demuxer, and
    /// empty for a resilient demuxer over an undamaged file — so
    /// `!damage_events().is_empty()` is exactly "this file needed
    /// recovery," which strict-minded callers can use to reject it after
    /// the fact.
    pub fn damage_events(&self) -> &[DamageEvent] {
        &self.damage_events
    }

    /// How many recoveries were performed in all. [`Self::damage_events`]
    /// keeps the first 4096 of them; an input that is damage from end to
    /// end keeps being counted here without the list growing with it.
    pub fn damage_events_total(&self) -> u64 {
        self.damage_events_total
    }

    /// Audit every claim the `Cues` element makes about this Segment and
    /// report the lies (RFC 9559 §5.1.5.1) — the whole-index counterpart
    /// of the per-seek trust-but-verify check the resilient `seek_to`
    /// performs.
    ///
    /// The index is pure metadata: each `CueClusterPosition` / `CueTime`
    /// / `CueRelativePosition` / `CueBlockNumber` restates information
    /// about bytes that exist elsewhere in the Segment, so each claim is
    /// checked against the Segment itself. Audited per entry (one row
    /// per `CueTrackPositions`, the same denormalised table `seek_to`
    /// consults):
    ///
    /// * the `CueTrack` names a declared track ([`CueLieKind::UnknownTrack`]),
    /// * the `CueClusterPosition` target sits inside the Segment
    ///   ([`CueLieKind::TargetOutOfSegment`]) and a `Cluster` header
    ///   parses there ([`CueLieKind::TargetNotCluster`]),
    /// * the Cluster's declared body fits inside the Segment
    ///   ([`CueLieKind::ClusterTruncated`] — the stale index of a
    ///   truncated file),
    /// * the Cluster's `Timestamp` doesn't prove the `CueTime`
    ///   impossible under the §11.2 Block-timestamp bounds
    ///   ([`CueLieKind::TimestampImpossible`]),
    /// * a `CueRelativePosition` resolves to a `SimpleBlock` /
    ///   `BlockGroup` header inside the Cluster body
    ///   ([`CueLieKind::RelativePositionInvalid`]),
    /// * a `CueBlockNumber` is 1-based-reachable among the Cluster's
    ///   Blocks ([`CueLieKind::BlockNumberOutOfRange`]).
    ///
    /// Read-only with respect to the demux state: the input position is
    /// restored, no packet / CRC / damage bookkeeping changes, and
    /// calling it between `next_packet` calls does not perturb the
    /// stream. Cost is O(index) header probes plus, for entries carrying
    /// a `CueBlockNumber` / `CueRelativePosition`, a bounded walk of the
    /// referenced Cluster's children. Works on strict and resilient
    /// opens alike; a file with no `Cues` reports zero entries checked
    /// (and is trivially truthful — absence is legal, §22.1 only
    /// RECOMMENDS the element).
    ///
    /// `Err` only on an input-level I/O failure (seek/tell), never on
    /// index or Segment content — hostile content becomes findings, not
    /// errors.
    pub fn audit_cues(&mut self) -> Result<CueAuditReport> {
        self.with_first_segment(Self::audit_cues_first_segment)
    }

    fn audit_cues_first_segment(&mut self) -> Result<CueAuditReport> {
        let pos0 = self.input.stream_position()?;
        let mut report = CueAuditReport::default();
        let entries: Vec<CueEntry> = self.cues.clone();
        // Per-target probe cache: several entries commonly reference the
        // same Cluster (multi-track CuePoints), and a hostile index can
        // reference one offset thousands of times — probe each once.
        let mut probes: std::collections::HashMap<u64, CueProbe> = std::collections::HashMap::new();
        for (entry_index, cue) in entries.iter().enumerate() {
            report.entries_checked += 1;
            let target_offset = self.segment_data_start.saturating_add(cue.cluster_offset);
            let push = |report: &mut CueAuditReport, kind: CueLieKind, detail: Option<u64>| {
                report.findings_total += 1;
                if report.findings.len() < MAX_CUE_AUDIT_FINDINGS {
                    report.findings.push(CueAuditFinding {
                        kind,
                        entry_index,
                        track: cue.track,
                        cue_time: cue.time,
                        cluster_offset: cue.cluster_offset,
                        target_offset,
                        detail,
                    });
                }
            };
            if !self.track_index_by_number.contains_key(&cue.track) {
                push(&mut report, CueLieKind::UnknownTrack, None);
            }
            // Probe the CueClusterPosition target (cached per offset).
            let probed = match probes.get(&target_offset) {
                Some(p) => *p,
                None => {
                    let p = self.probe_cue_target(target_offset)?;
                    probes.insert(target_offset, p);
                    p
                }
            };
            let (body_start, declared_end, timestamp) = match probed {
                CueProbe::OutOfSegment => {
                    push(&mut report, CueLieKind::TargetOutOfSegment, None);
                    continue;
                }
                CueProbe::NotCluster => {
                    push(&mut report, CueLieKind::TargetNotCluster, None);
                    continue;
                }
                CueProbe::Cluster {
                    body_start,
                    declared_end,
                    timestamp,
                } => (body_start, declared_end, timestamp),
            };
            if let Some(end) = declared_end
                && end > self.segment_data_end
            {
                push(
                    &mut report,
                    CueLieKind::ClusterTruncated,
                    Some(end - self.segment_data_end),
                );
            }
            if let Some(tc) = timestamp
                && tc > cue.time.saturating_add(self.cue_slack_ticks(cue.track))
            {
                push(&mut report, CueLieKind::TimestampImpossible, Some(tc));
            }
            // Fine-grained claims need the Cluster's usable body bounds
            // (clamped — a truncated Cluster's missing bytes can't hold
            // a Block).
            let body_end = declared_end
                .unwrap_or(self.segment_data_end)
                .min(self.segment_data_end);
            if let Some(rel) = cue.relative_position {
                let rel_target = body_start.saturating_add(rel);
                let ok = rel_target < body_end && {
                    self.input.seek(SeekFrom::Start(rel_target))?;
                    matches!(
                        read_element_header(&mut *self.input),
                        Ok(e) if e.id == ids::SIMPLE_BLOCK || e.id == ids::BLOCK_GROUP
                    )
                };
                if !ok {
                    push(&mut report, CueLieKind::RelativePositionInvalid, None);
                }
            }
            if let Some(n) = cue.block_number {
                let found = if n == 0 {
                    0 // spec-illegal "not 0" — flagged below, no walk needed
                } else {
                    self.count_cluster_blocks(body_start, body_end, n)?
                };
                if n == 0 || found < n {
                    push(&mut report, CueLieKind::BlockNumberOutOfRange, Some(found));
                }
            }
        }
        self.input.seek(SeekFrom::Start(pos0))?;
        Ok(report)
    }

    /// Audit every claim the MetaSeek (`SeekHead`) element makes about
    /// this Segment and report the lies (RFC 9559 §5.1.1) — the
    /// [`audit_cues`](Self::audit_cues) counterpart for the file's
    /// *other* self-referential index.
    ///
    /// Each `Seek` entry pairs a `SeekID` (§5.1.1.1.1 — the binary EBML
    /// ID of a Top-Level Element) with a `SeekPosition` (§5.1.1.1.2 — a
    /// Segment Position per Section 16). The audit resolves each
    /// position and requires an element header carrying exactly the
    /// promised ID to parse there; the ways a claim can fail are the
    /// typed [`SeekLieKind`] classes ([`MissingPosition`] /
    /// [`MalformedId`] / [`TargetOutOfSegment`] / [`TargetMismatch`]).
    /// The open path already trust-but-verifies the entries it
    /// *follows* (late post-Cluster masters); the audit checks every
    /// entry, including the ones navigation never needed.
    ///
    /// Same contract as `audit_cues`: read-only with respect to demux
    /// state (reader position restored), strict and resilient opens
    /// alike, findings capped at 4096 with an exact uncapped
    /// [`findings_total`](SeekHeadAuditReport::findings_total), a file
    /// with no `SeekHead` reports zero entries checked (trivially
    /// truthful — §6.3 only RECOMMENDS the element), and `Err` only on
    /// an input-level I/O failure — hostile content becomes findings.
    ///
    /// [`MissingPosition`]: SeekLieKind::MissingPosition
    /// [`MalformedId`]: SeekLieKind::MalformedId
    /// [`TargetOutOfSegment`]: SeekLieKind::TargetOutOfSegment
    /// [`TargetMismatch`]: SeekLieKind::TargetMismatch
    pub fn audit_seek_head(&mut self) -> Result<SeekHeadAuditReport> {
        self.with_first_segment(Self::audit_seek_head_first_segment)
    }

    fn audit_seek_head_first_segment(&mut self) -> Result<SeekHeadAuditReport> {
        let pos0 = self.input.stream_position()?;
        let mut report = SeekHeadAuditReport::default();
        let claims: Vec<(Option<u32>, u64, bool)> = self
            .seek_entries
            .iter()
            .map(|e| (e.seek_id(), e.seek_position(), e.has_position()))
            .collect();
        for (entry_index, (seek_id, seek_position, has_position)) in claims.into_iter().enumerate()
        {
            report.entries_checked += 1;
            let target_offset = self.segment_data_start.saturating_add(seek_position);
            let mut push = |kind: SeekLieKind, found_id: Option<u32>| {
                report.findings_total += 1;
                if report.findings.len() < MAX_CUE_AUDIT_FINDINGS {
                    report.findings.push(SeekAuditFinding {
                        kind,
                        entry_index,
                        seek_id,
                        seek_position,
                        target_offset,
                        found_id,
                    });
                }
            };
            if !has_position {
                push(SeekLieKind::MissingPosition, None);
                continue;
            }
            let Some(promised) = seek_id else {
                push(SeekLieKind::MalformedId, None);
                continue;
            };
            if target_offset >= self.segment_data_end {
                push(SeekLieKind::TargetOutOfSegment, None);
                continue;
            }
            self.input.seek(SeekFrom::Start(target_offset))?;
            match read_element_header(&mut *self.input) {
                Ok(e) if e.id == promised => {}
                Ok(e) => push(SeekLieKind::TargetMismatch, Some(e.id)),
                Err(_) => push(SeekLieKind::TargetMismatch, None),
            }
        }
        self.input.seek(SeekFrom::Start(pos0))?;
        Ok(report)
    }

    /// Probe what actually sits at a `CueClusterPosition` target offset
    /// — shared by [`Self::audit_cues`] and the resilient `seek_to`
    /// verification. Moves the reader; callers reposition.
    fn probe_cue_target(&mut self, abs: u64) -> Result<CueProbe> {
        if abs >= self.segment_data_end {
            return Ok(CueProbe::OutOfSegment);
        }
        self.input.seek(SeekFrom::Start(abs))?;
        let e = match read_element_header(&mut *self.input) {
            Ok(e) => e,
            Err(_) => return Ok(CueProbe::NotCluster),
        };
        if e.id != ids::CLUSTER {
            return Ok(CueProbe::NotCluster);
        }
        let body_start = self.input.stream_position()?;
        let declared_end = if e.size == VINT_UNKNOWN_SIZE {
            None
        } else {
            Some(body_start.saturating_add(e.size))
        };
        // Leading-children walk for the Timestamp (§5.1.3.1 — SHOULD be
        // the first child; tolerate CRC-32 / Position / PrevSize /
        // SilentTracks in front, mirroring the Cues-less scan).
        let limit = declared_end
            .unwrap_or(self.segment_data_end)
            .min(self.segment_data_end);
        let mut timestamp = None;
        while self.input.stream_position()? < limit {
            let c = match read_element_header(&mut *self.input) {
                Ok(c) => c,
                Err(_) => break,
            };
            match c.id {
                ids::TIMECODE => {
                    timestamp = read_uint(&mut *self.input, c.size as usize).ok();
                    break;
                }
                ids::CRC32 | ids::POSITION | ids::PREV_SIZE | ids::SILENT_TRACKS => {
                    if skip(&mut *self.input, c.size).is_err() {
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(CueProbe::Cluster {
            body_start,
            declared_end,
            timestamp,
        })
    }

    /// The resilient `seek_to` verification: is the cue's landing a lie
    /// bad enough to lose or misplace the stream? Only the classes that
    /// would — a target that isn't a Cluster inside the Segment, or a
    /// Cluster whose `Timestamp` proves the `CueTime` impossible
    /// (silent overshoot). The fine-grained `CueRelativePosition` /
    /// `CueBlockNumber` lies are *not* checked here: `seek_to` already
    /// degrades those to a cluster-start walk, which lands correctly.
    /// The slack is the *global* maximum over all tracks rather than the
    /// seeked track's own: a virtual-track seek resolves through source
    /// tracks' cues (§18.8 Cues union), so the seeked track's
    /// `TrackTimestampScale` may not be the one that governs the cue —
    /// the global maximum stays sound for every entry.
    fn cue_landing_lie(&mut self, abs: u64, cue_time: u64) -> Result<Option<CueLieKind>> {
        let slack = (0..self.track_number_by_index.len())
            .map(|ix| self.cue_slack_ticks(self.track_number_by_index[ix]))
            .max()
            .unwrap_or(32768);
        Ok(match self.probe_cue_target(abs)? {
            CueProbe::OutOfSegment => Some(CueLieKind::TargetOutOfSegment),
            CueProbe::NotCluster => Some(CueLieKind::TargetNotCluster),
            CueProbe::Cluster {
                timestamp: Some(tc),
                ..
            } if tc > cue_time.saturating_add(slack) => Some(CueLieKind::TimestampImpossible),
            CueProbe::Cluster { .. } => None,
        })
    }

    /// Slack, in Segment Ticks, within which a Cluster `Timestamp` may
    /// legally exceed a `CueTime` promising a Block in that Cluster:
    /// RFC 9559 §11.2 — Block absolute time = `Cluster Timestamp + rel ×
    /// TrackTimestampScale` with `rel` a 16-bit signed Track-Tick count,
    /// so `Timestamp <= CueTime + 32768 × TrackTimestampScale` for any
    /// containable Block. Uses `max(TrackTimestampScale, 1.0)` (spec
    /// default `1.0`, §5.1.4.1.15) so a sub-1.0 scale only loosens the
    /// bound — the check can never false-positive on a spec-legal file.
    fn cue_slack_ticks(&self, track_number: u64) -> u64 {
        let tts = self
            .track_index_by_number
            .get(&track_number)
            .and_then(|&ix| self.track_timing.get(ix as usize))
            .map(|t| t.track_timestamp_scale())
            .unwrap_or(1.0);
        let slack = 32768.0_f64 * tts.max(1.0);
        if slack.is_finite() && slack < u64::MAX as f64 {
            slack.ceil() as u64
        } else {
            u64::MAX
        }
    }

    /// Count `SimpleBlock` / `BlockGroup` children of a Cluster body,
    /// stopping at `need` (the audit only asks "are there at least n?").
    /// Tolerant: an unparseable / self-inconsistent child ends the count
    /// — bytes that can't be walked can't be the promised Block.
    fn count_cluster_blocks(&mut self, body_start: u64, body_end: u64, need: u64) -> Result<u64> {
        let mut count: u64 = 0;
        let mut pos = body_start;
        while pos < body_end && count < need {
            self.input.seek(SeekFrom::Start(pos))?;
            let child = match read_element_header(&mut *self.input) {
                Ok(c) => c,
                Err(_) => break,
            };
            if child.id == ids::SIMPLE_BLOCK || child.id == ids::BLOCK_GROUP {
                count += 1;
            }
            let child_body_start = self.input.stream_position()?;
            let next = child_body_start.saturating_add(child.size);
            if next > body_end || next <= pos {
                break;
            }
            pos = next;
        }
        Ok(count)
    }

    /// Per-Cluster typed records (RFC 9559 §5.1.3.2 — `Position`,
    /// §5.1.3.3 — `PrevSize`) appended in first-encounter order as the
    /// demuxer opens each Cluster through [`Demuxer::next_packet`] /
    /// [`Demuxer::seek_to`].
    ///
    /// Each [`ClusterRecord`] carries the Cluster's absolute body-offset
    /// (the byte right after its id+size header) along with the optional
    /// `Position` and `PrevSize` child values when present. A Cluster is
    /// recorded at most once even when a back-then-forward seek revisits
    /// it — the `body_offset` field is the dedup key.
    ///
    /// `Position` and `PrevSize` are both informational and optional —
    /// many writers omit them, especially `PrevSize` on the first
    /// Cluster of a Segment. Consumers walking this slice can:
    ///
    /// * Verify a recorded `Position` matches the actual on-disk offset
    ///   (subtract `segment_data_start` plus the Cluster's header
    ///   length from `body_offset` to recover the expected value) and
    ///   reject damaged files where the two disagree;
    /// * Build a reverse walker on top of `PrevSize` that steps back
    ///   across the previous Cluster without re-scanning the Segment
    ///   from the SeekHead / Cues;
    /// * Detect a live stream by seeing `Some(0)` `Position` values
    ///   (the §5.1.3.2 spec convention for streams with no known
    ///   Cluster offsets ahead of time).
    ///
    /// Returned in the order the Clusters were first opened. The slice
    /// grows as more Clusters are walked, so callers that want the full
    /// per-Cluster record set should drain the file via `next_packet`
    /// (or seek to every Cluster of interest) first.
    pub fn cluster_records(&self) -> &[ClusterRecord] {
        &self.cluster_records
    }

    /// The typed `Cues > CuePoint` seek index (RFC 9559 §5.1.5.1), in
    /// document order.
    ///
    /// [`Demuxer::seek_to`] consumes a denormalised, sorted projection of
    /// this index internally; `cue_points` instead surfaces the full
    /// on-disk tree the seek path collapses, so a caller can:
    ///
    /// * read per-cue `CueDuration` (§5.1.5.1.2.4) — e.g. to honour the
    ///   §22.1 recommendation that subtitle cues carry a duration;
    /// * read `CueBlockNumber` (§5.1.5.1.2.5) and `CueCodecState`
    ///   (§5.1.5.1.2.6) for finer-grained or codec-state-aware seeking;
    /// * walk `CueReference` (§5.1.5.1.2.7) entries to discover the
    ///   Blocks a referenced Block depends on;
    /// * re-mux the `Cues` element with every sub-element preserved.
    ///
    /// Each [`CuePoint`] pairs an absolute `CueTime` (in Segment Ticks —
    /// the file's `TimestampScale`, not microseconds) with one or more
    /// [`CueTrackPositions`]. The index is populated whether the `Cues`
    /// element sits before the first Cluster or after the last (the late
    /// best-effort rescan path feeds the same typed collector). Returns an
    /// empty slice when the file has no `Cues` element.
    pub fn cue_points(&self) -> &[CuePoint] {
        &self.cue_points
    }

    /// The typed `SeekHead > Seek` index (RFC 9559 §5.1.1), in document
    /// order.
    ///
    /// The `SeekHead` (a.k.a. MetaSeek, RFC 9559 §4.5 / §6.3) is an index
    /// of where each Top-Level Element lives in the Segment, letting a
    /// reader jump straight to `Cues` / `Tracks` / `Tags` / `Chapters` /
    /// `Attachments` / a second `SeekHead` without scanning the file. This
    /// demuxer does **not** rely on the `SeekHead` to navigate — it walks
    /// the Segment children directly and uses the `Cues` element for time
    /// seeks — so this accessor is a pure inspection / re-mux surface.
    /// Callers can:
    ///
    /// * resolve each [`SeekEntry::seek_id`] against the [`crate::ids`]
    ///   constants to discover which Top-Level Elements the writer indexed;
    /// * add [`SeekEntry::seek_position`] (a Segment Position, Section 16)
    ///   to the Segment data-start to get an absolute file offset;
    /// * re-mux the `SeekHead` entry-for-entry, preserving even references
    ///   to elements this build doesn't recognise (the raw `SeekID` bytes
    ///   survive via [`SeekEntry::seek_id_bytes`]).
    ///
    /// When a file uses the §6.3 two-`SeekHead` layout (`maxOccurs: 2`),
    /// the entries from both SeekHeads accumulate here in document order.
    /// Returns an empty slice when the file carries no `SeekHead` element
    /// (legal — its use is only RECOMMENDED, §6.3).
    pub fn seek_entries(&self) -> &[SeekEntry] {
        &self.seek_entries
    }

    /// Register a Cluster at `body_start` on the typed-record list if
    /// not already present. Idempotent across re-seeks — a back-then-
    /// forward seek that revisits the same Cluster reuses the existing
    /// row instead of pushing a duplicate.
    fn register_cluster_record(&mut self, body_start: u64) {
        if self.cluster_record_by_offset.contains_key(&body_start)
            || self.cluster_records.len() >= MAX_CLUSTER_RECORDS
        {
            return;
        }
        let idx = self.cluster_records.len();
        self.cluster_records.push(ClusterRecord {
            body_offset: body_start,
            position: None,
            prev_size: None,
            silent_track_numbers: Vec::new(),
            encrypted_blocks: Vec::new(),
        });
        self.cluster_record_by_offset.insert(body_start, idx);
    }

    /// Attach a `Position` value (RFC 9559 §5.1.3.2) to the Cluster
    /// record keyed by `body_start`. No-op when the record is missing —
    /// the on-disk element ordering guarantees the record was pushed
    /// when the Cluster's id+size header was parsed, so this only
    /// happens if a malformed file emits `Position` outside a Cluster
    /// the demuxer recognised.
    fn set_cluster_position(&mut self, body_start: u64, v: u64) {
        if let Some(&idx) = self.cluster_record_by_offset.get(&body_start) {
            self.cluster_records[idx].position = Some(v);
        }
    }

    /// Attach a `PrevSize` value (RFC 9559 §5.1.3.3) to the Cluster
    /// record keyed by `body_start`. No-op when the record is missing —
    /// see [`Self::set_cluster_position`] for the why.
    fn set_cluster_prev_size(&mut self, body_start: u64, v: u64) {
        if let Some(&idx) = self.cluster_record_by_offset.get(&body_start) {
            self.cluster_records[idx].prev_size = Some(v);
        }
    }

    /// Attach `SilentTrackNumber` values (RFC 9559 Appendix A.2) parsed
    /// from a Cluster's `SilentTracks` (A.1) master to the record keyed by
    /// `body_start`. No-op when the record is missing — see
    /// [`Self::set_cluster_position`] for the why. Appends rather than
    /// replaces, so a (malformed) second `SilentTracks` in one Cluster
    /// accumulates instead of clobbering.
    fn set_cluster_silent_tracks(&mut self, body_start: u64, mut nums: Vec<u64>) {
        if let Some(&idx) = self.cluster_record_by_offset.get(&body_start) {
            self.cluster_records[idx]
                .silent_track_numbers
                .append(&mut nums);
        }
    }

    /// Append an `EncryptedBlock` payload (RFC 9559 Appendix A.15) to the
    /// Cluster record keyed by `body_start`. No-op when the record is
    /// missing — see [`Self::set_cluster_position`] for the why. The bytes
    /// are recorded verbatim; the container never decrypts them.
    fn push_cluster_encrypted_block(&mut self, body_start: u64, bytes: Vec<u8>) {
        if let Some(&idx) = self.cluster_record_by_offset.get(&body_start)
            && self.encrypted_bytes_kept.saturating_add(bytes.len() as u64)
                <= MAX_ENCRYPTED_BLOCK_BYTES
        {
            self.encrypted_bytes_kept += bytes.len() as u64;
            self.cluster_records[idx].encrypted_blocks.push(bytes);
        }
    }

    /// Typed `Chapters\EditionEntry` tree (RFC 9559 §5.1.7) parsed from
    /// the Segment.
    ///
    /// Surfaces information the flattened [`Demuxer::metadata`] view drops:
    /// every [`Edition`] keeps its [`Edition::default`] /
    /// [`Edition::ordered`] flags and [`Edition::uid`]; every [`Chapter`]
    /// keeps its [`Chapter::uid`], [`Chapter::string_uid`],
    /// [`Chapter::hidden`] flag, full nanosecond-precision
    /// [`Chapter::time_start_ns`] / [`Chapter::time_end_ns`], **all**
    /// multilingual [`Chapter::displays`] rows (the flat view picks one
    /// title), and any nested [`Chapter::children`].
    ///
    /// Returned in the order editions and atoms appear in the Segment.
    /// Empty when the file carries no `Chapters` element.
    pub fn chapters(&self) -> &[Edition] {
        &self.editions
    }

    /// Typed `Attachments\AttachedFile` list (RFC 9559 §5.1.6) parsed
    /// from the Segment.
    ///
    /// Surfaces information the flattened [`Demuxer::metadata`] view
    /// drops: every [`Attachment`] keeps its 1-based [`Attachment::index`],
    /// [`Attachment::filename`], [`Attachment::mime_type`],
    /// [`Attachment::description`], [`Attachment::uid`] (for matching
    /// `Tags.Targets.TagAttachmentUID` scopes), and the on-disk byte range
    /// (`data_offset` + `data_size`) of the `FileData` payload — passed
    /// to [`MkvDemuxer::attachment_data`] to fetch the actual bytes on
    /// demand without paying for them at open time.
    ///
    /// Returned in segment order. Empty when the file carries no
    /// `Attachments` element.
    pub fn attachments(&self) -> &[Attachment] {
        &self.attachments
    }

    /// Read an attachment's `FileData` payload bytes on demand.
    ///
    /// `index` is the 1-based [`Attachment::index`] surfaced by
    /// [`MkvDemuxer::attachments`] — the same `N` used in the
    /// `attachment:N:*` metadata keys.
    ///
    /// Reads exactly [`Attachment::data_size`] bytes from
    /// [`Attachment::data_offset`] in the input stream. The reader's
    /// position is restored afterwards, so calling this between
    /// `next_packet` calls (or while the demuxer is mid-cluster) is
    /// safe.
    ///
    /// Returns `Err(Error::invalid)` if `index` is out of range or
    /// `0` (attachments are 1-indexed).
    pub fn attachment_data(&mut self, index: u32) -> Result<Vec<u8>> {
        if index == 0 {
            return Err(Error::invalid(
                "MKV: attachment index must be 1-based (got 0)",
            ));
        }
        let att = self
            .attachments
            .iter()
            .find(|a| a.index == index)
            .ok_or_else(|| Error::invalid(format!("MKV: no attachment with index {index}")))?;
        let offset = att.data_offset;
        let size = att.data_size;
        // Save and restore the caller's reader position so a payload fetch
        // between `next_packet` calls doesn't shift the cluster walker.
        let saved_pos = self.input.stream_position()?;
        self.input.seek(SeekFrom::Start(offset))?;
        // `Read::take(n).read_to_end()` grows the destination only as bytes
        // actually arrive — defensive against the file being truncated below
        // the recorded `data_size`. Matches the allocation discipline in
        // `ebml::read_bytes`.
        let mut out = Vec::new();
        let n = (&mut *self.input).take(size).read_to_end(&mut out)?;
        // Restore reader position regardless of the read outcome.
        self.input.seek(SeekFrom::Start(saved_pos))?;
        if (n as u64) != size {
            return Err(Error::invalid(format!(
                "MKV: attachment {index} payload truncated (got {n} of {size} bytes)"
            )));
        }
        Ok(out)
    }

    /// `TrackOperation` (RFC 9559 §5.1.4.1.30) for the stream at
    /// `stream_index`, or `None` when that track is an ordinary (non-virtual)
    /// track.
    ///
    /// A `TrackOperation` marks a *virtual* track assembled from other
    /// tracks: either a stereoscopic 3D track combining video planes
    /// ([`TrackOperation::planes`]) or a track joining several other tracks'
    /// Blocks into one timeline ([`TrackOperation::join_tracks`]). The
    /// referenced tracks are reported as [`TrackRef`]s carrying both the
    /// on-disk `TrackUID` and, when resolvable, the matching stream index.
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn track_operation(&self, stream_index: u32) -> Option<&TrackOperation> {
        self.track_operations
            .get(stream_index as usize)
            .and_then(|o| o.as_ref())
    }

    /// All per-stream `TrackOperation`s (RFC 9559 §5.1.4.1.30), indexed by
    /// stream index. The slice has one entry per stream — `None` for
    /// ordinary tracks, `Some` for virtual tracks. See
    /// [`MkvDemuxer::track_operation`] for the semantics.
    pub fn track_operations(&self) -> &[Option<TrackOperation>] {
        &self.track_operations
    }

    /// Enable or disable TrackOperation *application* (RFC 9559 §18.8) —
    /// the synthesis that lets a caller read a virtual track like any real
    /// one. Off by default: virtual tracks are then only *described*
    /// (via [`MkvDemuxer::track_operations`]) and never yield packets of
    /// their own.
    ///
    /// While enabled, every packet whose stream is referenced by a virtual
    /// track's `TrackOperation` is followed by a synthesised copy carrying
    /// the virtual track's stream index and the source Block's bytes,
    /// timestamps, duration, flags, and side channels (`BlockAdditions` /
    /// `BlockGroup` meta) — §18.8's "the Block elements (from BlockGroup
    /// and SimpleBlock) of all the tracks SHOULD be used as if they were
    /// defined for this new virtual Track", applied to both
    /// `TrackJoinBlocks` and `TrackCombinePlanes` references. Filtering
    /// `next_packet` results on the virtual track's stream index therefore
    /// reads the virtual track's merged stream;
    /// [`MkvDemuxer::virtual_packet_origin`] identifies, per synthesised
    /// packet, the source stream and the reference (plane role / join)
    /// that pulled it in. Source tracks keep emitting their own packets
    /// unchanged — a reader that only wants the sources ignores the
    /// virtual index, and vice versa.
    ///
    /// Ordering: synthesised copies are queued immediately after their
    /// source frame, so the virtual stream preserves the writer's Block
    /// interleave. Storage order is coding order (§10 — "Frames using
    /// references SHOULD be stored in 'coding order'"), which is exactly
    /// the order a downstream decoder needs; the container never re-sorts
    /// by PTS. Where two joined Blocks carry overlapping timestamps, §18.8
    /// leaves the handling "up to the underlying system" — this Reader
    /// forwards both in storage order. When one source frame feeds several
    /// references, the copies land in a deterministic order: virtual
    /// tracks by ascending stream index; within one `TrackOperation`,
    /// `TrackCombinePlanes` references before `TrackJoinBlocks`
    /// references, each in on-disk order.
    ///
    /// Non-appliable references synthesise nothing: a dangling
    /// `TrackPlaneUID` / `TrackJoinUID` (no matching track in the Segment)
    /// and a self-reference. A virtual track referencing another virtual
    /// track receives only that track's *on-disk* Blocks (a virtual track
    /// normally has none) — application is not cascaded, matching the
    /// spec's silence on nested operations.
    ///
    /// The toggle may be flipped at any time; it affects Blocks de-laced
    /// after the call (already-queued packets are unaffected). Works
    /// identically on the strict and resilient open paths.
    pub fn set_apply_track_operations(&mut self, enabled: bool) {
        self.apply_track_operations = enabled;
    }

    /// Whether TrackOperation application (RFC 9559 §18.8) is currently
    /// enabled — see [`MkvDemuxer::set_apply_track_operations`].
    pub fn applies_track_operations(&self) -> bool {
        self.apply_track_operations
    }

    /// Provenance of the most recently returned packet when that packet
    /// was synthesised by TrackOperation application (RFC 9559 §18.8):
    /// `Some` exactly when the packet's stream index names a virtual track
    /// and the bytes came from one of its source tracks' Blocks. `None`
    /// for every packet read from its own track's Block (the entire
    /// stream when application is disabled), before the first
    /// `next_packet`, and after a seek.
    ///
    /// Same read-after-`next_packet` call discipline as
    /// [`MkvDemuxer::block_additions`].
    pub fn virtual_packet_origin(&self) -> Option<VirtualPacketOrigin> {
        self.last_virtual_origin
    }

    /// Cues-union seek fallback for a virtual track (RFC 9559 §18.8: the
    /// Cues for a virtual track "SHOULD be the union of the Cues elements
    /// for each of the tracks it's composed of" — but files commonly index
    /// only the real tracks). Called by `seek_to` when TrackOperation
    /// application is enabled, the target stream is a virtual track, and
    /// the file carries no Cues rows for the virtual track's own number.
    ///
    /// Resolves the per-source best cue (last at or before the target,
    /// else the source's first cue) for every applied source reference and
    /// picks the candidate with the **smallest** cluster offset — the
    /// conservative landing that can't skip any other source's Blocks at
    /// or after the target. The returned tuple deliberately carries no
    /// `CueRelativePosition` / `CueBlockNumber` (the cluster is walked
    /// from its start): a per-source exact-block jump would step over the
    /// other sources' Blocks stored earlier in the same Cluster.
    ///
    /// Returns `None` when application is disabled, the stream is not a
    /// virtual track, or no source has any cue — the caller then reports
    /// the same `Unsupported` error as an ordinary cue-less track.
    fn virtual_seek_cue(
        &self,
        stream_index: u32,
        target_ticks: u64,
    ) -> Option<(u64, u64, Option<u64>, Option<u64>)> {
        if !self.apply_track_operations {
            return None;
        }
        let op = self.track_operations.get(stream_index as usize)?.as_ref()?;
        let sources = op
            .planes
            .iter()
            .map(|p| p.track.stream_index)
            .chain(op.join_tracks.iter().map(|j| j.stream_index));
        let mut best: Option<(u64, u64)> = None; // (time, cluster_offset)
        for src in sources.flatten() {
            if src == stream_index {
                continue;
            }
            let Some(&tn) = self.track_number_by_index.get(src as usize) else {
                continue;
            };
            let mut src_best: Option<&CueEntry> = None;
            for c in self.cues.iter().filter(|c| c.track == tn) {
                if c.time <= target_ticks {
                    src_best = Some(c);
                } else {
                    break;
                }
            }
            let src_best = src_best.or_else(|| self.cues.iter().find(|c| c.track == tn));
            if let Some(c) = src_best {
                match best {
                    Some((_, off)) if off <= c.cluster_offset => {}
                    _ => best = Some((c.time, c.cluster_offset)),
                }
            }
        }
        best.map(|(time, off)| (time, off, None, None))
    }

    /// `BlockAdditionMapping`s (RFC 9559 §5.1.4.1.17) for the stream at
    /// `stream_index`, in on-disk order. Returns an empty slice when the
    /// `TrackEntry` carried no `BlockAdditionMapping` child (the common
    /// case — only tracks that use `BlockAdditional` to extend their
    /// format declare mappings).
    ///
    /// Each [`BlockAdditionMapping`] in the returned slice describes one
    /// `BlockAddID` value the track is allowed to attach to its
    /// `BlockGroup > BlockAdditions > BlockMore` payloads. The mapping
    /// itself carries no payload — the per-frame `BlockAdditional` bytes
    /// stay in the codec/extension's hands; the container only declares
    /// the *shape* of the side channel (which `BlockAddID` values are in
    /// use, what registered [`addid_type`](BlockAdditionMapping::addid_type)
    /// each follows, any per-track
    /// [`extra_data`](BlockAdditionMapping::extra_data) the type
    /// interpreter consults).
    ///
    /// Returns an empty slice for an out-of-range `stream_index`.
    pub fn block_addition_mappings(&self, stream_index: u32) -> &[BlockAdditionMapping] {
        self.block_addition_mappings
            .get(stream_index as usize)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// All per-stream `BlockAdditionMapping` lists (RFC 9559 §5.1.4.1.17),
    /// indexed by stream index. The slice has one `Vec` per stream —
    /// empty when the corresponding `TrackEntry` carried no
    /// `BlockAdditionMapping` child. See
    /// [`MkvDemuxer::block_addition_mappings`] for the semantics.
    pub fn all_block_addition_mappings(&self) -> &[Vec<BlockAdditionMapping>] {
        &self.block_addition_mappings
    }

    /// The `TrackTranslate` masters (RFC 9559 §5.1.4.1.27) declared on the
    /// `TrackEntry` for the stream at `stream_index`, in on-disk order.
    /// Returns an empty slice when the `TrackEntry` carried no
    /// `TrackTranslate` child (the common case — the element only appears on
    /// files whose Chapter Codec addresses specific tracks, e.g. DVD-menu
    /// chapters), or when `stream_index` is out of range.
    ///
    /// Each [`TrackTranslate`] maps this track to the value a Chapter Codec
    /// (`TrackTranslate::codec`) uses to name it (`TrackTranslate::track_id`,
    /// surfaced verbatim — its format is defined by the chapter codec, **not**
    /// the Matroska `TrackUID` / `TrackNumber` space). The `TrackEntry`-level
    /// twin of [`MkvDemuxer::segment_linking`]'s `ChapterTranslate`.
    pub fn track_translates(&self, stream_index: u32) -> &[TrackTranslate] {
        self.track_translates
            .get(stream_index as usize)
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// All per-stream `TrackTranslate` lists (RFC 9559 §5.1.4.1.27), indexed
    /// by stream index. The slice has one `Vec` per stream — empty when the
    /// corresponding `TrackEntry` carried no `TrackTranslate` child. See
    /// [`MkvDemuxer::track_translates`].
    pub fn all_track_translates(&self) -> &[Vec<TrackTranslate>] {
        &self.track_translates
    }

    /// The reclaimed Appendix-A `TrackEntry`-level legacy elements (RFC 9559
    /// Appendix A.19..A.23 + A.28..A.32) for the stream at `stream_index`,
    /// folded into one typed [`TrackLegacy`] record. Returns `None` when the
    /// `TrackEntry` carried none of them (the common case for a modern file —
    /// the typed surface never synthesises a hollow record) or when
    /// `stream_index` is out of range.
    ///
    /// These are historical Matroska `TrackEntry` children the RFC 9559 core
    /// body no longer documents but whose Element IDs remain reserved: the
    /// `CodecSettings` / `CodecInfoURL` / `CodecDownloadURL` / `CodecDecodeAll`
    /// codec-description metadata, the ordered `TrackOverlay` fallback list,
    /// and the DivXTrickTrack Smooth-FF/RW pairing quintet. The container
    /// surfaces them verbatim for a faithful re-mux and never interprets them.
    pub fn track_legacy(&self, stream_index: u32) -> Option<&TrackLegacy> {
        self.track_legacy.get(stream_index as usize)?.as_ref()
    }

    /// All per-stream [`TrackLegacy`] records (RFC 9559 Appendix A.19..A.23 +
    /// A.28..A.32), indexed by stream index. Each slot is `None` when the
    /// corresponding `TrackEntry` carried no legacy element. See
    /// [`MkvDemuxer::track_legacy`].
    pub fn all_track_legacy(&self) -> &[Option<TrackLegacy>] {
        &self.track_legacy
    }

    /// `MaxBlockAdditionID` (RFC 9559 §5.1.4.1.16) for the stream at
    /// `stream_index` — the maximum `BlockAddID` (§5.1.3.5.2.3) value any
    /// of the track's Blocks may carry. The spec default `0` is
    /// materialised: a `TrackEntry` with no `MaxBlockAdditionID` child
    /// decodes as `0`, the spec's "there is no BlockAdditions for this
    /// track" signal. Returns `None` only for an out-of-range
    /// `stream_index`.
    pub fn max_block_addition_id(&self, stream_index: u32) -> Option<u64> {
        self.max_block_addition_ids
            .get(stream_index as usize)
            .copied()
    }

    /// The [`BlockAddition`]s (RFC 9559 §5.1.3.5.2) attached to the most
    /// recently returned packet — empty for packets that came from a
    /// `SimpleBlock` (the element only exists on `BlockGroup`), from a
    /// `BlockGroup` with no `BlockAdditions` child (the common case), or
    /// when no packet has been returned yet / the last call was a seek.
    ///
    /// Call pattern: `next_packet()` first, then `block_additions()`
    /// before the next `next_packet()` / `seek_to` call — each returned
    /// packet replaces the surface. Entries are in on-disk `BlockMore`
    /// order, each pairing a `BlockAddID` (§5.1.3.5.2.3, default `1` =
    /// codec-defined) with its verbatim `BlockAdditional` payload
    /// (§5.1.3.5.2.2). For a laced Block, every de-laced frame reports
    /// the same additions — the spec attaches the element to the Block
    /// as a whole, not to individual laced frames.
    ///
    /// Interpretation of the bytes is out of container scope: id `1` is
    /// codec-defined (e.g. the WebM alpha plane when the track's
    /// [`MkvDemuxer::video_alpha_mode`] is `Present`); ids `>= 2` are
    /// described by the matching
    /// [`MkvDemuxer::block_addition_mappings`] entry on the track.
    pub fn block_additions(&self) -> &[BlockAddition] {
        self.last_block_additions
            .as_deref()
            .map(|v| v.as_slice())
            .unwrap_or(&[])
    }

    /// The [`BlockGroupMeta`] (RFC 9559 §5.1.3.5.4..§5.1.3.5.7 —
    /// `ReferenceBlock`, `ReferencePriority`, `CodecState`,
    /// `DiscardPadding`) attached to the most recently returned packet, or
    /// `None` when that packet came from a `SimpleBlock` or from a
    /// `BlockGroup` whose only non-`Block` children were `BlockAdditions`
    /// and/or `BlockDuration` (both surfaced elsewhere — additions through
    /// [`MkvDemuxer::block_additions`], duration on the packet itself).
    ///
    /// Same call discipline as [`MkvDemuxer::block_additions`]: read it
    /// after `next_packet()` and before the next `next_packet()` /
    /// `seek_to`. For a laced Block every de-laced frame reports the same
    /// meta — the `BlockGroup` children attach to the Block as a whole.
    ///
    /// Note `ReferenceBlock`'s *presence* (rather than this surface) drives
    /// the packet's keyframe flag: a `BlockGroup` with no `ReferenceBlock`
    /// yields `keyframe = true`, mirroring §5.1.3.5.5. The values here let a
    /// caller reconstruct the exact reference graph the Writer recorded.
    pub fn block_group_meta(&self) -> Option<&BlockGroupMeta> {
        self.last_block_group_meta.as_deref()
    }

    /// [`TrackAudienceFlags`] (RFC 9559 §5.1.4.1.6..§5.1.4.1.11) for the
    /// stream at `stream_index`.
    ///
    /// The returned record folds the six per-track audience flags —
    /// `FlagForced` (§5.1.4.1.6), `FlagHearingImpaired` (§5.1.4.1.7),
    /// `FlagVisualImpaired` (§5.1.4.1.8), `FlagTextDescriptions`
    /// (§5.1.4.1.9), `FlagOriginal` (§5.1.4.1.10),
    /// `FlagCommentary` (§5.1.4.1.11) — into one typed surface. Spec
    /// defaults are materialised asymmetrically: `FlagForced`'s default
    /// `0` always lands ([`TrackAudienceFlags::forced`] is a bare `bool`),
    /// while the `minver: 4` flags carry no spec default and stay
    /// `Option<bool>` so callers can distinguish "writer was silent" from
    /// "writer explicitly cleared the flag" (the §5.1.4.1.7..§5.1.4.1.11
    /// "Set to 1 if and only if …" wording makes that distinction load-
    /// bearing).
    ///
    /// Every track surfaces a record — including audio / video / button
    /// tracks where `FlagForced`'s "applies only to subtitles" note makes
    /// the flag semantically irrelevant. The spec puts the elements on
    /// `TrackEntry` itself with `minOccurs: 1` for `FlagForced`, so the
    /// typed surface mirrors that universality and trusts the caller to
    /// apply each flag only where it makes sense for the track's
    /// `TrackType` / `CodecID`.
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn track_audience_flags(&self, stream_index: u32) -> Option<&TrackAudienceFlags> {
        self.track_audience_flags.get(stream_index as usize)
    }

    /// All per-stream [`TrackAudienceFlags`] (RFC 9559
    /// §5.1.4.1.6..§5.1.4.1.11), indexed by stream index. The slice has
    /// one entry per stream. See [`MkvDemuxer::track_audience_flags`] for
    /// the semantics.
    pub fn all_track_audience_flags(&self) -> &[TrackAudienceFlags] {
        &self.track_audience_flags
    }

    /// [`TrackAudio`] (RFC 9559 §5.1.4.1.29) for the stream at
    /// `stream_index`, or `None` when the `TrackEntry` carried no `Audio`
    /// sub-master.
    ///
    /// The returned record folds the four `Audio` children into one typed
    /// surface — [`TrackAudio::sampling_frequency`] (§5.1.4.1.29.1, default
    /// `8000.0`), [`TrackAudio::output_sampling_frequency`] (§5.1.4.1.29.2,
    /// Table 19 derived default = `SamplingFrequency`),
    /// [`TrackAudio::channels`] (§5.1.4.1.29.3, default `1`), and
    /// [`TrackAudio::bit_depth`] (§5.1.4.1.29.4, no spec default,
    /// `Option<u64>`). Spec defaults are materialised uniformly so an
    /// `Audio` master with no explicit children still surfaces meaningful
    /// numbers; the `output_sampling_frequency_explicit` accessor preserves
    /// the on-disk presence for re-muxers and SBR-detection callers.
    ///
    /// The accessor surfaces a record only when the on-disk `TrackEntry`
    /// carried an `Audio` master at all — non-audio tracks return `None`
    /// (a video / subtitle / button track legally omits the master), as
    /// does a malformed audio track that emitted no `Audio` child.
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn track_audio(&self, stream_index: u32) -> Option<&TrackAudio> {
        self.track_audio
            .get(stream_index as usize)
            .and_then(|o| o.as_ref())
    }

    /// All per-stream [`TrackAudio`] records (RFC 9559 §5.1.4.1.29),
    /// indexed by stream index. `None` slots mark tracks that carried no
    /// `Audio` sub-master (normally non-audio tracks). See
    /// [`MkvDemuxer::track_audio`] for the per-field semantics.
    pub fn all_track_audio(&self) -> &[Option<TrackAudio>] {
        &self.track_audio
    }

    /// [`TrackTiming`] (RFC 9559 §5.1.4.1.13..§5.1.4.1.15) for the stream at
    /// `stream_index` — the track's `DefaultDuration`,
    /// `DefaultDecodedFieldDuration`, and `TrackTimestampScale` folded into
    /// one record. Returns `None` only when `stream_index` is out of range;
    /// every valid track surfaces a record (the elements sit on `TrackEntry`
    /// directly, so there is no gating master). A track that carried none of
    /// the three elements surfaces a record with
    /// [`TrackTiming::default_duration`] / [`TrackTiming::default_decoded_field_duration`]
    /// `None` and [`TrackTiming::track_timestamp_scale`] `1.0` (the
    /// materialised §5.1.4.1.15 default) — distinguishable via
    /// [`TrackTiming::is_empty`].
    ///
    /// `DefaultDuration` is the container's nominal frame interval in
    /// nanoseconds; [`TrackTiming::nominal_frame_rate`] derives the fps from
    /// it when present.
    pub fn track_timing(&self, stream_index: u32) -> Option<&TrackTiming> {
        self.track_timing.get(stream_index as usize)
    }

    /// All per-stream [`TrackTiming`] records (RFC 9559
    /// §5.1.4.1.13..§5.1.4.1.15), indexed by stream index. One record per
    /// track. See [`MkvDemuxer::track_timing`] for the per-field semantics.
    pub fn all_track_timing(&self) -> &[TrackTiming] {
        &self.track_timing
    }

    /// [`TrackIdentity`] (RFC 9559 §5.1.4.1.18 / .19 / .20 / .23 / .4 / .5 /
    /// .12 / .24) for the stream at `stream_index` — the track's `Name`,
    /// `CodecName`, language pair (`Language` / `LanguageBCP47`), the three
    /// selection flags (`FlagEnabled` / `FlagDefault` / `FlagLacing`), and
    /// `AttachmentLink` folded into one record. Returns `None` only when
    /// `stream_index` is out of range; every valid track surfaces a record
    /// (the elements sit on `TrackEntry` directly, so there is no gating
    /// master). A track that carried none of them surfaces a record reporting
    /// [`TrackIdentity::is_default`] `true` — string fields `None`, all three
    /// flags at their materialised `1` default.
    ///
    /// This is the typed companion to the flat [`StreamInfo::params`] view,
    /// which only lifts the effective language onto
    /// [`CodecParameters::language`](oxideav_core::CodecParameters); the typed
    /// record additionally surfaces the human-readable names, both raw
    /// language forms, the selection flags, and the attachment link.
    pub fn track_identity(&self, stream_index: u32) -> Option<&TrackIdentity> {
        self.track_identity.get(stream_index as usize)
    }

    /// All per-stream [`TrackIdentity`] records (RFC 9559 §5.1.4.1.18 / .19 /
    /// .20 / .23 / .4 / .5 / .12 / .24), indexed by stream index. One record
    /// per track. See [`MkvDemuxer::track_identity`] for the per-field
    /// semantics.
    pub fn all_track_identity(&self) -> &[TrackIdentity] {
        &self.track_identity
    }

    /// [`TrackCodecTiming`] (RFC 9559 §5.1.4.1.25 + §5.1.4.1.26) for the stream
    /// at `stream_index` — the track's `CodecDelay` and `SeekPreRoll` folded
    /// into one record. Returns `None` only when `stream_index` is out of
    /// range; every valid track surfaces a record (the elements sit on
    /// `TrackEntry` directly, so there is no gating master). A track that
    /// carried neither element surfaces a record with
    /// [`TrackCodecTiming::codec_delay`] / [`TrackCodecTiming::seek_pre_roll`]
    /// `0` (the materialised spec defaults) — distinguishable from an explicit
    /// on-disk `0` via [`TrackCodecTiming::is_empty`] or the `*_explicit`
    /// accessors.
    ///
    /// `CodecDelay` is the encoder's built-in delay in nanoseconds (e.g. Opus
    /// pre-skip) that the player must subtract from each frame timestamp;
    /// `SeekPreRoll` is the nanoseconds of audio the decoder must decode after
    /// a seek before its output is valid.
    pub fn track_codec_timing(&self, stream_index: u32) -> Option<&TrackCodecTiming> {
        self.track_codec_timing.get(stream_index as usize)
    }

    /// All per-stream [`TrackCodecTiming`] records (RFC 9559 §5.1.4.1.25 +
    /// §5.1.4.1.26), indexed by stream index. One record per track. See
    /// [`MkvDemuxer::track_codec_timing`] for the per-field semantics.
    pub fn all_track_codec_timing(&self) -> &[TrackCodecTiming] {
        &self.track_codec_timing
    }

    /// `ContentEncodings` (RFC 9559 §5.1.4.1.31) for the stream at
    /// `stream_index`, or `None` when the track declares no encodings (the
    /// common case for plain, uncompressed/unencrypted tracks).
    ///
    /// A track's `ContentEncodings` describes the chain of transformations —
    /// compression and/or encryption — that were applied to its frame data
    /// and/or `CodecPrivate` before the bytes were written into Blocks. The
    /// container surfaces these *headers* only: it never decompresses or
    /// decrypts a frame. A caller that wants the raw codec bytes back must
    /// undo each [`ContentEncoding`] itself, iterating
    /// [`ContentEncodings::encodings`] front-to-back (the demuxer pre-sorts
    /// it into decode order — highest `ContentEncodingOrder` first, per
    /// §5.1.4.1.31.2).
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn content_encodings(&self, stream_index: u32) -> Option<&ContentEncodings> {
        self.content_encodings
            .get(stream_index as usize)
            .and_then(|o| o.as_ref())
    }

    /// All per-stream `ContentEncodings` (RFC 9559 §5.1.4.1.31), indexed by
    /// stream index. The slice has one entry per stream — `None` for tracks
    /// with no encodings. See [`MkvDemuxer::content_encodings`] for the
    /// semantics.
    pub fn all_content_encodings(&self) -> &[Option<ContentEncodings>] {
        &self.content_encodings
    }

    /// `VideoInterlacing` (RFC 9559 §5.1.4.1.28.1 + §5.1.4.1.28.2) for the
    /// stream at `stream_index`, or `None` when the track is not a video
    /// track / its `TrackEntry` carried no `Video` master.
    ///
    /// The returned [`VideoInterlacing`] folds `FlagInterlaced` and
    /// `FieldOrder` into a single typed pair: a `Video` master with no
    /// `FlagInterlaced` child decodes as [`FlagInterlaced::Undetermined`]
    /// (the spec default `0`), and an interlaced track with no explicit
    /// `FieldOrder` decodes as `Some(FieldOrder::Undetermined)` (the spec
    /// default `2`). `FieldOrder` is suppressed to `None` whenever the track
    /// is not [`FlagInterlaced::Interlaced`], per §5.1.4.1.28.2's "If
    /// FlagInterlaced is not set to 1, this element MUST be ignored".
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_interlacing(&self, stream_index: u32) -> Option<&VideoInterlacing> {
        self.video_interlacings
            .get(stream_index as usize)
            .and_then(|v| v.as_ref())
    }

    /// All per-stream `VideoInterlacing`s (RFC 9559 §5.1.4.1.28.1 +
    /// §5.1.4.1.28.2), indexed by stream index. The slice has one entry per
    /// stream — `None` for non-video tracks and for video tracks whose
    /// `TrackEntry` carried no `Video` master. See
    /// [`MkvDemuxer::video_interlacing`] for the semantics.
    pub fn video_interlacings(&self) -> &[Option<VideoInterlacing>] {
        &self.video_interlacings
    }

    /// `VideoGeometry` (RFC 9559 §5.1.4.1.28.8..§5.1.4.1.28.14) for the
    /// stream at `stream_index`, or `None` when the track is not a video
    /// track / its `TrackEntry` carried no `Video` master.
    ///
    /// The returned [`VideoGeometry`] folds `PixelCrop{Top,Bottom,Left,
    /// Right}` and the `DisplayWidth` / `DisplayHeight` / `DisplayUnit`
    /// triple into a single record. The §5.1.4.1.28.8..11 defaults (`0`)
    /// are always materialised; the derived §5.1.4.1.28.12 / §5.1.4.1.28.13
    /// defaults for `DisplayWidth` / `DisplayHeight`
    /// (`PixelWidth - PixelCropLeft - PixelCropRight` and the analogous
    /// height) are materialised only when `DisplayUnit == 0` (pixels), per
    /// the spec's "If the DisplayUnit of the same TrackEntry is 0, then the
    /// default value for DisplayWidth is ...; else, there is no default
    /// value". For any other `DisplayUnit` an absent element surfaces as
    /// `None`. Underflow in the derived default (a malformed file whose
    /// crops exceed the encoded width or height) also surfaces as `None`.
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_geometry(&self, stream_index: u32) -> Option<&VideoGeometry> {
        self.video_geometries
            .get(stream_index as usize)
            .and_then(|v| v.as_ref())
    }

    /// All per-stream `VideoGeometry`s (RFC 9559
    /// §5.1.4.1.28.8..§5.1.4.1.28.14), indexed by stream index. The slice
    /// has one entry per stream — `None` for non-video tracks and for video
    /// tracks whose `TrackEntry` carried no `Video` master. See
    /// [`MkvDemuxer::video_geometry`] for the semantics.
    pub fn video_geometries(&self) -> &[Option<VideoGeometry>] {
        &self.video_geometries
    }

    /// `VideoColour` (RFC 9559 §5.1.4.1.28.16) for the stream at
    /// `stream_index`, or `None` when the track is not a video track / its
    /// `Video` master carried no `Colour` child.
    ///
    /// The returned [`VideoColour`] folds `MatrixCoefficients`,
    /// `BitsPerChannel`, `Chroma{Subsampling,Cb}Subsampling{Horz,Vert}`,
    /// `ChromaSiting{Horz,Vert}`, `Range`, `TransferCharacteristics`,
    /// `Primaries`, `MaxCLL`, `MaxFALL` and the `MasteringMetadata` master
    /// into a single record. Spec defaults are materialised for the children
    /// that have one (matrix / transfer / primaries default `2` =
    /// unspecified; chroma siting / range / bits-per-channel default `0` =
    /// unspecified); children with no spec default (chroma subsampling,
    /// MaxCLL/MaxFALL) surface as `None` when absent. `MasteringMetadata`
    /// surfaces only when the file actually carried the master.
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_colour(&self, stream_index: u32) -> Option<&VideoColour> {
        self.video_colours
            .get(stream_index as usize)
            .and_then(|v| v.as_ref())
    }

    /// All per-stream `VideoColour`s (RFC 9559 §5.1.4.1.28.16), indexed by
    /// stream index. The slice has one entry per stream — `None` for
    /// non-video tracks and for video tracks whose `Video` master carried no
    /// `Colour` child. See [`MkvDemuxer::video_colour`] for the semantics.
    pub fn video_colours(&self) -> &[Option<VideoColour>] {
        &self.video_colours
    }

    /// `StereoMode` (RFC 9559 §5.1.4.1.28.3) for the stream at
    /// `stream_index`, or `None` when the track is not a video track / its
    /// `TrackEntry` carried no `Video` master.
    ///
    /// The §5.1.4.1.28.3 default `0` ([`StereoMode::Mono`]) is materialised:
    /// a `Video` master with no explicit `StereoMode` decodes as
    /// `Some(StereoMode::Mono)`, distinguishable from `None` (which means
    /// "no `Video` master at all"). Values outside §5.1.4.1.28.3 Table 5
    /// pass through the [`StereoMode::Other`] variant — §27.7 leaves the
    /// registry open for future additions.
    ///
    /// For multi-track stereo (`TrackOperation > TrackCombinePlanes`,
    /// §5.1.4.1.30.1) use [`MkvDemuxer::track_operation`] instead — the two
    /// surfaces are independent and a track MAY carry both (a single-track
    /// StereoMode plus a TrackOperation referring to plane siblings).
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_stereo_mode(&self, stream_index: u32) -> Option<StereoMode> {
        self.video_stereo_modes
            .get(stream_index as usize)
            .and_then(|v| *v)
    }

    /// All per-stream `StereoMode`s (RFC 9559 §5.1.4.1.28.3), indexed by
    /// stream index. The slice has one entry per stream — `None` for
    /// non-video tracks and for video tracks whose `TrackEntry` carried no
    /// `Video` master. See [`MkvDemuxer::video_stereo_mode`] for the
    /// semantics.
    pub fn video_stereo_modes(&self) -> &[Option<StereoMode>] {
        &self.video_stereo_modes
    }

    /// The parsed EBML header (RFC 8794 §11.2) of the file — `DocType`, the
    /// `DocTypeVersion` / `DocTypeReadVersion` pair (spec default `1`
    /// materialised when absent), and every well-formed `DocTypeExtension`
    /// (§11.2.9) declaration in document order.
    ///
    /// The demuxer only needs `DocType` to route the file (and validates it at
    /// open time), but this surface preserves the rest for inspection and
    /// faithful re-mux: a consumer can check `doc_type_read_version` against
    /// the maximum version it understands before reading, or enumerate the
    /// `doc_type_extensions` to see which experimental element sets the writer
    /// declared. See [`EbmlHeader`] for the field semantics.
    pub fn ebml_header(&self) -> &EbmlHeader {
        &self.ebml_header
    }

    /// `OldStereoMode` (RFC 9559 §5.1.4.1.28.5, id `0x53B9`) for the stream at
    /// `stream_index`, or `None` when the track carried no such legacy element.
    ///
    /// `OldStereoMode` is the "bogus" stereo-3D value libmatroska prior to
    /// 0.9.0 wrote at the wrong Element ID (`0x53B9` instead of `0x53B8`,
    /// §18.10). The spec marks it `maxver: 2` and tells Writers MUST NOT use
    /// it, but Readers MAY support legacy files by reading it — which is what
    /// this accessor does. The value space ([`OldStereoMode`], Table 7) is
    /// **incompatible** with the modern [`StereoMode`] (Table 5): only `0`
    /// (mono), `1` (right eye), `2` (left eye), `3` (both eyes) appear here,
    /// so the surface is deliberately kept separate from
    /// [`MkvDemuxer::video_stereo_mode`]. Values outside Table 7 pass through
    /// [`OldStereoMode::Other`].
    ///
    /// Unlike `video_stereo_mode`, **no** spec default is materialised — a
    /// modern file with no `OldStereoMode` element returns `None`, never a
    /// synthesised `Mono`. A caller reconstructing a legacy file's 3D intent
    /// should prefer the modern `StereoMode` when present and fall back to
    /// `OldStereoMode` only for a Matroska v2 / libmatroska-bug artifact.
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_old_stereo_mode(&self, stream_index: u32) -> Option<OldStereoMode> {
        self.video_old_stereo_modes
            .get(stream_index as usize)
            .and_then(|v| *v)
    }

    /// All per-stream `OldStereoMode`s (RFC 9559 §5.1.4.1.28.5), indexed by
    /// stream index. The slice has one entry per stream — `None` for every
    /// track that carried no `OldStereoMode` element (the common case; only
    /// legacy libmatroska-bug files carry it). See
    /// [`MkvDemuxer::video_old_stereo_mode`] for the semantics.
    pub fn video_old_stereo_modes(&self) -> &[Option<OldStereoMode>] {
        &self.video_old_stereo_modes
    }

    /// `Projection` (RFC 9559 §5.1.4.1.28.41) for the stream at
    /// `stream_index`, or `None` when the track is not a video track / its
    /// `Video` master carried no `Projection` child.
    ///
    /// The returned [`Projection`] folds `ProjectionType` (§5.1.4.1.28.42 —
    /// `Rectangular` / `Equirectangular` / `Cubemap` / `Mesh` /
    /// `Other(u64)` for values registered after RFC 9559, §27.15),
    /// `ProjectionPrivate` (§5.1.4.1.28.43 — the verbatim ISOBMFF box body),
    /// and the three pose floats (§5.1.4.1.28.44..46) into a single typed
    /// record. Spec defaults are materialised on the typed surface: an empty
    /// `Projection` master decodes as a fully-typed identity projection
    /// (rectangular + zero pose), distinguishable from `None` (which means
    /// "no `Projection` master at all" — the common case for ordinary 2D
    /// video).
    ///
    /// The pose triple is in degrees; the spec ranges are
    /// `[-180.0, 180.0]` for yaw and roll and `[-90.0, 90.0]` for pitch.
    /// The §5.1.4.1.28.46 worked example
    /// `<Projection><ProjectionPoseRoll>90</ProjectionPoseRoll></Projection>`
    /// round-trips with `projection_type == Rectangular`, `pose_roll == 90.0`,
    /// and the other components at `0.0`.
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_projection(&self, stream_index: u32) -> Option<&Projection> {
        self.video_projections
            .get(stream_index as usize)
            .and_then(|v| v.as_ref())
    }

    /// All per-stream `Projection`s (RFC 9559 §5.1.4.1.28.41), indexed by
    /// stream index. The slice has one entry per stream — `None` for
    /// non-video tracks and for video tracks whose `Video` master carried no
    /// `Projection` child. See [`MkvDemuxer::video_projection`] for the
    /// semantics.
    pub fn video_projections(&self) -> &[Option<Projection>] {
        &self.video_projections
    }

    /// `AlphaMode` (RFC 9559 §5.1.4.1.28.4) for the stream at
    /// `stream_index`, or `None` when the track is not a video track / its
    /// `TrackEntry` carried no `Video` master.
    ///
    /// The §5.1.4.1.28.4 default `0` ([`AlphaMode::None`]) is materialised:
    /// a `Video` master with no explicit `AlphaMode` decodes as
    /// `Some(AlphaMode::None)`, distinguishable from `None` (which means
    /// "no `Video` master at all"). Values outside Table 6 surface via
    /// [`AlphaMode::Other`] — §27.8 leaves the registry open for future
    /// additions, and the spec also notes that values other than `0`/`1`
    /// "SHOULD NOT be used" because implementations differ.
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_alpha_mode(&self, stream_index: u32) -> Option<AlphaMode> {
        self.video_alpha_modes
            .get(stream_index as usize)
            .and_then(|v| *v)
    }

    /// All per-stream `AlphaMode`s (RFC 9559 §5.1.4.1.28.4), indexed by
    /// stream index. The slice has one entry per stream — `None` for
    /// non-video tracks and for video tracks whose `TrackEntry` carried no
    /// `Video` master. See [`MkvDemuxer::video_alpha_mode`] for the
    /// semantics.
    pub fn video_alpha_modes(&self) -> &[Option<AlphaMode>] {
        &self.video_alpha_modes
    }

    /// `AspectRatioType` (RFC 9559 Appendix A.24, reclaimed) for the stream
    /// at `stream_index`, or `None` when the file did not carry the
    /// element.
    ///
    /// The element is exposed as the raw `u64` rather than a typed enum:
    /// the reclaimed appendix says only "Specifies the possible
    /// modifications to the aspect ratio" and enumerates no values, so
    /// synthesising labels would be guesswork outside the spec. Returns
    /// `None` whenever the file did not carry the element (there is no
    /// spec default — the appendix does not specify one).
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_aspect_ratio_type(&self, stream_index: u32) -> Option<u64> {
        self.video_aspect_ratio_types
            .get(stream_index as usize)
            .and_then(|v| *v)
    }

    /// All per-stream `AspectRatioType`s (RFC 9559 Appendix A.24), indexed
    /// by stream index. The slice has one entry per stream — `None` when
    /// the file did not carry the element. See
    /// [`MkvDemuxer::video_aspect_ratio_type`] for the semantics.
    pub fn video_aspect_ratio_types(&self) -> &[Option<u64>] {
        &self.video_aspect_ratio_types
    }

    /// `UncompressedFourCC` (RFC 9559 §5.1.4.1.28.15) for the stream at
    /// `stream_index`, or `None` when the file did not carry the element.
    ///
    /// The spec makes the element mandatory only when
    /// `CodecID == "V_UNCOMPRESSED"`; for any other codec the element is
    /// optional and most files omit it, in which case this returns `None`.
    /// The on-disk byte length is pinned to 4 by the schema; a malformed
    /// non-4-byte payload is preserved verbatim on the returned
    /// [`UncompressedFourCC`] so callers can debug the deviation, while
    /// [`UncompressedFourCC::fourcc`] / [`UncompressedFourCC::as_str`]
    /// return `None` for that case.
    ///
    /// Returns `None` for an out-of-range `stream_index`.
    pub fn video_uncompressed_fourcc(&self, stream_index: u32) -> Option<&UncompressedFourCC> {
        self.video_uncompressed_fourccs
            .get(stream_index as usize)
            .and_then(|v| v.as_ref())
    }

    /// All per-stream `UncompressedFourCC`s (RFC 9559 §5.1.4.1.28.15),
    /// indexed by stream index. The slice has one entry per stream —
    /// `None` when the file did not carry the element. See
    /// [`MkvDemuxer::video_uncompressed_fourcc`] for the semantics.
    pub fn video_uncompressed_fourccs(&self) -> &[Option<UncompressedFourCC>] {
        &self.video_uncompressed_fourccs
    }

    /// Apply a `CueRelativePosition` (RFC 9559 §5.1.5.1.2.3) after a
    /// `seek_to` has positioned the reader at a Cluster header.
    ///
    /// Opens the Cluster (reads its id+size), captures the cluster
    /// Timestamp (RFC 9559 §5.1.3.1 — SHOULD be the first child of the
    /// Cluster; we walk children until we find it, or until we reach
    /// `body_start.saturating_add(relative_position)`, whichever comes first), and then
    /// repositions the reader to `body_start.saturating_add(relative_position)` and
    /// installs an `InCluster` state with the captured timecode.
    ///
    /// `relative_position` is byte-distance from the first possible
    /// element position inside the Cluster (i.e. immediately after the
    /// Cluster element's id+size header).
    ///
    /// Best-effort: if the Cluster header doesn't look right, or the
    /// relative position runs past the Cluster body, the helper leaves
    /// the reader at the Cluster header and the state at `Idle` so the
    /// regular `advance()` loop can take over — i.e. it degrades to the
    /// legacy "scan the cluster from the start" path.
    fn apply_cue_relative_position(&mut self, relative_position: u64) -> Result<()> {
        let cluster_head_pos = self.input.stream_position()?;
        let e = read_element_header(&mut *self.input)?;
        if e.id != ids::CLUSTER {
            // Cue offset doesn't point at a Cluster header — let the
            // outer state machine sort it out.
            self.input.seek(SeekFrom::Start(cluster_head_pos))?;
            return Ok(());
        }
        let body_start = self.input.stream_position()?;
        let is_unknown_size = e.size == VINT_UNKNOWN_SIZE;
        let body_end = if is_unknown_size {
            self.segment_data_end
        } else {
            body_start.saturating_add(e.size)
        };
        let target = body_start.saturating_add(relative_position);
        if target > body_end {
            // Out-of-range relative position — degrade gracefully:
            // rewind to the cluster header so `advance()` can walk
            // from the start.
            self.input.seek(SeekFrom::Start(cluster_head_pos))?;
            return Ok(());
        }
        // Validate the Cluster's leading CRC-32 child if present (RFC
        // 8794 §11.3.1, RFC 9559 §6.2) before jumping to the cue
        // target. Same routine the legacy advance() path uses; dedup
        // by `body_start` means we only record once even if the
        // demuxer revisits the Cluster after a back-and-forth seek.
        // The helper leaves the reader at `body_start`, so the
        // Timestamp walk below sees the same bytes.
        self.validate_cluster_crc(body_start, body_end, is_unknown_size)?;
        self.input.seek(SeekFrom::Start(body_start))?;

        // Walk children from body_start until we either reach the
        // target or pass it, capturing Timestamp on the way. Per
        // RFC 9559 §5.1.3.1 the Timestamp SHOULD be first, so the
        // typical iteration count is 1.
        let mut cluster_timecode: i64 = 0;
        let mut pos = body_start;
        while pos < target {
            self.input.seek(SeekFrom::Start(pos))?;
            let child = match read_element_header(&mut *self.input) {
                Ok(c) => c,
                Err(_) => {
                    self.input.seek(SeekFrom::Start(cluster_head_pos))?;
                    return Ok(());
                }
            };
            // Compute the position right after the child (id+size+body).
            let child_body_start = self.input.stream_position()?;
            if child.id == ids::TIMECODE {
                cluster_timecode = cluster_ticks(read_uint(&mut *self.input, child.size as usize)?);
            }
            let next = child_body_start.saturating_add(child.size);
            if next > body_end || next <= pos {
                // Malformed child — degrade.
                self.input.seek(SeekFrom::Start(cluster_head_pos))?;
                return Ok(());
            }
            pos = next;
        }
        // `pos` now equals `target` (or `target` was 0 and we never
        // entered the loop). Seek to the target and install the
        // InCluster state. The `Position` / `PrevSize` children (RFC
        // 9559 §5.1.3.2 / §5.1.3.3) are SHOULD-be-near-the-start —
        // typically right after the `Timestamp` — so the Cue-driven
        // skip past `target` may step over them; we still register
        // the record so a subsequent direct walk that re-enters this
        // Cluster (e.g. on a back-then-forward seek) can populate the
        // fields without creating a duplicate row.
        self.input.seek(SeekFrom::Start(target))?;
        self.register_cluster_record(body_start);
        self.cluster_state = ClusterState::InCluster {
            body_start,
            body_end,
            cluster_timecode,
            unknown_size: is_unknown_size,
        };
        Ok(())
    }

    /// Seek-helper fallback for a Cues entry that carries a
    /// `CueBlockNumber` (RFC 9559 §5.1.5.1.2.5) but no
    /// `CueRelativePosition` (§5.1.5.1.2.3): walk the Cluster body
    /// counting `SimpleBlock` / `BlockGroup` elements and stop at the
    /// `n`-th one (1-based, per the element's `range: not 0`), leaving the
    /// reader at that Block's header start so the regular `advance()` loop
    /// reads it next. Captures the Cluster `Timestamp` on the way (RFC
    /// 9559 §5.1.3.1) so Block timestamps decode correctly.
    ///
    /// The reader is assumed to be positioned at the Cluster element header
    /// (the same precondition as `apply_cue_relative_position`). On any
    /// malformed walk, an out-of-range `n`, or a non-Cluster element, the
    /// reader is rewound to the Cluster header and the regular `advance()`
    /// walk takes over — byte-for-byte the legacy behaviour, so the seek
    /// still lands at the start of the right Cluster.
    fn apply_cue_block_number(&mut self, n: u64) -> Result<()> {
        let cluster_head_pos = self.input.stream_position()?;
        if n == 0 {
            // §5.1.5.1.2.5 ranges CueBlockNumber as "not 0"; a 0 is
            // malformed — leave the reader at the Cluster header.
            return Ok(());
        }
        let e = read_element_header(&mut *self.input)?;
        if e.id != ids::CLUSTER {
            self.input.seek(SeekFrom::Start(cluster_head_pos))?;
            return Ok(());
        }
        let body_start = self.input.stream_position()?;
        let is_unknown_size = e.size == VINT_UNKNOWN_SIZE;
        let body_end = if is_unknown_size {
            self.segment_data_end
        } else {
            body_start.saturating_add(e.size)
        };
        self.validate_cluster_crc(body_start, body_end, is_unknown_size)?;
        self.input.seek(SeekFrom::Start(body_start))?;

        let mut cluster_timecode: i64 = 0;
        let mut block_count: u64 = 0;
        let mut pos = body_start;
        let mut target: Option<u64> = None;
        while pos < body_end {
            self.input.seek(SeekFrom::Start(pos))?;
            let child = match read_element_header(&mut *self.input) {
                Ok(c) => c,
                Err(_) => {
                    self.input.seek(SeekFrom::Start(cluster_head_pos))?;
                    return Ok(());
                }
            };
            let child_body_start = self.input.stream_position()?;
            if child.id == ids::TIMECODE {
                cluster_timecode = cluster_ticks(read_uint(&mut *self.input, child.size as usize)?);
            }
            if child.id == ids::SIMPLE_BLOCK || child.id == ids::BLOCK_GROUP {
                block_count += 1;
                if block_count == n {
                    // `pos` is this Block's header start — exactly where
                    // `advance()` must resume.
                    target = Some(pos);
                    break;
                }
            }
            let next = child_body_start.saturating_add(child.size);
            if next > body_end || next <= pos {
                self.input.seek(SeekFrom::Start(cluster_head_pos))?;
                return Ok(());
            }
            pos = next;
        }
        let target = match target {
            Some(t) => t,
            None => {
                // Fewer than `n` Blocks in the Cluster — degrade to a
                // Cluster-start walk rather than overshoot.
                self.input.seek(SeekFrom::Start(cluster_head_pos))?;
                return Ok(());
            }
        };
        self.input.seek(SeekFrom::Start(target))?;
        self.register_cluster_record(body_start);
        self.cluster_state = ClusterState::InCluster {
            body_start,
            body_end,
            cluster_timecode,
            unknown_size: is_unknown_size,
        };
        Ok(())
    }

    /// Validate a `Cluster` element's leading `CRC-32` child (RFC 8794
    /// §11.3.1, RFC 9559 §6.2) and record the result on
    /// [`Self::crc_status`] if not already done for this Cluster.
    ///
    /// `body_start` is the absolute file offset of the Cluster's body
    /// (the byte right after the Cluster's id+size header). `body_end` is
    /// the absolute file offset of the byte right after the last child of
    /// the Cluster. The reader is left at `body_start` on return so the
    /// regular Cluster walk proceeds unchanged.
    ///
    /// Best-effort and *informational*:
    /// * A Cluster declared with unknown size (`body_end ==
    ///   self.segment_data_end`) can't be CRC-checked — RFC 8794 §11.3.1
    ///   requires a bounded body — so the check is skipped.
    /// * A non-bounded body, a truncated read, or any other I/O hiccup
    ///   silently degrades to "no status recorded"; the Cluster still
    ///   demuxes normally per RFC 8794 §12 ("a reader MAY ignore the
    ///   data").
    /// * The dedup set keyed on `body_start` guarantees the same Cluster
    ///   isn't recorded twice when a back-then-forward seek revisits it,
    ///   or when both `advance` and `apply_cue_relative_position` open
    ///   the same Cluster on the same `next_packet` call chain.
    fn validate_cluster_crc(
        &mut self,
        body_start: u64,
        body_end: u64,
        is_unknown_size: bool,
    ) -> Result<()> {
        if body_end <= body_start {
            return Ok(());
        }
        // An unknown-size Cluster body extends until a sibling Segment-
        // child shows up — we can't bound the body up front, so skip
        // (RFC 8794 §11.3.1 needs a known-size parent for the CRC).
        if is_unknown_size {
            return Ok(());
        }
        if self.validated_cluster_starts.contains(&body_start)
            || self.validated_cluster_starts.len() >= MAX_CLUSTER_RECORDS
        {
            return Ok(());
        }
        // A Cluster that says it runs past the Segment is not all there:
        // nothing to check it against.
        if body_end > self.segment_data_end {
            return Ok(());
        }
        // Most Clusters carry no CRC-32: this look costs a few bytes that
        // the walk is about to read anyway.
        let child = match peek_crc_child(&mut *self.input, body_start, body_end) {
            Ok(Some(child)) => child,
            Ok(None) => return Ok(()),
            Err(_) => {
                self.input.seek(SeekFrom::Start(body_start))?;
                return Ok(());
            }
        };
        // Checking reads the Cluster a second time. Honest files have
        // each byte in one Cluster, so the total stays within the
        // Segment's size; Clusters forged to overlap could otherwise
        // have the same bytes hashed once per Cluster header.
        let len = body_end - body_start;
        let span = self
            .segment_data_end
            .saturating_sub(self.segment_data_start);
        if self.crc_bytes_checked.saturating_add(len) > span.saturating_mul(2) {
            return Ok(());
        }
        self.crc_bytes_checked += len;
        self.validated_cluster_starts.insert(body_start);
        let computed = hash_range(&mut *self.input, child.data_start, body_end);
        self.input.seek(SeekFrom::Start(body_start))?;
        if let Ok(computed) = computed {
            self.crc_status.push(CrcStatus {
                element_id: ids::CLUSTER,
                stored: child.stored,
                computed,
            });
        }
        Ok(())
    }

    /// Resynchronise the Cluster stream after a parse error at (or after)
    /// `failed_at`: scan forward for the next plausible Top-Level element,
    /// record a [`DamageEvent`], and leave the reader positioned on it so
    /// the regular [`Self::advance`] loop dispatches it. When no recovery
    /// point exists, the tail is dropped and the reader parks at the
    /// Segment end so the next `advance` reports a clean `Error::Eof`.
    ///
    /// Progress guarantee: the scan never starts below `resync_floor`
    /// (one past the last accepted recovery point), so a candidate that
    /// keeps failing to parse cannot be re-matched forever.
    fn resync_cluster_stream(&mut self, failed_at: u64) -> Result<()> {
        self.cluster_state = ClusterState::Idle;
        let from = failed_at.saturating_add(1).max(self.resync_floor);
        let found =
            scan_top_level_element(&mut *self.input, from, self.segment_data_end).unwrap_or(None);
        match found {
            Some(off) => {
                self.resync_floor = off.saturating_add(1);
                self.record_damage(DamageEvent {
                    kind: DamageKind::ClusterStream,
                    offset: failed_at,
                    resumed_at: Some(off),
                    bytes_skipped: off.saturating_sub(failed_at),
                });
                self.input.seek(SeekFrom::Start(off))?;
                Ok(())
            }
            None => {
                self.record_damage(DamageEvent {
                    kind: DamageKind::UnrecoverableTail,
                    offset: failed_at,
                    resumed_at: None,
                    bytes_skipped: self.segment_data_end.saturating_sub(failed_at),
                });
                // Park at the Segment end; the seek target always exists
                // because segment_data_end is clamped to the input length
                // in resilient mode.
                self.input.seek(SeekFrom::Start(self.segment_data_end))?;
                Ok(())
            }
        }
    }

    /// Convert a stream-time-base `pts` into Matroska Segment Ticks (the
    /// Cues seek path uses this too).
    ///
    /// Saturating: a hostile `TimestampScale` (up to 2^56-2 from an
    /// 8-octet VINT-sized uinteger) or an extreme stream time base can
    /// push the 3-factor product past `i128` — the conversion clamps
    /// instead of overflowing (debug-build panic, fuzz-found 2026-08),
    /// and the final narrowing clamps into `u64` rather than truncating.
    fn stream_pts_to_ticks(&self, stream_index: u32, pts: i64) -> u64 {
        let stream_tb = self.streams[stream_index as usize].time_base.as_rational();
        let ticks_i128: i128 = if stream_tb.num == 0 || stream_tb.den == 0 {
            pts as i128
        } else {
            let numer = (pts as i128)
                .saturating_mul(stream_tb.num as i128)
                .saturating_mul(1_000_000_000i128);
            let denom = (stream_tb.den as i128).saturating_mul(self.timecode_scale_ns as i128);
            if denom == 0 {
                pts as i128
            } else {
                numer / denom
            }
        };
        ticks_i128.clamp(0, u64::MAX as i128) as u64
    }

    /// Convert Matroska Segment Ticks back into a stream-time-base pts
    /// (the Cues seek path uses this too). Saturating like
    /// [`Self::stream_pts_to_ticks`]; the result clamps into `i64`.
    fn ticks_to_stream_pts(&self, stream_index: u32, ticks: u64) -> i64 {
        let stream_tb = self.streams[stream_index as usize].time_base.as_rational();
        if stream_tb.num == 0 || stream_tb.den == 0 {
            ticks.min(i64::MAX as u64) as i64
        } else {
            let numer = (ticks as i128)
                .saturating_mul(stream_tb.den as i128)
                .saturating_mul(self.timecode_scale_ns as i128);
            let denom = (stream_tb.num as i128).saturating_mul(1_000_000_000i128);
            if denom == 0 {
                ticks.min(i64::MAX as u64) as i64
            } else {
                (numer / denom).clamp(i64::MIN as i128, i64::MAX as i128) as i64
            }
        }
    }

    /// Resilient Cues-less seek: walk the Cluster chain from the first
    /// Cluster, reading each Cluster's `Timestamp` (RFC 9559 §5.1.3.1 —
    /// SHOULD be the first child, or the second after a `CRC-32`), and
    /// land on the last Cluster whose timestamp is at or before the
    /// target. RFC 9559 §22.1 only RECOMMENDS a `Cues` element, so a
    /// file with no (or damaged, hence skipped) `Cues` is still legal —
    /// this is the O(clusters) recovery path a resilient Reader offers
    /// where the strict path returns `Error::Unsupported`.
    ///
    /// Damage-tolerant like the rest of the resilient stream walk: an
    /// unparseable stretch is stepped over with the same Top-Level scan
    /// `next_packet` resynchronisation uses (no [`DamageEvent`] is
    /// recorded — the scan is navigation, not packet loss).
    fn seek_by_cluster_scan(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        let target_ticks = self.stream_pts_to_ticks(stream_index, pts);
        // A zero-Cluster Segment has nothing to scan — same signal the
        // strict path gives when it has no Cues to seek by.
        let Some(mut pos) = self.first_cluster_offset else {
            return Err(Error::unsupported(
                "MKV: no Clusters in Segment — cannot seek",
            ));
        };
        // (cluster header offset, cluster timestamp) of the best-so-far
        // candidate; the first parseable Cluster seeds it so a target
        // before the first Cluster lands there (mirroring the Cues path's
        // first-cue fallback).
        let mut best: Option<(u64, u64)> = None;
        while pos < self.segment_data_end {
            self.input.seek(SeekFrom::Start(pos))?;
            let e = match read_element_header(&mut *self.input) {
                Ok(e) => e,
                Err(_) => {
                    match scan_top_level_element(
                        &mut *self.input,
                        pos.saturating_add(1),
                        self.segment_data_end,
                    )? {
                        Some(off) => {
                            pos = off;
                            continue;
                        }
                        None => break,
                    }
                }
            };
            let body_start = self.input.stream_position()?;
            let bounded_end = if e.size == VINT_UNKNOWN_SIZE {
                None
            } else {
                Some(body_start.saturating_add(e.size).min(self.segment_data_end))
            };
            if e.id == ids::CLUSTER {
                // Pull the Cluster's Timestamp from its leading children.
                let mut tc: Option<u64> = None;
                let child_limit = bounded_end.unwrap_or(self.segment_data_end);
                while self.input.stream_position()? < child_limit {
                    let c = match read_element_header(&mut *self.input) {
                        Ok(c) => c,
                        Err(_) => break,
                    };
                    match c.id {
                        ids::TIMECODE => {
                            tc = read_uint(&mut *self.input, c.size as usize).ok();
                            break;
                        }
                        // §5.1.3.1 usage note: Timestamp SHOULD be first,
                        // or second after a CRC-32 — tolerate Position /
                        // PrevSize / SilentTracks in front too.
                        ids::CRC32 | ids::POSITION | ids::PREV_SIZE | ids::SILENT_TRACKS => {
                            if skip(&mut *self.input, c.size).is_err() {
                                break;
                            }
                        }
                        _ => break,
                    }
                }
                if let Some(tc) = tc {
                    if tc <= target_ticks || best.is_none() {
                        best = Some((pos, tc));
                    }
                    if tc >= target_ticks {
                        // Clusters are stored in ascending time order
                        // (§11.1) — nothing later can be a better match.
                        break;
                    }
                }
            }
            // Advance to the next Top-Level element: directly for a
            // bounded element, by scanning for an unknown-size one (its
            // end is only defined by the next sibling — §6.2).
            pos = match bounded_end {
                Some(end) if end > pos => end,
                _ => match scan_top_level_element(
                    &mut *self.input,
                    body_start,
                    self.segment_data_end,
                )? {
                    Some(off) => off,
                    None => break,
                },
            };
        }
        let (cluster_off, landed_ticks) = best
            .ok_or_else(|| Error::unsupported("MKV: no parseable Cluster Timestamp to seek by"))?;
        self.input.seek(SeekFrom::Start(cluster_off))?;
        self.reset_after_seek();
        self.last_seek_strategy = Some(SeekStrategy::LinearScan);
        Ok(self.ticks_to_stream_pts(stream_index, landed_ticks))
    }

    /// Cues-less seek: byte-offset bisection over the Cluster run, with
    /// the linear Cluster-`Timestamp` walk ([`Self::seek_by_cluster_scan`])
    /// as the fallback when the bisection premise is disproved.
    ///
    /// Premise: Clusters are stored in ascending `Timestamp` order. RFC
    /// 9559 never states it outright, but every optimum layout in §25.3
    /// and the §22.1 recommendation that `CuePoint`s be sorted by
    /// `CueTime` in storage order assume it, and the WebM container
    /// guidelines make it a MUST ("all absolute (block + cluster)
    /// timecodes MUST be monotonically increasing"). Because it is a
    /// premise and not a guarantee, every probe is checked against the
    /// bracket the earlier probes established: a confirmed Cluster whose
    /// `Timestamp` falls outside `[lo, hi]` proves the run unsorted, and
    /// the seek degrades to the linear walk, which assumes nothing about
    /// order. Landing contract is the Cues path's: the last Cluster
    /// whose `Timestamp` is at or before the target, the first Cluster
    /// for a target before it.
    ///
    /// Probe placement: interpolated on Timestamp between the brackets
    /// (Segment `Duration` for the Segment end while no upper Cluster is
    /// known) and pulled back one Cluster length so the probe meets the
    /// wanted Cluster rather than its successor; an interpolated probe
    /// that does not at least halve the unexplored range hands the next
    /// probe to plain halving, so a skewed bitrate or a wrong `Duration`
    /// costs at most ~2x the bisection bound. A wrong estimate only
    /// moves probes, never the landing.
    ///
    /// Cost: ~log2(clusters) probes at worst (typically 3-6 on a
    /// steady-bitrate file), each one bounded read in the unexplored
    /// byte range (`PROBE_CHUNK`, doubling up
    /// to `PROBE_CHUNK_MAX` only while no Cluster header is in sight)
    /// plus, for a mid-run candidate whose end lies past the window, one
    /// boundary read that confirms it is a real Cluster; then one or two
    /// forward steps to close the last gap. A byte-range transport sees
    /// one request per read.
    fn seek_cueless(&mut self, stream_index: u32, pts: i64) -> Result<i64> {
        let target = self.stream_pts_to_ticks(stream_index, pts);
        let Some(first_off) = self.first_cluster_offset else {
            return Err(Error::unsupported(
                "MKV: no Clusters in Segment — cannot seek",
            ));
        };
        let end = self.segment_data_end;
        let tolerate_overrun = self.resilient;
        let Some(first) = probe_cluster_from(
            &mut *self.input,
            first_off,
            end,
            end,
            tolerate_overrun,
            Some(first_off),
        )?
        else {
            // Nothing vets as a Cluster from the first one on — let the
            // linear walk (which also tolerates garbage) give its verdict.
            return self.seek_by_cluster_scan(stream_index, pts);
        };
        self.learn_cluster(first, None);
        // What the packet walk passed since the last search.
        let log = std::mem::take(&mut self.walk_log);
        let mut previous: Option<(u64, u64)> = None;
        for (at, follows) in log {
            self.learn_cluster(at, previous.filter(|_| follows));
            previous = Some((at.timestamp, at.offset));
        }
        // Best landing so far: the last confirmed Cluster at or before
        // the target. The first Cluster seeds it so a target before the
        // run lands there (parity with the Cues path's first-cue
        // fallback).
        let mut lo = first;
        // Exclusive byte bound: every Cluster at or past `hi_off` has a
        // Timestamp after the target (or `hi_off` is the Segment end).
        let mut hi_off = end;
        let mut hi_ts: Option<u64> = None;
        // Clusters met before — by earlier seeks or by the packet walk —
        // tighten both brackets without a read. (They are trusted the
        // way a probe's findings are: only while they agree with the
        // storage order the search assumes.)
        if let Some(known) = self
            .cluster_map
            .range(..=(target, u64::MAX))
            .next_back()
            .map(|(_, k)| k.at)
            .filter(|k| k.offset >= lo.offset && k.timestamp >= lo.timestamp)
        {
            lo = known;
        }
        if let Some(known) = self
            .cluster_map
            .range((target.saturating_add(1), 0)..)
            .next()
            .map(|(_, k)| k.at)
            .filter(|k| k.offset > lo.offset)
        {
            hi_off = known.offset;
            hi_ts = Some(known.timestamp);
        }
        let mut probes: u32 = 0;
        // Interpolation guard: an interpolated probe that fails to at
        // least halve the unexplored range hands the next step to plain
        // halving, so the worst case stays within ~2x the bisection
        // bound however uneven the bitrate (or however wrong a declared
        // Duration) is.
        let mut interpolate = true;
        // The nearest Cluster known above the target (`hi_off` itself
        // moves below it as probes find stretches without a Cluster).
        let mut hi_cluster: Option<(u64, u64)> = hi_ts.map(|t| (t, hi_off));
        // A probe above `lo` found no Cluster: what is left to search
        // is `lo`'s own body.
        let mut empty_above_lo = false;
        while target > lo.timestamp {
            // Unexplored byte range: after `lo` (its body end when the
            // size is known, else the byte after its ID — the probe then
            // walks through lo's own body) and before `hi_off`.
            let lo_next = lo.next.unwrap_or_else(|| lo.offset.saturating_add(1));
            if lo_next >= hi_off {
                // Everything between `lo` and the Cluster above it has
                // been looked at: they are neighbours.
                if let Some(h) = hi_cluster {
                    self.link_clusters((lo.timestamp, lo.offset), h);
                }
                break;
            }
            if probes >= BISECT_MAX_PROBES {
                break;
            }
            // The Cluster after `lo` is already known: no read.
            if let Some(next) = self
                .cluster_map
                .get(&(lo.timestamp, lo.offset))
                .and_then(|k| k.successor)
                .and_then(|key| self.cluster_map.get(&key))
                .map(|k| k.at)
                .filter(|n| n.offset > lo.offset && n.timestamp >= lo.timestamp)
            {
                if next.offset >= hi_off || next.timestamp > target {
                    // `lo` is the last Cluster at or before the target.
                    break;
                }
                lo = next;
                empty_above_lo = false;
                continue;
            }
            probes += 1;
            // An unknown-size `lo` with nothing found above it: step
            // through its children to the Cluster that follows instead
            // of reading its body for a Cluster ID — far fewer bytes,
            // but one small read per Block, the same kind of reading
            // the key-frame pass does next. `SeekPrecision::Index`, the
            // mode for transports that bill each positioned read, keeps
            // the few large reads.
            if lo.next.is_none() && empty_above_lo && self.seek_precision == SeekPrecision::KeyFrame
            {
                match walk_to_successor(&mut *self.input, lo, hi_off, end, tolerate_overrun)? {
                    Successor::Cluster(c)
                        if c.offset > lo.offset && c.timestamp >= lo.timestamp =>
                    {
                        self.learn_cluster(c, Some((lo.timestamp, lo.offset)));
                        if c.timestamp > target {
                            break;
                        }
                        lo = c;
                        empty_above_lo = false;
                        continue;
                    }
                    Successor::Nothing => {
                        if let Some(h) = hi_cluster {
                            self.link_clusters((lo.timestamp, lo.offset), h);
                        }
                        break;
                    }
                    // Not walkable (or out of order): search as before.
                    _ => {}
                }
            }
            let gap = hi_off - lo_next;
            // Narrow gaps: step forward from `lo`, so the last Cluster(s)
            // between `lo` and `hi` are read in order (the element at a
            // known-size lo's end is trusted — no boundary read). Wide
            // gaps: interpolate on Timestamp when the upper bracket has
            // one (guarded, see `interpolate`), else halve.
            let interpolated = if gap <= 2 * PROBE_CHUNK as u64 || !interpolate {
                None
            } else {
                // Timestamp at `hi_off`: the bracketing Cluster's when one
                // was probed, else the declared Segment Duration for the
                // Segment end (an estimate only — placement, never landing).
                let hi_t = match hi_ts {
                    Some(h) => Some(h),
                    None if hi_off == end => self.segment_duration_ticks,
                    None => None,
                };
                hi_t.filter(|&h| h > lo.timestamp).map(|h| {
                    let lo_len = lo.next.map_or(PROBE_CHUNK as u64, |n| n - lo.offset);
                    interpolation_offset(lo_next, hi_off, lo.timestamp, h, target, lo_len)
                })
            };
            let (from, trusted) = if gap <= 2 * PROBE_CHUNK as u64 {
                (lo_next, lo.next)
            } else if let Some(at) = interpolated {
                (at, if at == lo_next { lo.next } else { None })
            } else {
                (lo_next + gap / 2, None)
            };
            match probe_cluster_from(
                &mut *self.input,
                from,
                hi_off,
                end,
                tolerate_overrun,
                trusted,
            )? {
                None => {
                    if from == lo_next {
                        // Nothing after `lo` before `hi`: `lo` is the
                        // landing, and `hi` (when it is a Cluster) the
                        // one that follows it.
                        if let Some(h) = hi_cluster {
                            self.link_clusters((lo.timestamp, lo.offset), h);
                        }
                        break;
                    }
                    empty_above_lo = true;
                    // `[from, hi_off)` holds no Cluster — the answer, if
                    // any, is in `[lo_next, from)`.
                    hi_off = from;
                }
                Some(c) => {
                    let in_bracket =
                        c.timestamp >= lo.timestamp && hi_ts.is_none_or(|h| c.timestamp <= h);
                    if !in_bracket {
                        // A genuine Cluster out of storage order: the run
                        // is not sorted, bisection cannot be trusted —
                        // walk it.
                        return self.seek_by_cluster_scan(stream_index, pts);
                    }
                    // A scan that started right behind `lo` found the
                    // Cluster that follows it.
                    self.learn_cluster(c, (from == lo_next).then_some((lo.timestamp, lo.offset)));
                    if c.timestamp <= target {
                        lo = c;
                        empty_above_lo = false;
                    } else {
                        hi_off = c.offset;
                        hi_ts = Some(c.timestamp);
                        hi_cluster = Some((c.timestamp, c.offset));
                    }
                }
            }
            if interpolated.is_some() {
                let lo_next = lo.next.unwrap_or_else(|| lo.offset.saturating_add(1));
                interpolate = hi_off.saturating_sub(lo_next) <= gap / 2;
            } else {
                interpolate = true;
            }
        }
        self.input.seek(SeekFrom::Start(lo.offset))?;
        self.reset_after_seek();
        self.last_seek_strategy = Some(SeekStrategy::Bisection);
        Ok(self.ticks_to_stream_pts(stream_index, lo.timestamp))
    }

    /// Fill the `pixel_format` of every VP9 track whose CodecPrivate and
    /// `Colour` element leave it unstated (the common WebM case: the
    /// features list is a SHOULD, and writers often omit it) from the
    /// track's first key frame, whose uncompressed header states the
    /// profile, bit depth and subsampling (VP9 §6.2 / §6.2.2).
    ///
    /// Side-effect free: a plain element walk from the current reader
    /// position (the first Cluster) over `Cluster` / `BlockGroup`
    /// children, reading the head of each unlaced `SimpleBlock` /
    /// `Block` of a wanted track without `ContentEncodings`, then the
    /// reader goes back where it was. It gives up
    /// [`FIRST_FRAME_PEEK_BYTES`] in, or on the first element it
    /// cannot walk.
    fn layouts_from_first_frames(&mut self) {
        let mut wanted: Vec<u32> = self
            .streams
            .iter()
            .filter(|s| {
                s.params.codec_id.as_str() == "vp9"
                    && s.params.pixel_format.is_none()
                    && self
                        .content_encodings
                        .get(s.index as usize)
                        .is_some_and(|e| e.is_none())
            })
            .map(|s| s.index)
            .collect();
        if wanted.is_empty() {
            return;
        }
        let Ok(start) = self.input.stream_position() else {
            return;
        };
        let limit = start
            .saturating_add(FIRST_FRAME_PEEK_BYTES)
            .min(self.segment_data_end);
        let _ = self.scan_first_frames(&mut wanted, limit);
        let _ = self.input.seek(SeekFrom::Start(start));
    }

    fn scan_first_frames(&mut self, wanted: &mut Vec<u32>, limit: u64) -> Result<()> {
        while !wanted.is_empty() {
            let pos = self.input.stream_position()?;
            if pos >= limit {
                return Ok(());
            }
            let hdr = read_element_header(&mut *self.input)?;
            match hdr.id {
                // Masters whose children are walked in place.
                ids::CLUSTER | ids::BLOCK_GROUP => {}
                ids::SIMPLE_BLOCK | ids::BLOCK if hdr.size != VINT_UNKNOWN_SIZE => {
                    let body = self.input.stream_position()?;
                    let head_len = hdr.size.min(64) as usize;
                    let head = read_bytes(&mut *self.input, head_len)?;
                    self.input
                        .seek(SeekFrom::Start(body.saturating_add(hdr.size)))?;
                    // Block header (RFC 9559 §10.1): track number VINT,
                    // 16-bit timestamp, flags; lacing bits 0x06.
                    let mut cur = std::io::Cursor::new(&head[..]);
                    let (track, _) = read_vint(&mut cur, false)?;
                    let at = cur.position() as usize + 3;
                    let (Some(&flags), Some(frame)) = (head.get(at - 1), head.get(at..)) else {
                        continue;
                    };
                    if flags & 0x06 != 0 {
                        continue;
                    }
                    let Some(&idx) = self.track_index_by_number.get(&track) else {
                        continue;
                    };
                    if let Some(w) = wanted.iter().position(|&x| x == idx) {
                        // Only the first Block of the track counts: a
                        // stream starts on a key frame, anything else is
                        // not a statement about the stream.
                        wanted.swap_remove(w);
                        if let Some(pf) = video_config::vp9_frame_pixel_format(frame) {
                            self.streams[idx as usize].params.pixel_format = Some(pf);
                        }
                    }
                }
                _ if hdr.size == VINT_UNKNOWN_SIZE => return Ok(()),
                _ => {
                    let next = pos
                        .saturating_add(hdr.header_len as u64)
                        .saturating_add(hdr.size);
                    if next >= limit {
                        return Ok(());
                    }
                    self.input.seek(SeekFrom::Start(next))?;
                }
            }
        }
        Ok(())
    }

    /// Reset the Cluster reader state and every "most recently returned
    /// packet" side channel after the reader has been repositioned by a
    /// seek.
    fn reset_after_seek(&mut self) {
        self.cluster_state = ClusterState::Idle;
        // The walk resumes somewhere else: its next Cluster does not
        // follow the last one it read.
        self.walk_cluster = None;
        self.walk_contiguous = false;
        self.out_queue.clear();
        self.last_block_additions = None;
        self.last_block_group_meta = None;
        self.last_virtual_origin = None;
    }

    /// Which strategy the most recent successful [`Demuxer::seek_to`]
    /// landed with, or `None` before the first seek. Lets a caller on an
    /// expensive transport (HTTP byte-range) tell a one-request `Cues`
    /// landing from the ~log2(clusters) [`SeekStrategy::Bisection`] a
    /// Cues-less file costs, and spot a [`SeekStrategy::LinearScan`]
    /// (unsorted Cluster run) it may want to avoid repeating.
    pub fn seek_strategy(&self) -> Option<SeekStrategy> {
        self.last_seek_strategy
    }

    /// Every Segment (EBML Document) the demuxer has met so far, in
    /// input order: the first one from `open`, each chained one from the
    /// moment the packet walk reaches it. See [`SegmentRecord`].
    pub fn segments(&self) -> &[SegmentRecord] {
        &self.segments
    }

    /// 0-based index into [`Self::segments`] of the Segment the packet
    /// walk is in.
    pub fn current_segment(&self) -> usize {
        self.segment_index
    }

    /// A counter that moves each time a chained Segment's `Tracks`
    /// changed the parameters of a stream (picture size, sample rate,
    /// channel count, codec configuration record) — RFC 9559 §23.2
    /// places such changes at a Segment boundary. [`Demuxer::streams`]
    /// reflects the Segment being read; a consumer compares this counter
    /// between packets to learn when to look again.
    pub fn stream_params_generation(&self) -> u64 {
        self.stream_params_generation
    }

    /// Offset of the unfinished element the most recent
    /// [`Demuxer::next_packet`] stopped in front of, when it ended on
    /// one: the input has the shape of a file that is still being
    /// written (unknown-size Segment or Cluster) and stops partway
    /// through an element. `next_packet` reported `Error::Eof` and left
    /// the reader on that element, so a later call reads it again once
    /// the writer has caught up. `None` when the last call returned a
    /// packet or ended at a real end.
    ///
    /// The offset is where the walk resumes. That is past the current
    /// end of the input when the walk was stepping over an element (a
    /// `Void`, an element it does not read) whose declared end has not
    /// been written yet: the walk then waits for the element after it.
    pub fn incomplete_tail(&self) -> Option<u64> {
        self.incomplete_tail
    }

    /// Opt in to hunting for a `Cues` element the open did not find —
    /// one stored after the Cluster run without a SeekHead entry
    /// pointing at it (RFC 9559 §6.4 says it SHOULD be stored before the
    /// first Cluster or be referenced by a SeekHead; this is the layout
    /// that violates both).
    ///
    /// The hunt walks the Top-Level elements from the first Cluster to
    /// the Segment end, one positioned read per element — cheap on a
    /// local file, one byte-range request per Cluster over HTTP, which
    /// is exactly why [`open`] no longer does it on its own. Returns
    /// `Ok(true)` when a `Cues` index is now loaded (already loaded, or
    /// found and parsed), `Ok(false)` when the Segment holds none —
    /// subsequent seeks then keep bisecting. The reader position is
    /// restored, so the call can be made at any point between packets.
    /// Strict demuxers surface an I/O or parse error met on the walk;
    /// resilient ones report `Ok(false)` instead.
    pub fn scan_for_cues(&mut self) -> Result<bool> {
        self.with_first_segment(Self::scan_for_cues_first_segment)
    }

    fn scan_for_cues_first_segment(&mut self) -> Result<bool> {
        if !self.cues.is_empty() {
            return Ok(true);
        }
        let Some(first) = self.first_cluster_offset else {
            return Ok(false);
        };
        let resume = self.input.stream_position()?;
        let mut cues: Vec<CueEntry> = Vec::new();
        let mut points: Vec<CuePoint> = Vec::new();
        let walked = scan_cues_from(
            &mut *self.input,
            first,
            self.segment_data_end,
            &mut cues,
            &mut points,
            &mut self.crc_status,
        );
        self.input.seek(SeekFrom::Start(resume))?;
        match walked {
            Ok(()) => {}
            Err(_) if self.resilient => return Ok(false),
            Err(e) => return Err(e),
        }
        if cues.is_empty() {
            return Ok(false);
        }
        cues.sort_by(|a, b| a.track.cmp(&b.track).then(a.time.cmp(&b.time)));
        cues.shrink_to_fit();
        points.shrink_to_fit();
        self.cues = cues;
        self.cue_points = points;
        Ok(true)
    }

    /// Parse a `Tags` element encountered during the Cluster walk and
    /// apply the RFC 9559 §23.2 reset semantics: the new element replaces
    /// the previously-encountered tag state — the typed [`Self::tags`]
    /// slice is swapped wholesale and the flat-metadata entries the old
    /// Tags contributed are removed before the new ones are added
    /// (Info- / Chapters- / Attachments-derived metadata is untouched).
    ///
    /// UID scopes resolve against the same maps the open-time walk built,
    /// so `tag:track:N:*` / `tag:chapter:N:*` keys keep their meaning.
    /// Best-effort by design: an unknown-size or malformed `Tags` element
    /// is skipped without resetting anything (the reader is repositioned
    /// past it when the size is known; a parse error inside an
    /// unknown-size element surfaces to the caller like any other
    /// stream-walk error, where resilient mode resynchronises).
    fn apply_mid_stream_tags(&mut self, size: u64) -> Result<()> {
        if size == VINT_UNKNOWN_SIZE {
            // A `Tags` master may not use the unknown-size VINT (RFC 8794
            // §6.2 — only Segment / Cluster declare unknownsizeallowed).
            // Preserve the legacy skip behaviour.
            skip(&mut *self.input, size)?;
            return Ok(());
        }
        let body_start = self.input.stream_position()?;
        let end = body_start.saturating_add(size);
        // Validate a leading CRC-32 child like the open-time walk does
        // for Top-Level masters (RFC 9559 §6.2); informational.
        if let Ok(Some(status)) =
            validate_top_level_crc(&mut *self.input, ids::TAGS, body_start, end)
        {
            self.crc_status.push(status);
        }
        let mut pending: Vec<RawTag> = Vec::new();
        if parse_tags(&mut *self.input, end, &mut pending).is_err() {
            // Malformed mid-stream Tags: skip it whole, reset nothing.
            self.input.seek(SeekFrom::Start(end))?;
            return Ok(());
        }
        let mut new_typed: Vec<Tag> = Vec::new();
        let mut new_entries: Vec<(String, String)> = Vec::new();
        resolve_tags(
            pending,
            &self.track_uid_to_index,
            &self.chapter_uid_to_index,
            &self.attachment_uid_to_index,
            &self.edition_uid_to_index,
            &mut new_entries,
            &mut new_typed,
        );
        // §23.2 reset: drop exactly the entries the previous Tags element
        // contributed (one occurrence each, so an identical Info-derived
        // pair survives), then append the new ones.
        for old_entry in self.tag_metadata_entries.drain(..) {
            if let Some(pos) = self.metadata.iter().position(|e| *e == old_entry) {
                self.metadata.remove(pos);
            }
        }
        self.metadata.extend(new_entries.iter().cloned());
        self.tag_metadata_entries = new_entries;
        self.tags = new_typed;
        Ok(())
    }

    /// Record a recovery: kept up to [`MAX_DAMAGE_EVENTS`], counted
    /// always.
    fn record_damage(&mut self, event: DamageEvent) {
        self.damage_events_total += 1;
        if self.damage_events.len() < MAX_DAMAGE_EVENTS {
            self.damage_events.push(event);
        }
    }

    /// The input is in the shape a writer leaves while it is still
    /// writing: the Segment, or the Cluster being read, has the
    /// unknown-size VINT (RFC 9559 §23.2).
    fn live_shape(&self) -> bool {
        self.segment_unknown_size
            || matches!(
                self.cluster_state,
                ClusterState::InCluster {
                    unknown_size: true,
                    ..
                }
            )
    }

    /// Re-measure the input behind an unknown-size Segment; `true` when
    /// it has grown past the end recorded so far (which is then moved).
    /// The reader position is kept.
    fn input_grew(&mut self) -> Result<bool> {
        if !self.segment_unknown_size {
            return Ok(false);
        }
        let cur = self.input.stream_position()?;
        let end = self.input.seek(SeekFrom::End(0))?;
        self.input.seek(SeekFrom::Start(cur))?;
        if end > self.segment_data_end {
            self.segment_data_end = end;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn capture_segment_ctx(&self) -> SegmentCtx {
        SegmentCtx {
            segment_index: self.segment_index,
            segment_data_start: self.segment_data_start,
            segment_data_end: self.segment_data_end,
            segment_unknown_size: self.segment_unknown_size,
            track_index_by_number: self.track_index_by_number.clone(),
            chain: self.chain,
        }
    }

    fn apply_segment_ctx(&mut self, ctx: SegmentCtx) {
        self.segment_index = ctx.segment_index;
        self.segment_data_start = ctx.segment_data_start;
        self.segment_data_end = ctx.segment_data_end;
        self.segment_unknown_size = ctx.segment_unknown_size;
        self.track_index_by_number = ctx.track_index_by_number;
        self.chain = ctx.chain;
    }

    /// Put the first Segment's walk context back (seeks address the
    /// first Segment). No-op while still reading it.
    fn return_to_first_segment(&mut self) {
        if self.segment_index != 0
            && let Some(first) = self.first_segment.as_deref().cloned()
        {
            self.apply_segment_ctx(first);
            self.cluster_state = ClusterState::Idle;
        }
    }

    /// Run `f` with the first Segment's context in place, then restore
    /// the context of the Segment being read (index audits and the Cues
    /// hunt address the first Segment and restore the reader position
    /// themselves).
    fn with_first_segment<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        if self.segment_index == 0 {
            return f(self);
        }
        let Some(first) = self.first_segment.as_deref().cloned() else {
            return f(self);
        };
        let current = self.capture_segment_ctx();
        self.apply_segment_ctx(first);
        let out = f(self);
        self.apply_segment_ctx(current);
        out
    }

    /// Try to start reading the EBML Document whose header is at `pos`
    /// (the reader is positioned there). `Ok(true)`: the walk context
    /// now describes that document's Segment and the reader stands on
    /// its first child. `Ok(false)`: nothing readable as a Matroska
    /// document is there (yet); the reader is back at `pos`.
    fn enter_chained_document(&mut self, pos: u64) -> Result<bool> {
        if self.chain_refused_at == Some(pos) {
            return Ok(false);
        }
        let (data_start, size) = match self.read_chained_headers() {
            Ok(Some(found)) => found,
            Ok(None) => {
                self.chain_refused_at = Some(pos);
                self.input.seek(SeekFrom::Start(pos))?;
                return Ok(false);
            }
            // Short or unreadable: may simply not be written yet.
            Err(_) => {
                self.input.seek(SeekFrom::Start(pos))?;
                return Ok(false);
            }
        };
        if self.first_segment.is_none() {
            self.first_segment = Some(Box::new(self.capture_segment_ctx()));
        }
        let base_scale_ns = self.timecode_scale_ns.max(1);
        let unknown_size = size == VINT_UNKNOWN_SIZE;
        // A document met before (a seek went back to the first Segment
        // and the walk came forward again) keeps its place on the
        // timeline; a new one starts where everything read so far ends.
        let index = match self.segments.iter().position(|r| r.document_offset == pos) {
            Some(i) => i,
            None => {
                let declared_end = self
                    .segments
                    .last()
                    .map_or(0, |r| r.start_ns.saturating_add(r.duration_ns.unwrap_or(0)));
                let read_end = (self.max_end_out.max(0) as u64).saturating_mul(base_scale_ns);
                self.segments.push(SegmentRecord {
                    document_offset: pos,
                    data_offset: data_start,
                    unknown_size,
                    timestamp_scale_ns: 1_000_000,
                    start_ns: declared_end.max(read_end),
                    duration_ns: None,
                    track_map: Vec::new(),
                });
                self.segments.len() - 1
            }
        };
        let cur = self.input.stream_position()?;
        let input_end = self.input.seek(SeekFrom::End(0))?;
        self.input.seek(SeekFrom::Start(cur))?;
        self.segment_index = index;
        self.segment_data_start = data_start;
        self.segment_unknown_size = unknown_size;
        self.segment_data_end = if unknown_size {
            input_end
        } else if self.resilient {
            data_start.saturating_add(size).min(input_end)
        } else {
            data_start.saturating_add(size)
        };
        // No Block of the new Segment maps to a stream until its Tracks
        // element has been read.
        self.track_index_by_number.clear();
        self.chain = Some(ChainState {
            offset_ns: self.segments[index].start_ns,
            scale_ns: self.segments[index].timestamp_scale_ns,
            base_scale_ns,
        });
        self.cluster_state = ClusterState::Idle;
        Ok(true)
    }

    /// Read an EBML Header (RFC 8794 §11.2) and the Segment header that
    /// follows it. `Some((segment data start, segment size))` for a
    /// Matroska / WebM document.
    fn read_chained_headers(&mut self) -> Result<Option<(u64, u64)>> {
        let hdr = read_element_header(&mut *self.input)?;
        if hdr.id != ids::EBML_HEADER || hdr.size == VINT_UNKNOWN_SIZE {
            return Ok(None);
        }
        let end = self.input.stream_position()?.saturating_add(hdr.size);
        let mut doc_type = String::from("matroska");
        while self.input.stream_position()? < end {
            let e = read_element_header(&mut *self.input)?;
            if e.id == ids::EBML_DOC_TYPE {
                doc_type = read_string(&mut *self.input, e.size as usize)?;
            } else {
                skip(&mut *self.input, e.size)?;
            }
        }
        if doc_type != "matroska" && doc_type != "webm" {
            return Ok(None);
        }
        self.input.seek(SeekFrom::Start(end))?;
        // Global elements (Void, RFC 8794 §11.3.2) may sit at Root Level.
        for _ in 0..16 {
            let seg = read_element_header(&mut *self.input)?;
            if seg.id == ids::SEGMENT {
                return Ok(Some((self.input.stream_position()?, seg.size)));
            }
            if seg.id != ids::VOID || seg.size == VINT_UNKNOWN_SIZE {
                return Ok(None);
            }
            skip(&mut *self.input, seg.size)?;
        }
        Ok(None)
    }

    /// `Info` of a chained Segment: its `TimestampScale` and `Duration`.
    fn apply_chained_info(&mut self, size: u64) -> Result<()> {
        let end = self.input.stream_position()?.saturating_add(size);
        let mut info = SegmentInfo::default();
        let mut scratch = Vec::new();
        parse_info(&mut *self.input, end, &mut info, &mut scratch)?;
        self.input.seek(SeekFrom::Start(end))?;
        let scale = if info.timecode_scale == 0 {
            1_000_000
        } else {
            info.timecode_scale
        };
        if let Some(c) = self.chain.as_mut() {
            c.scale_ns = scale;
        }
        if let Some(r) = self.segments.get_mut(self.segment_index) {
            r.timestamp_scale_ns = scale;
            r.duration_ns = (info.duration.is_finite() && info.duration > 0.0)
                .then_some((info.duration * scale as f64) as u64);
        }
        Ok(())
    }

    /// `Tracks` of a chained Segment: map each `TrackEntry` onto a
    /// stream of the first Segment and refresh that stream's parameters.
    fn apply_chained_tracks(&mut self, size: u64) -> Result<()> {
        let end = self.input.stream_position()?.saturating_add(size);
        let mut tracks: Vec<TrackEntry> = Vec::new();
        parse_tracks(&mut *self.input, end, &mut tracks)?;
        self.input.seek(SeekFrom::Start(end))?;
        let n = self.streams.len();
        let mut taken = vec![false; n];
        let mut map: Vec<(u64, Option<u32>)> = Vec::with_capacity(tracks.len());
        let fits = |d: &Self, idx: usize, t: &TrackEntry| {
            d.stream_track_identity
                .get(idx)
                .is_some_and(|(codec, kind)| *codec == t.codec_id_string && *kind == t.track_type)
        };
        // Same TrackNumber first, then any free stream of the same kind
        // and codec.
        for t in &tracks {
            let by_number = self
                .track_number_by_index
                .iter()
                .position(|&num| num == t.number)
                .filter(|&idx| !taken[idx] && fits(self, idx, t));
            if let Some(idx) = by_number {
                taken[idx] = true;
            }
            map.push((t.number, by_number.map(|i| i as u32)));
        }
        for (t, slot) in tracks.iter().zip(map.iter_mut()) {
            if slot.1.is_none()
                && let Some(idx) = (0..n).find(|&idx| !taken[idx] && fits(self, idx, t))
            {
                taken[idx] = true;
                slot.1 = Some(idx as u32);
            }
        }
        let mut changed = false;
        self.track_index_by_number.clear();
        for (t, &(number, mapped)) in tracks.iter().zip(map.iter()) {
            let Some(idx) = mapped else { continue };
            self.track_index_by_number.insert(number, idx);
            let i = idx as usize;
            if let Some(slot) = self.default_duration_ns.get_mut(i) {
                *slot = t.timing_raw.default_duration.filter(|&d| d > 0);
            }
            let params = &mut self.streams[i].params;
            let before = (
                params.width,
                params.height,
                params.sample_rate,
                params.channels,
                params.geometry,
                params.extradata.clone(),
            );
            let stripped = strip_compat_header(&t.codec_id_string, &t.codec_private);
            params.extradata = match params.codec_id.as_str() {
                "flac" if stripped.starts_with(b"fLaC") => stripped[4..].to_vec(),
                _ => stripped,
            };
            if t.track_type == ids::TRACK_TYPE_VIDEO {
                params.width = Some(t.width as u32);
                params.height = Some(t.height as u32);
                if let Some((w, h)) = video_config::cropped_dimensions_from_config(
                    params.codec_id.as_str(),
                    &params.extradata,
                ) {
                    params.width = Some(w);
                    params.height = Some(h);
                }
                params.geometry = geometry::video_geometry(t, params.width, params.height);
                if let Some(dd) = t.timing_raw.default_duration {
                    params.frame_rate = video_config::frame_rate_from_default_duration(dd);
                }
            }
            if t.track_type == ids::TRACK_TYPE_AUDIO {
                params.sample_rate = Some(t.sample_rate.round() as u32);
                params.channels = Some(t.channels as u16);
            }
            changed |= before
                != (
                    params.width,
                    params.height,
                    params.sample_rate,
                    params.channels,
                    params.geometry,
                    params.extradata.clone(),
                );
        }
        if changed {
            self.stream_params_generation += 1;
        }
        if let Some(r) = self.segments.get_mut(self.segment_index) {
            r.track_map = map;
        }
        Ok(())
    }

    fn advance(&mut self) -> Result<()> {
        match self.cluster_state {
            ClusterState::Idle => {
                let pos = self.input.stream_position()?;
                if pos >= self.segment_data_end {
                    // The end of an unknown-size Segment is only the
                    // input length measured so far; the end of a bounded
                    // one may be followed by another EBML Document (RFC
                    // 8794 §9 EBML Stream, RFC 9559 §23.2 concatenated
                    // Segments).
                    if self.segment_unknown_size && self.input_grew()? {
                        return Ok(());
                    }
                    if !self.segment_unknown_size && self.enter_chained_document(pos)? {
                        return Ok(());
                    }
                    return Err(Error::Eof);
                }
                let e = read_element_header(&mut *self.input)?;
                match e.id {
                    ids::EBML_HEADER => {
                        // Root-Level EBML Header inside an unknown-size
                        // Segment: the next EBML Document starts here
                        // (RFC 8794 §9).
                        self.input.seek(SeekFrom::Start(pos))?;
                        if self.enter_chained_document(pos)? {
                            return Ok(());
                        }
                        // Not a Matroska document — nothing more to read.
                        self.input.seek(SeekFrom::Start(pos))?;
                        self.segment_data_end = pos;
                        self.segment_unknown_size = false;
                        self.chain_refused_at = Some(pos);
                        Err(Error::Eof)
                    }
                    ids::INFO if self.segment_index > 0 && e.size != VINT_UNKNOWN_SIZE => {
                        self.apply_chained_info(e.size)
                    }
                    ids::TRACKS if self.segment_index > 0 && e.size != VINT_UNKNOWN_SIZE => {
                        self.apply_chained_tracks(e.size)
                    }
                    ids::CLUSTER => {
                        let body_start = self.input.stream_position()?;
                        let is_unknown_size = e.size == VINT_UNKNOWN_SIZE;
                        let body_end = if is_unknown_size {
                            self.segment_data_end
                        } else if self.resilient {
                            // A bounded final Cluster on a truncated file
                            // declares a body past the input end — clamp so
                            // the parseable prefix still demuxes and the
                            // walk ends cleanly instead of erroring.
                            body_start.saturating_add(e.size).min(self.segment_data_end)
                        } else {
                            body_start.saturating_add(e.size)
                        };
                        // Validate the Cluster's leading CRC-32 child if
                        // present (RFC 8794 §11.3.1, RFC 9559 §6.2). The
                        // helper rewinds the reader to `body_start` so the
                        // child-element walk below sees the same bytes.
                        self.validate_cluster_crc(
                            body_start,
                            body_start.saturating_add(e.size),
                            is_unknown_size,
                        )?;
                        self.register_cluster_record(body_start);
                        self.walk_cluster = (self.segment_index == 0
                            && self.cues.is_empty()
                            && self.walk_log.len() < MAX_CLUSTER_MAP)
                            .then_some((
                                pos,
                                (!is_unknown_size).then_some(body_start.saturating_add(e.size)),
                            ));
                        if self.first_cluster_offset.is_none() && self.segment_index == 0 {
                            // Opened before the writer had produced a
                            // Cluster: this is the first one.
                            self.first_cluster_offset = Some(pos);
                        }
                        self.cluster_state = ClusterState::InCluster {
                            body_start,
                            body_end,
                            cluster_timecode: 0,
                            unknown_size: is_unknown_size,
                        };
                        Ok(())
                    }
                    ids::TAGS => {
                        // RFC 9559 §23.2 live tagging: "The Tags element
                        // can be placed between Clusters each time it is
                        // necessary. In that case, the new Tags element
                        // MUST reset the previously encountered Tags
                        // elements and use the new values instead." Parse
                        // and apply it — this also surfaces the trailing
                        // Tags element some Writers place after the last
                        // Cluster, which the single-pass open walk never
                        // reaches. Best-effort: a malformed mid-stream
                        // Tags is skipped without resetting anything.
                        self.apply_mid_stream_tags(e.size)?;
                        Ok(())
                    }
                    // Not packet data (Cues / Attachments / Chapters), or
                    // an element this reader does not know: step over it.
                    _ => self.step_over(e.size, self.segment_data_end),
                }
            }
            ClusterState::InCluster {
                body_start,
                body_end,
                cluster_timecode,
                unknown_size,
            } => {
                let pos = self.input.stream_position()?;
                if pos >= body_end {
                    // An unknown-size Cluster has no end of its own: what
                    // was recorded is the input length when it was
                    // opened. If the input has grown since (a capture
                    // still being written), keep walking the same
                    // Cluster.
                    // Cluster — and stay in it when it has not: the next
                    // bytes to arrive belong to this Cluster until a
                    // Top-Level element says otherwise.
                    if unknown_size
                        && self.segment_unknown_size
                        && body_end >= self.segment_data_end
                    {
                        if !self.input_grew()? {
                            return Err(Error::Eof);
                        }
                        if let ClusterState::InCluster {
                            ref mut body_end, ..
                        } = self.cluster_state
                        {
                            *body_end = self.segment_data_end;
                        }
                        return Ok(());
                    }
                    self.cluster_state = ClusterState::Idle;
                    return Ok(());
                }
                let e = read_element_header(&mut *self.input)?;
                match e.id {
                    ids::TIMECODE => {
                        let v = cluster_ticks(read_uint(&mut *self.input, e.size as usize)?);
                        if let ClusterState::InCluster {
                            ref mut cluster_timecode,
                            ..
                        } = self.cluster_state
                        {
                            *cluster_timecode = v;
                        }
                        // What the walk passes, a later Cues-less seek
                        // need not search for.
                        if let Some((offset, next)) = self.walk_cluster.take() {
                            let at = ClusterProbe {
                                offset,
                                timestamp: v.max(0) as u64,
                                next,
                            };
                            self.walk_log.push((at, self.walk_contiguous));
                            self.walk_contiguous = true;
                        }
                    }
                    ids::POSITION => {
                        // RFC 9559 §5.1.3.2 — the Segment Position of this
                        // Cluster (Section 16). `0` in live streams. Captured
                        // onto the typed record so consumers can verify it
                        // matches the actual on-disk offset (`body_start -
                        // segment_data_start - cluster_header_len`) or use
                        // it as a damaged-stream resync hint.
                        let v = read_uint(&mut *self.input, e.size as usize)?;
                        self.set_cluster_position(body_start, v);
                    }
                    ids::PREV_SIZE => {
                        // RFC 9559 §5.1.3.3 — size of the previous Cluster
                        // in octets. Useful for backward playing — captured
                        // so a reverse-walker built on top of the demuxer
                        // can jump back without re-scanning the Segment.
                        let v = read_uint(&mut *self.input, e.size as usize)?;
                        self.set_cluster_prev_size(body_start, v);
                    }
                    ids::SILENT_TRACKS => {
                        // RFC 9559 Appendix A.1 — master listing the track
                        // numbers (A.2 SilentTrackNumber) not used in this
                        // part of the stream. Deprecated (maxver 0) but
                        // surfaced for inspection / re-mux on the Cluster
                        // record.
                        let st_end = self.input.stream_position()?.saturating_add(e.size);
                        let nums = parse_silent_tracks(&mut *self.input, st_end)?;
                        if !nums.is_empty() {
                            self.set_cluster_silent_tracks(body_start, nums);
                        }
                    }
                    ids::ENCRYPTED_BLOCK => {
                        // RFC 9559 Appendix A.15 — a reclaimed Cluster-level
                        // element holding a SimpleBlock-shaped body whose
                        // contents are Transformed (encrypted/signed). The
                        // container can't decode it into a `Packet` (the
                        // track-number header and timestamp are inside the
                        // Transformed region), so it surfaces the raw bytes
                        // on the Cluster record for faithful re-mux / caller
                        // decryption rather than skipping them silently.
                        let bytes = read_bytes(&mut *self.input, e.size as usize)?;
                        self.push_cluster_encrypted_block(body_start, bytes);
                    }
                    ids::SIMPLE_BLOCK => {
                        let block_end = self.input.stream_position()?.saturating_add(e.size);
                        let limit = (!unknown_size).then_some(body_end);
                        // A SimpleBlock never carries BlockAdditions or
                        // the BlockGroup meta children (RFC 9559
                        // §5.1.3.5.2).
                        let queued = match self.read_block(e.size, limit) {
                            Ok(Some(block)) => self.queue_block_packets_with(
                                block,
                                cluster_timecode,
                                false,
                                None,
                                None,
                                None,
                            ),
                            Ok(None) => Ok(()),
                            Err(err) => Err(err),
                        };
                        if let Err(err) = queued {
                            // Bytes that are not there (yet), or a Block
                            // declared past the end of its Cluster, are
                            // the stream's problem, not this Block's.
                            if !self.resilient || is_short_read(&err) || block_end > body_end {
                                return Err(err);
                            }
                            // The element itself was whole; only what is
                            // inside does not parse. A resilient reader
                            // loses that Block and nothing else.
                            self.input.seek(SeekFrom::Start(block_end))?;
                            self.record_damage(DamageEvent {
                                kind: DamageKind::DamagedBlock,
                                offset: pos,
                                resumed_at: Some(block_end),
                                bytes_skipped: block_end.saturating_sub(pos),
                            });
                        }
                    }
                    ids::BLOCK_GROUP => {
                        let bg_end = self.input.stream_position()?.saturating_add(e.size);
                        if let Err(err) = self.parse_block_group(bg_end, cluster_timecode) {
                            // Same as above, when the BlockGroup lies
                            // wholly inside the Cluster and the input.
                            if !self.resilient
                                || is_short_read(&err)
                                || bg_end > body_end
                                || bg_end > self.segment_data_end
                            {
                                return Err(err);
                            }
                            self.input.seek(SeekFrom::Start(bg_end))?;
                            self.record_damage(DamageEvent {
                                kind: DamageKind::DamagedBlock,
                                offset: pos,
                                resumed_at: Some(bg_end),
                                bytes_skipped: bg_end.saturating_sub(pos),
                            });
                        }
                    }
                    // An unknown-size Cluster (body_end == segment_data_end)
                    // terminates when a sibling Segment-child element is
                    // encountered. Rewind to the start of that element and
                    // fall back to Idle so the outer loop can dispatch it.
                    ids::CLUSTER
                    | ids::CUES
                    | ids::TAGS
                    | ids::ATTACHMENTS
                    | ids::CHAPTERS
                    | ids::SEEK_HEAD
                    | ids::INFO
                    | ids::TRACKS
                    | ids::EBML_HEADER
                    | ids::SEGMENT => {
                        self.input.seek(SeekFrom::Start(pos))?;
                        self.cluster_state = ClusterState::Idle;
                    }
                    _ => self.step_over(e.size, body_end)?,
                }
                Ok(())
            }
        }
    }

    /// Step over the body (`size` bytes from the reader's position) of
    /// an element the packet walk does not read.
    ///
    /// A resilient reader first checks the size against `parent_end`: an
    /// element cannot run past its parent, so one that claims to (or
    /// claims an unknown size, which only Segment and Cluster may) is
    /// damage — a corrupt size, or bytes that are not an element at all
    /// — and stepping over it would carry the reader past everything
    /// that could still be recovered. It is reported as an error
    /// instead, and the caller resynchronises on the next Cluster.
    ///
    /// The strict reader takes the size as written, as it always has.
    fn step_over(&mut self, size: u64, parent_end: u64) -> Result<()> {
        if self.resilient {
            let end = self.input.stream_position()?.saturating_add(size);
            if size == VINT_UNKNOWN_SIZE || end > parent_end {
                return Err(Error::invalid(
                    "MKV: element runs past the end of its parent",
                ));
            }
        }
        skip(&mut *self.input, size)?;
        Ok(())
    }

    fn parse_block_group(&mut self, end: u64, cluster_timecode: i64) -> Result<()> {
        let mut block: Option<BlockRead> = None;
        let mut duration: Option<i64> = None;
        let mut is_keyframe = true;
        let mut additions: Option<std::sync::Arc<Vec<BlockAddition>>> = None;
        let mut meta = BlockGroupMeta::default();
        while self.input.stream_position()? < end {
            let e = read_element_header(&mut *self.input)?;
            match e.id {
                ids::BLOCK => {
                    let block_end = self.input.stream_position()?.saturating_add(e.size);
                    block = self.read_block(e.size, Some(end))?;
                    self.input.seek(SeekFrom::Start(block_end))?;
                }
                ids::BLOCK_DURATION => {
                    duration = Some(read_uint(&mut *self.input, e.size as usize)? as i64);
                }
                ids::REFERENCE_BLOCK => {
                    // §5.1.3.5.5 — signed track-tick offset to a Block this
                    // one depends on. Its presence marks the Block as a
                    // non-keyframe; the value is surfaced through
                    // `block_group_meta()`. A BlockGroup may carry several.
                    is_keyframe = false;
                    meta.reference_blocks
                        .push(read_int(&mut *self.input, e.size as usize)?);
                }
                ids::REFERENCE_PRIORITY => {
                    // §5.1.3.5.4 — uinteger cache priority, default 0.
                    meta.reference_priority = read_uint(&mut *self.input, e.size as usize)?;
                }
                ids::CODEC_STATE => {
                    // §5.1.3.5.6 — codec-private state bytes.
                    meta.codec_state = Some(read_bytes(&mut *self.input, e.size as usize)?);
                }
                ids::DISCARD_PADDING => {
                    // §5.1.3.5.7 — signed nanoseconds of silent padding.
                    meta.discard_padding = Some(read_int(&mut *self.input, e.size as usize)?);
                }
                ids::BLOCK_ADDITIONS => {
                    // RFC 9559 §5.1.3.5.2 — per-Block side-channel
                    // payloads, surfaced through `block_additions()`
                    // alongside the de-laced packets.
                    let ba_end = self.input.stream_position()?.saturating_add(e.size);
                    let list = parse_block_additions(&mut *self.input, ba_end)?;
                    if !list.is_empty() {
                        additions = Some(std::sync::Arc::new(list));
                    }
                }
                ids::BLOCK_VIRTUAL => {
                    // RFC 9559 Appendix A.3 — reclaimed data-less Block.
                    meta.block_virtual = Some(read_bytes(&mut *self.input, e.size as usize)?);
                }
                ids::REFERENCE_VIRTUAL => {
                    // RFC 9559 Appendix A.4 — reclaimed Segment Position of
                    // a virtual Block's data.
                    meta.reference_virtual = Some(read_int(&mut *self.input, e.size as usize)?);
                }
                ids::SLICES => {
                    // RFC 9559 Appendix A.5..A.11 — reclaimed per-frame
                    // time-slice descriptions; surfaced for re-mux.
                    let s_end = self.input.stream_position()?.saturating_add(e.size);
                    parse_slices(&mut *self.input, s_end, &mut meta.slices)?;
                }
                ids::REFERENCE_FRAME => {
                    // RFC 9559 Appendix A.12..A.14 — reclaimed Smooth FF/RW
                    // trick-track back-reference.
                    let rf_end = self.input.stream_position()?.saturating_add(e.size);
                    meta.reference_frame = Some(parse_reference_frame(&mut *self.input, rf_end)?);
                }
                _ => skip(&mut *self.input, e.size)?,
            }
        }
        if let Some(b) = block {
            // For BlockGroup, the lacing flags are in the same place as
            // SimpleBlock (the "keyframe" bit doesn't exist in plain Block —
            // keyframe-ness is inferred from absence of ReferenceBlock).
            let meta = if meta.is_empty() {
                None
            } else {
                Some(std::sync::Arc::new(meta))
            };
            self.queue_block_packets_with(
                b,
                cluster_timecode,
                is_keyframe,
                duration,
                additions,
                meta,
            )?;
        }
        Ok(())
    }

    /// Read the fixed head of a Block / SimpleBlock body of `size` bytes
    /// (RFC 9559 §10.1 / §10.2) and then its data — unless the Block is
    /// for a track nobody reads, in which case the data is stepped over
    /// without being read. `None`: nothing to hand out.
    ///
    /// `limit` is the end of the enclosing element when that is known
    /// (a bounded Cluster, a BlockGroup): a Block declared to run past
    /// it is refused before anything is read or skipped, so a forged
    /// size can neither swallow the elements that follow as payload nor
    /// park the reader beyond them.
    fn read_block(&mut self, size: u64, limit: Option<u64>) -> Result<Option<BlockRead>> {
        let start = self.input.stream_position()?;
        let end = start.saturating_add(size);
        if limit.is_some_and(|l| end > l) || !self.input.has_bytes_to(end)? {
            return Err(Error::from(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "MKV: Block runs past the end of its parent or of the input",
            )));
        }
        let (track_number, width) = read_vint(&mut *self.input, false).map_err(malformed)?;
        if (width as u64).saturating_add(3) > size {
            // The element is too short to hold a Block head: its
            // contents are malformed, not missing.
            return Err(Error::invalid("MKV: Block shorter than its header"));
        }
        let mut rest = [0u8; 3];
        self.input.read_exact(&mut rest)?;
        let stream_idx = match self.track_index_by_number.get(&track_number) {
            Some(&i) if self.stream_wanted(i) => i,
            // Unknown track, or a stream the consumer said it will not
            // read: skip the payload.
            _ => {
                self.input.seek(SeekFrom::Start(end))?;
                return Ok(None);
            }
        };
        let body = self.input.read_vec(size - width as u64 - 3)?;
        Ok(Some(BlockRead {
            stream_idx,
            timecode_offset: i16::from_be_bytes([rest[0], rest[1]]) as i64,
            flags: rest[2],
            body,
        }))
    }

    /// Whether every frame of this stream is a random access point —
    /// see [`crate::codec_id::every_frame_is_random_access`].
    fn every_frame_is_rap(&self, stream_idx: u32) -> bool {
        self.streams.get(stream_idx as usize).is_some_and(|s| {
            crate::codec_id::every_frame_is_random_access(
                s.params.media_type,
                s.params.codec_id.as_str(),
            )
        })
    }

    /// Whether Blocks of this stream are read at all — see
    /// [`Demuxer::set_active_streams`].
    fn stream_wanted(&self, stream_idx: u32) -> bool {
        match &self.active_streams {
            None => true,
            // A virtual track's packets are copies of its sources'.
            Some(_) if self.apply_track_operations => true,
            Some(active) => active.get(stream_idx as usize).copied().unwrap_or(false),
        }
    }

    fn queue_block_packets_with(
        &mut self,
        block: BlockRead,
        cluster_timecode: i64,
        default_keyframe: bool,
        explicit_duration: Option<i64>,
        additions: Option<std::sync::Arc<Vec<BlockAddition>>>,
        meta: Option<std::sync::Arc<BlockGroupMeta>>,
    ) -> Result<()> {
        let BlockRead {
            stream_idx,
            timecode_offset,
            flags,
            body,
        } = block;
        // SimpleBlock: bit 7 of the flags is `KEY` (RFC 9559 §10.2, set
        // when the Block holds only key frames) and is the packet's
        // keyframe flag as written. A Block inside a BlockGroup has no
        // such bit; its caller passes `default_keyframe` (cleared by a
        // `ReferenceBlock`).
        let lacing = (flags >> 1) & 0x03;
        // On a track whose every frame is a random access point (§10:
        // audio and subtitles) the packet is a key frame whatever the
        // file says — writers exist that leave the bit clear there.
        let keyframe = flags & 0x80 != 0 || default_keyframe || self.every_frame_is_rap(stream_idx);

        // An unlaced Block is one frame: the data read from the input is
        // the packet payload as it is, never copied again.
        let frames = match lacing {
            0 => Frames::One(body),
            1 => Frames::Many(parse_xiph_lacing(&body).map_err(malformed)?),
            2 => Frames::Many(parse_fixed_lacing(&body).map_err(malformed)?),
            _ => Frames::Many(parse_ebml_lacing(&body).map_err(malformed)?),
        };

        // A Cluster Timestamp is an unsigned 64-bit count on disk; the
        // sum is kept inside `i64` whatever the file claims.
        let pts_base = cluster_timecode.saturating_add(timecode_offset);
        let n_frames = frames.len() as i64;
        // Frame duration in this Segment's ticks: the Block's own
        // `BlockDuration` split over its frames when it has one, else the
        // track's `DefaultDuration` (RFC 9559 §5.1.4.1.13, nanoseconds
        // per frame). It also spaces the frames of a lace, whose
        // timestamps the Block does not carry (§10.3.5: the frames are
        // contiguous).
        let per_frame = explicit_duration.map(|d| d / n_frames.max(1)).or_else(|| {
            let ns = (*self.default_duration_ns.get(stream_idx as usize)?)?;
            let scale = self
                .chain
                .map_or(self.timecode_scale_ns, |c| c.scale_ns)
                .max(1);
            i64::try_from(ns.saturating_add(scale / 2) / scale).ok()
        });
        let chain = self.chain;
        // `DiscardPadding` (§5.1.3.5.7) on a Block whose `BlockDuration`
        // is 0: nothing of it is to be presented. A non-zero
        // `BlockDuration` at or below the padding does not say that —
        // §5.1.3.5.3 does not state whether the duration counts the
        // padding, and writers put the duration left after the trim
        // there (a last Opus packet of 20 ms with 13.5 ms of padding is
        // written with `BlockDuration` 7). Such a Block keeps its
        // audible part; the trim stays on `block_group_meta()`.
        let all_padding = explicit_duration == Some(0)
            && meta
                .as_ref()
                .is_some_and(|m| m.discard_padding.is_some_and(|pad| pad != 0));
        // Where frame `i` of a lace starts, in ticks after the first
        // (§10.3.5: the frames are contiguous): an even share of the
        // Block's own duration, else `i` DefaultDurations — taken in
        // nanoseconds and rounded once, so a 21.33 ms frame does not
        // drift a third of a tick per frame.
        let default_ns = self
            .default_duration_ns
            .get(stream_idx as usize)
            .copied()
            .flatten();
        let scale_ns = chain.map_or(self.timecode_scale_ns, |c| c.scale_ns).max(1);
        let lace_offset = |i: usize| -> i64 {
            match (explicit_duration, default_ns) {
                (Some(d), _) => d.saturating_mul(i as i64) / n_frames.max(1),
                (None, Some(ns)) => i64::try_from(
                    (i as u64).saturating_mul(ns).saturating_add(scale_ns / 2) / scale_ns,
                )
                .unwrap_or(i64::MAX),
                (None, None) => 0,
            }
        };
        let emit = |d: &mut Self, i: usize, f: Vec<u8>| {
            let pts = pts_base.saturating_add(lace_offset(i));
            // A chained Segment's ticks go onto the first Segment's
            // timeline and scale.
            let (pts, per_frame) = match chain {
                Some(c) => (c.timestamp(pts), per_frame.map(|d| c.duration(d))),
                None => (pts, per_frame),
            };
            d.max_end_out = d
                .max_end_out
                .max(pts.saturating_add(per_frame.unwrap_or(0).max(0)));
            // Header-Stripping (RFC 9559 §5.1.4.1.31.6 algo 3) prefix for
            // this stream, prepended to each de-laced frame so the packet
            // carries the original (un-stripped) bytes. Block scope
            // (§5.1.4.1.31.3 bit 0x1) is "all frame contents, excluding
            // lacing data" — each frame after the lace is split. Empty
            // when the track has no reversible Header-Stripping chain
            // (the common case).
            let strip_prefix = d
                .header_strip_prefixes
                .get(stream_idx as usize)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let frame_bytes = if strip_prefix.is_empty() {
                if d.prores_streams.get(stream_idx as usize) == Some(&true) {
                    crate::codec_id::prores_frame_from_block(f)
                } else {
                    f
                }
            } else {
                let mut restored = Vec::with_capacity(strip_prefix.len() + f.len());
                restored.extend_from_slice(strip_prefix);
                restored.extend_from_slice(&f);
                restored
            };
            let mut pkt = Packet::new(stream_idx, d.time_base, frame_bytes);
            pkt.pts = Some(pts);
            pkt.dts = Some(pts);
            pkt.duration = per_frame;
            pkt.flags.discard = all_padding;
            pkt.flags.keyframe = keyframe;
            // BlockAdditions (RFC 9559 §5.1.3.5.2) and the BlockGroup meta
            // children attach to the Block as a whole; every frame de-laced
            // from a laced Block shares the same additions / meta (the spec
            // gives no per-lace-frame split).
            // TrackOperation application (RFC 9559 §18.8): when enabled and
            // this stream is referenced by a virtual track's TrackOperation,
            // follow the real packet with a synthesised copy re-tagged with
            // the virtual track's stream index — "the Block elements (from
            // BlockGroup and SimpleBlock) of all the tracks SHOULD be used
            // as if they were defined for this new virtual Track". The
            // copies are queued immediately after their source frame, so
            // the virtual stream preserves the writer's Block interleave —
            // storage order is coding order per §10 ("Frames using
            // references SHOULD be stored in 'coding order'"), which a
            // PTS re-sort would break. The Block's side channels attach to
            // the Block itself, so each copy shares them.
            let consumers = if d.apply_track_operations {
                d.virtual_consumers
                    .get(stream_idx as usize)
                    .map(Vec::as_slice)
                    .unwrap_or(&[])
            } else {
                &[]
            };
            if consumers.is_empty() {
                d.out_queue.push_back(QueuedPacket {
                    packet: pkt,
                    additions: additions.clone(),
                    meta: meta.clone(),
                    origin: None,
                });
                return;
            }
            let synth: Vec<QueuedPacket> = consumers
                .iter()
                .map(|&origin| {
                    let mut vp = pkt.clone();
                    vp.stream_index = origin.virtual_stream;
                    QueuedPacket {
                        packet: vp,
                        additions: additions.clone(),
                        meta: meta.clone(),
                        origin: Some(origin),
                    }
                })
                .collect();
            d.out_queue.push_back(QueuedPacket {
                packet: pkt,
                additions: additions.clone(),
                meta: meta.clone(),
                origin: None,
            });
            d.out_queue.extend(synth);
        };
        match frames {
            Frames::One(f) => emit(self, 0, f),
            Frames::Many(list) => {
                for (i, f) in list.into_iter().enumerate() {
                    emit(self, i, f);
                }
            }
        }
        Ok(())
    }
}

/// A Cluster `Timestamp` (RFC 9559 §5.1.3.1, an unsigned integer of up
/// to 8 octets) as the signed tick count packet timestamps use,
/// clamped rather than wrapped into the negative range.
fn cluster_ticks(raw: u64) -> i64 {
    raw.min(i64::MAX as u64) as i64
}

/// An error met while parsing bytes that were all read: running out of
/// them means the contents are malformed, not that the input is short —
/// which matters to callers that treat a short input as "not written
/// yet".
fn malformed(e: Error) -> Error {
    if is_short_read(&e) {
        Error::invalid("MKV: Block contents end before its lace or header does")
    } else {
        e
    }
}

/// A Block / SimpleBlock as read from the input: the stream it belongs
/// to, the fixed head, and the data after it (the frame, or the lace).
struct BlockRead {
    stream_idx: u32,
    timecode_offset: i64,
    flags: u8,
    body: Vec<u8>,
}

/// The frames of one Block.
enum Frames {
    One(Vec<u8>),
    Many(Vec<Vec<u8>>),
}

impl Frames {
    fn len(&self) -> usize {
        match self {
            Frames::One(_) => 1,
            Frames::Many(v) => v.len(),
        }
    }
}

// --- Lacing helpers --------------------------------------------------------

fn parse_xiph_lacing(body: &[u8]) -> Result<Vec<Vec<u8>>> {
    if body.is_empty() {
        return Ok(vec![]);
    }
    let n_frames = body[0] as usize + 1;
    let mut sizes = Vec::with_capacity(n_frames);
    let mut i = 1;
    for _ in 0..n_frames - 1 {
        let mut s = 0usize;
        loop {
            if i >= body.len() {
                return Err(Error::invalid("MKV xiph lacing: truncated size"));
            }
            let b = body[i];
            i += 1;
            s += b as usize;
            if b < 255 {
                break;
            }
        }
        sizes.push(s);
    }
    // Last frame size is whatever's left. Guard the subtraction against
    // a crafted lace where the encoded sizes already over-run the body
    // (debug-build subtract would panic; release would wrap to a huge
    // `last_size` that the per-frame bounds check below would then
    // turn into an error — but only after a length lookup that itself
    // could panic on a Vec growth attempt).
    let used: usize = sizes.iter().sum();
    let last_size = (body.len())
        .checked_sub(i)
        .and_then(|rem| rem.checked_sub(used))
        .ok_or_else(|| Error::invalid("MKV xiph lacing: sizes exceed body"))?;
    sizes.push(last_size);
    let mut frames = Vec::with_capacity(n_frames);
    for s in sizes {
        if i + s > body.len() {
            return Err(Error::invalid("MKV xiph lacing: frame exceeds body"));
        }
        frames.push(body[i..i + s].to_vec());
        i += s;
    }
    Ok(frames)
}

fn parse_fixed_lacing(body: &[u8]) -> Result<Vec<Vec<u8>>> {
    if body.is_empty() {
        return Ok(vec![]);
    }
    let n_frames = body[0] as usize + 1;
    let payload = &body[1..];
    if !payload.len().is_multiple_of(n_frames) {
        return Err(Error::invalid("MKV fixed lacing: non-divisible payload"));
    }
    let frame_size = payload.len() / n_frames;
    // `chunks_exact(0)` panics. A zero-length payload with n_frames >= 1
    // is a legitimate "frame size unknown / zero-byte frames" case from
    // a crafted Block — emit n_frames empty sub-frames rather than
    // dividing by zero on the chunker.
    if frame_size == 0 {
        return Ok(vec![Vec::new(); n_frames]);
    }
    let mut frames = Vec::with_capacity(n_frames);
    for c in payload.chunks_exact(frame_size) {
        frames.push(c.to_vec());
    }
    Ok(frames)
}

fn parse_ebml_lacing(body: &[u8]) -> Result<Vec<Vec<u8>>> {
    if body.is_empty() {
        return Ok(vec![]);
    }
    let mut cur = std::io::Cursor::new(body);
    let n_frames = {
        let mut buf = [0u8; 1];
        cur.read_exact(&mut buf)?;
        buf[0] as usize + 1
    };
    // A lace of one frame carries no sizes at all ("lacing size of each
    // frame except the last one", RFC 9559 §10.3.3) — the frame is the
    // rest of the body. §10.3 forbids a writer from lacing a single
    // frame; a reader still has to take it for what it says.
    if n_frames == 1 {
        return Ok(vec![body[1..].to_vec()]);
    }
    let mut sizes = Vec::with_capacity(n_frames);
    // First size: full VINT.
    let (first, _) = read_lace_vint(&mut cur)?;
    sizes.push(first as i64);
    // Remaining sizes: signed deltas (raw VINT minus mid-of-range bias).
    // `n_frames` is `body[0] + 1` so it is at least 1; guard the
    // subtraction so a one-frame lace (which has no deltas to parse)
    // doesn't underflow the range below.
    let delta_count = n_frames.saturating_sub(2);
    for _ in 0..delta_count {
        let (raw, w) = read_lace_vint(&mut cur)?;
        let bias = ((1i64) << (7 * w as i64 - 1)) - 1;
        let signed = (raw as i64) - bias;
        let prev = *sizes.last().unwrap();
        let next = prev
            .checked_add(signed)
            .ok_or_else(|| Error::invalid("MKV ebml lacing: size addition overflow"))?;
        sizes.push(next);
    }
    // Last frame is whatever remains. The arithmetic happens in i64 so
    // an over-sized or contrived `sum` cannot wrap a usize; the per-
    // frame bounds check below rejects out-of-range values.
    let pos = cur.position() as usize;
    let used: i64 = sizes
        .iter()
        .try_fold(0i64, |acc, s| acc.checked_add(*s))
        .ok_or_else(|| Error::invalid("MKV ebml lacing: sizes overflow"))?;
    let last = (body.len() as i64)
        .checked_sub(pos as i64)
        .and_then(|rem| rem.checked_sub(used))
        .ok_or_else(|| Error::invalid("MKV ebml lacing: sizes exceed body"))?;
    sizes.push(last);
    let mut frames = Vec::with_capacity(n_frames);
    let mut i = pos;
    for s in sizes {
        if s < 0 {
            return Err(Error::invalid("MKV ebml lacing: negative frame size"));
        }
        let s_usize = usize::try_from(s)
            .map_err(|_| Error::invalid("MKV ebml lacing: frame size overflows usize"))?;
        let end = i
            .checked_add(s_usize)
            .ok_or_else(|| Error::invalid("MKV ebml lacing: frame offset overflows"))?;
        if end > body.len() {
            return Err(Error::invalid("MKV ebml lacing: invalid frame size"));
        }
        frames.push(body[i..end].to_vec());
        i = end;
    }
    Ok(frames)
}

/// Read a VINT inside an EBML lace (RFC 9559 §10.3.3): the value with
/// the length marker removed, exactly as stored.
///
/// Unlike an Element Data Size, a lace size has no "unknown" encoding:
/// the all-ones pattern is an ordinary value — Table 37 puts it at the
/// top of each width's signed range (`1111 1111` is +2^6, the two-octet
/// all-ones +2^13, and so on), so a frame 64 bytes longer than the one
/// before it is written exactly that way.
fn read_lace_vint(cur: &mut std::io::Cursor<&[u8]>) -> Result<(u64, usize)> {
    let mut first = [0u8; 1];
    cur.read_exact(&mut first)?;
    if first[0] == 0 {
        return Err(Error::invalid("MKV ebml lacing: VINT wider than 8 octets"));
    }
    let width = first[0].leading_zeros() as usize + 1;
    let mut value = (first[0] as u64) & (0xFF >> width);
    let mut rest = [0u8; 7];
    cur.read_exact(&mut rest[..width - 1])?;
    for &b in &rest[..width - 1] {
        value = (value << 8) | b as u64;
    }
    Ok((value, width))
}
