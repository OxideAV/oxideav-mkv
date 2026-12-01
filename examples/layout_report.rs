//! Dev helper: report where a Matroska / WebM file puts its Clusters,
//! Blocks and CuePoints
//! (`cargo run --example layout_report <file>... [--clusters] [--blocks]`).
//!
//! One line of `key=value` fields per file:
//!
//! * `clusters`, `unsized` (Clusters of unknown size), `max_ms` /
//!   `max_bytes` / `max_blocks` (largest Cluster by the span of its
//!   Block timestamps, body size and Block count), `one_block`
//!   (Clusters of a single Block that are not the last);
//! * `vkeys` (video key frames), `key_first` (those that are the first
//!   Block of their Cluster), `key_after_audio` (those with only
//!   non-video Blocks ahead of them in their Cluster), `key_mid` (those
//!   that follow a dependent frame of their track inside a Cluster),
//!   `ahead_max` (most Blocks ahead of a `key_after_audio` frame),
//!   `straddle_prev` (video key frames that start a Cluster while an
//!   audio Block still sounding at their timestamp sits in the Cluster
//!   before);
//! * `back_file` (Blocks stamped earlier than the Block before them in
//!   the file, whatever the track), `back_track` (the same within one
//!   track: reordered frames), `neg_offset` (Blocks before their
//!   Cluster's Timestamp), `cluster_back` (Clusters whose Timestamp is
//!   lower than the previous one's);
//! * `nonkey_audio` (audio / subtitle Blocks stored as dependent),
//!   `groups` (Blocks in a BlockGroup), `laced` (Blocks with lacing);
//! * `cues`, `cue_v` / `cue_a` / `cue_s` (CuePoint entries per track
//!   type), `cue_a_gap` (smallest distance in ms between two CuePoints
//!   of one audio track), `cue_relpos` (entries with a
//!   CueRelativePosition), `cues_at` (`front` / `end` / `none`).
//!
//! `--clusters` adds a line per Cluster, `--blocks` a line per Block.

use std::collections::BTreeMap;
use std::io::Cursor;

use oxideav_mkv::ebml::{VINT_UNKNOWN_SIZE, read_element_header};
use oxideav_mkv::ids;

/// One Block as stored.
struct Stored {
    track: u64,
    ms: i64,
    key: bool,
    grouped: bool,
    laced: bool,
    bytes: u64,
}

struct ClusterRecord {
    position: u64,
    timestamp: i64,
    sized: bool,
    body_bytes: u64,
    blocks: Vec<Stored>,
}

fn uint(b: &[u8]) -> u64 {
    b.iter().fold(0u64, |v, x| v << 8 | *x as u64)
}

/// Track number VINT at the head of a Block: (number, length).
fn block_track(b: &[u8]) -> (u64, usize) {
    let len = (b[0].leading_zeros() as usize + 1).min(8);
    let mut v = (b[0] as u64) & (0xFFu64 >> len);
    for x in &b[1..len] {
        v = v << 8 | *x as u64;
    }
    (v, len)
}

#[derive(Default)]
struct Report {
    /// Track number -> TrackType (1 video, 2 audio, 17 subtitle).
    kinds: BTreeMap<u64, u64>,
    clusters: Vec<ClusterRecord>,
    /// (track, CueTime, has CueRelativePosition).
    cues: Vec<(u64, u64, bool)>,
    cues_at: &'static str,
    scale_ns: u64,
}

fn parse(bytes: &[u8]) -> Result<Report, Box<dyn std::error::Error>> {
    let mut cur = Cursor::new(bytes);
    let ebml = read_element_header(&mut cur)?;
    cur.set_position(cur.position() + ebml.size);
    let seg = read_element_header(&mut cur)?;
    if seg.id != ids::SEGMENT {
        return Err("no Segment after the EBML header".into());
    }
    let segment_body = cur.position();
    let mut r = Report {
        cues_at: "none",
        scale_ns: 1_000_000,
        ..Report::default()
    };
    let mut cluster_end = 0u64;
    while (cur.position() as usize) < bytes.len() {
        let at = cur.position();
        let Ok(e) = read_element_header(&mut cur) else {
            break;
        };
        let body = cur.position() as usize;
        let end = (body as u64).saturating_add(e.size).min(bytes.len() as u64) as usize;
        let payload = &bytes[body..end];
        match e.id {
            ids::CLUSTER => {
                r.clusters.push(ClusterRecord {
                    position: at - segment_body,
                    timestamp: 0,
                    sized: e.size != VINT_UNKNOWN_SIZE,
                    body_bytes: 0,
                    blocks: Vec::new(),
                });
                cluster_end = if e.size == VINT_UNKNOWN_SIZE {
                    u64::MAX
                } else {
                    end as u64
                };
                continue;
            }
            // Masters this report looks into.
            ids::TRACKS | ids::INFO => continue,
            ids::CUES => {
                r.cues_at = if r.clusters.is_empty() {
                    "front"
                } else {
                    "end"
                };
                let mut c = Cursor::new(payload);
                while (c.position() as usize) < payload.len() {
                    let p = read_element_header(&mut c)?;
                    let p_body = c.position() as usize;
                    let p_end = p_body + p.size as usize;
                    if p.id == ids::CUE_POINT {
                        let mut time = 0;
                        let mut q = Cursor::new(&payload[p_body..p_end]);
                        let inner = &payload[p_body..p_end];
                        while (q.position() as usize) < inner.len() {
                            let t = read_element_header(&mut q)?;
                            let t_body = q.position() as usize;
                            let t_end = t_body + t.size as usize;
                            if t.id == ids::CUE_TIME {
                                time = uint(&inner[t_body..t_end]);
                            } else if t.id == ids::CUE_TRACK_POSITIONS {
                                let pos = &inner[t_body..t_end];
                                let mut s = Cursor::new(pos);
                                let (mut track, mut rel) = (0, false);
                                while (s.position() as usize) < pos.len() {
                                    let f = read_element_header(&mut s)?;
                                    let f_body = s.position() as usize;
                                    let f_end = f_body + f.size as usize;
                                    match f.id {
                                        ids::CUE_TRACK => track = uint(&pos[f_body..f_end]),
                                        0xF0 => rel = true,
                                        _ => {}
                                    }
                                    s.set_position(f_end as u64);
                                }
                                r.cues.push((track, time, rel));
                            }
                            q.set_position(t_end as u64);
                        }
                    }
                    c.set_position(p_end as u64);
                }
            }
            // TimestampScale.
            0x2AD7B1 => r.scale_ns = uint(payload),
            ids::TRACK_ENTRY => {
                let mut c = Cursor::new(payload);
                let (mut number, mut kind) = (0, 0);
                while (c.position() as usize) < payload.len() {
                    let f = read_element_header(&mut c)?;
                    let f_body = c.position() as usize;
                    let f_end = f_body + f.size as usize;
                    match f.id {
                        ids::TRACK_NUMBER => number = uint(&payload[f_body..f_end]),
                        ids::TRACK_TYPE => kind = uint(&payload[f_body..f_end]),
                        _ => {}
                    }
                    c.set_position(f_end as u64);
                }
                r.kinds.insert(number, kind);
            }
            ids::TIMECODE if !r.clusters.is_empty() && (at < cluster_end) => {
                r.clusters.last_mut().unwrap().timestamp = uint(payload) as i64;
            }
            ids::SIMPLE_BLOCK if !r.clusters.is_empty() => {
                let (track, n) = block_track(payload);
                let offset = i16::from_be_bytes([payload[n], payload[n + 1]]) as i64;
                let flags = payload[n + 2];
                let c = r.clusters.last_mut().unwrap();
                c.blocks.push(Stored {
                    track,
                    ms: c.timestamp + offset,
                    key: flags & 0x80 != 0,
                    grouped: false,
                    laced: flags & 0x06 != 0,
                    bytes: e.size,
                });
            }
            ids::BLOCK_GROUP if !r.clusters.is_empty() => {
                let mut c = Cursor::new(payload);
                let (mut block, mut referenced) = (None, false);
                while (c.position() as usize) < payload.len() {
                    let f = read_element_header(&mut c)?;
                    let f_body = c.position() as usize;
                    let f_end = f_body + f.size as usize;
                    match f.id {
                        ids::BLOCK => {
                            let b = &payload[f_body..f_end];
                            let (track, n) = block_track(b);
                            block = Some((
                                track,
                                i16::from_be_bytes([b[n], b[n + 1]]) as i64,
                                b[n + 2] & 0x06 != 0,
                                f.size,
                            ));
                        }
                        ids::REFERENCE_BLOCK => referenced = true,
                        _ => {}
                    }
                    c.set_position(f_end as u64);
                }
                if let Some((track, offset, laced, size)) = block {
                    let c = r.clusters.last_mut().unwrap();
                    c.blocks.push(Stored {
                        track,
                        ms: c.timestamp + offset,
                        key: !referenced,
                        grouped: true,
                        laced,
                        bytes: size,
                    });
                }
            }
            _ => {}
        }
        if e.size == VINT_UNKNOWN_SIZE {
            break;
        }
        if let Some(c) = r.clusters.last_mut()
            && (at < cluster_end)
        {
            c.body_bytes += (end - at as usize) as u64;
        }
        cur.set_position(end as u64);
    }
    Ok(r)
}

fn summarise(r: &Report) -> String {
    let kind = |t: u64| r.kinds.get(&t).copied().unwrap_or(0);
    let (mut max_ms, mut max_bytes, mut max_blocks, mut one_block, mut unsized_) =
        (0i64, 0u64, 0usize, 0u32, 0u32);
    let (mut vkeys, mut key_first, mut key_after_audio, mut key_mid, mut ahead_max) =
        (0u32, 0u32, 0u32, 0u32, 0usize);
    let (mut back_file, mut back_track, mut neg_offset, mut cluster_back) =
        (0u32, 0u32, 0u32, 0u32);
    let (mut nonkey_audio, mut groups, mut laced, mut straddle_prev) = (0u32, 0u32, 0u32, 0u32);
    let mut last_file: Option<i64> = None;
    let mut last_track: BTreeMap<u64, i64> = BTreeMap::new();
    // Per audio track: the two most recent Block timestamps and the
    // index of the Cluster holding the later one.
    let mut audio_tail: BTreeMap<u64, (Option<i64>, i64, usize)> = BTreeMap::new();
    for (ci, c) in r.clusters.iter().enumerate() {
        unsized_ += u32::from(!c.sized);
        max_bytes = max_bytes.max(c.body_bytes);
        max_blocks = max_blocks.max(c.blocks.len());
        if c.blocks.len() == 1 && ci + 1 != r.clusters.len() {
            one_block += 1;
        }
        if ci > 0 && c.timestamp < r.clusters[ci - 1].timestamp {
            cluster_back += 1;
        }
        let (lo, hi) = c.blocks.iter().fold((i64::MAX, i64::MIN), |(lo, hi), b| {
            (lo.min(b.ms), hi.max(b.ms))
        });
        if !c.blocks.is_empty() {
            max_ms = max_ms.max(hi - lo);
        }
        let mut dependent_seen: BTreeMap<u64, bool> = BTreeMap::new();
        let mut video_seen = false;
        for (bi, b) in c.blocks.iter().enumerate() {
            let k = kind(b.track);
            groups += u32::from(b.grouped);
            laced += u32::from(b.laced);
            neg_offset += u32::from(b.ms < c.timestamp);
            if last_file.is_some_and(|t| b.ms < t) {
                back_file += 1;
            }
            last_file = Some(b.ms);
            if last_track.get(&b.track).is_some_and(|t| b.ms < *t) {
                back_track += 1;
            }
            last_track.insert(b.track, b.ms);
            if k == 1 {
                if b.key {
                    vkeys += 1;
                    if bi == 0 {
                        key_first += 1;
                        // Audio of the Cluster before that is still
                        // sounding at this timestamp (its length taken
                        // from the spacing of the track's last Blocks).
                        if audio_tail.values().any(|(prev, last, at)| {
                            let len = prev.map_or(0, |p| last - p);
                            *at + 1 == ci && *last < b.ms && last + len > b.ms
                        }) {
                            straddle_prev += 1;
                        }
                    } else if !video_seen {
                        key_after_audio += 1;
                        ahead_max = ahead_max.max(bi);
                    } else if dependent_seen.get(&b.track).copied().unwrap_or(false) {
                        key_mid += 1;
                    }
                } else {
                    dependent_seen.insert(b.track, true);
                }
                video_seen = true;
            } else {
                nonkey_audio += u32::from(!b.key);
                if k == 2 {
                    let prev = audio_tail.get(&b.track).map(|e| e.1);
                    audio_tail.insert(b.track, (prev, b.ms, ci));
                }
            }
        }
    }
    let (mut cue_v, mut cue_a, mut cue_s, mut cue_relpos) = (0u32, 0u32, 0u32, 0u32);
    let mut cue_a_gap: Option<u64> = None;
    let mut last_cue: BTreeMap<u64, u64> = BTreeMap::new();
    for (track, time, rel) in &r.cues {
        cue_relpos += u32::from(*rel);
        match kind(*track) {
            1 => cue_v += 1,
            2 => {
                cue_a += 1;
                if let Some(prev) = last_cue.insert(*track, *time) {
                    let gap = time.saturating_sub(prev);
                    cue_a_gap = Some(cue_a_gap.map_or(gap, |g| g.min(gap)));
                }
            }
            _ => cue_s += 1,
        }
    }
    let scale = r.scale_ns as f64 / 1e6;
    format!(
        "clusters={} unsized={unsized_} max_ms={:.0} max_bytes={max_bytes} max_blocks={max_blocks} \
         one_block={one_block} vkeys={vkeys} key_first={key_first} key_after_audio={key_after_audio} \
         key_mid={key_mid} ahead_max={ahead_max} straddle_prev={straddle_prev} back_file={back_file} \
         back_track={back_track} neg_offset={neg_offset} cluster_back={cluster_back} \
         nonkey_audio={nonkey_audio} groups={groups} laced={laced} cues={} cue_v={cue_v} \
         cue_a={cue_a} cue_s={cue_s} cue_a_gap={} cue_relpos={cue_relpos} cues_at={}",
        r.clusters.len(),
        max_ms as f64 * scale,
        r.cues.len(),
        cue_a_gap.map_or_else(|| "-".to_string(), |g| format!("{:.0}", g as f64 * scale)),
        r.cues_at,
    )
}

fn main() {
    let (mut per_cluster, mut per_block) = (false, false);
    let mut paths = Vec::new();
    for a in std::env::args().skip(1) {
        match a.as_str() {
            "--clusters" => per_cluster = true,
            "--blocks" => per_block = true,
            _ => paths.push(a),
        }
    }
    if paths.is_empty() {
        eprintln!("usage: layout_report <file>... [--clusters] [--blocks]");
        std::process::exit(2);
    }
    let mut failed = false;
    for path in &paths {
        let report = std::fs::read(path)
            .map_err(Into::into)
            .and_then(|bytes| parse(&bytes));
        match report {
            Ok(r) => {
                println!("{path} {}", summarise(&r));
                if per_cluster || per_block {
                    for c in &r.clusters {
                        println!(
                            "  C pos={} ts={} bytes={} blocks={} first={}",
                            c.position,
                            c.timestamp,
                            c.body_bytes,
                            c.blocks.len(),
                            c.blocks.first().map_or_else(
                                || "-".to_string(),
                                |b| format!(
                                    "t{}{}@{}",
                                    b.track,
                                    if b.key { "K" } else { "" },
                                    b.ms
                                )
                            ),
                        );
                        if per_block {
                            for b in &c.blocks {
                                println!(
                                    "    B t{} {} {}{}{} {}",
                                    b.track,
                                    b.ms,
                                    if b.key { "K" } else { "-" },
                                    if b.grouped { "G" } else { "-" },
                                    if b.laced { "L" } else { "-" },
                                    b.bytes
                                );
                            }
                        }
                    }
                }
            }
            Err(e) => {
                eprintln!("{path}: {e}");
                failed = true;
            }
        }
    }
    if failed {
        std::process::exit(1);
    }
}
