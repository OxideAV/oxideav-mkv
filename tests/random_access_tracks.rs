//! Tracks whose every frame is a random access point (RFC 9559 §10:
//! "Usually, all audio and subtitle BlockGroups or SimpleBlocks are
//! RAPs ... Frames that are RAPs MUST set the keyframe flag if they are
//! in a SimpleBlock or their parent BlockGroup MUST NOT contain a
//! ReferenceBlock").
//!
//! An audio or subtitle packet that arrives without its key-frame flag
//! (many encoders of such codecs never set it) is still written as a
//! key frame, in every writer mode, and read back as one — also from a
//! file whose writer left the bit clear.

use std::io::Cursor;
use std::sync::{Arc, Mutex};

use oxideav_core::{
    CodecId, CodecParameters, ContainerRegistry, Demuxer, Error, Muxer, NullCodecResolver, Packet,
    ReadSeek, StreamInfo, TimeBase,
};
use oxideav_mkv::demux::{MkvDemuxer, open_typed};
use oxideav_mkv::ebml::{VINT_UNKNOWN_SIZE, read_element_header, write_element_id, write_vint};
use oxideav_mkv::ids;
use oxideav_mkv::mux::{BlockGroupOptions, LacingMode, MkvMuxer, MkvTrackTiming};

const TB: TimeBase = TimeBase::new(1, 1000);

#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Cursor<Vec<u8>>>>);

impl std::io::Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl std::io::Seek for Sink {
    fn seek(&mut self, p: std::io::SeekFrom) -> std::io::Result<u64> {
        self.0.lock().unwrap().seek(p)
    }
}

impl Sink {
    fn bytes(&self) -> Vec<u8> {
        self.0.lock().unwrap().get_ref().clone()
    }
}

fn stream(index: u32, params: CodecParameters) -> StreamInfo {
    StreamInfo {
        index,
        time_base: TB,
        duration: None,
        start_time: Some(0),
        params,
    }
}

fn video() -> CodecParameters {
    let mut p = CodecParameters::video(CodecId::new("vp9"));
    p.width = Some(64);
    p.height = Some(48);
    p
}

fn audio(codec: &str) -> CodecParameters {
    let mut p = CodecParameters::audio(CodecId::new(codec));
    p.sample_rate = Some(48_000);
    p.channels = Some(2);
    p
}

fn packet(stream: u32, pts: i64, duration: Option<i64>, key: bool, data: Vec<u8>) -> Packet {
    let mut p = Packet::new(stream, TB, data);
    p.pts = Some(pts);
    p.duration = duration;
    p.flags.keyframe = key;
    p
}

fn open(bytes: Vec<u8>) -> MkvDemuxer {
    let rs: Box<dyn ReadSeek> = Box::new(Cursor::new(bytes));
    open_typed(rs, &NullCodecResolver).expect("open")
}

fn drain(dmx: &mut dyn Demuxer) -> Vec<Packet> {
    let mut out = Vec::new();
    loop {
        match dmx.next_packet() {
            Ok(p) => out.push(p),
            Err(Error::Eof) => return out,
            Err(e) => panic!("{e}"),
        }
    }
}

/// One Block as stored: its track number, whether it is a `SimpleBlock`,
/// its flags octet, and how many `ReferenceBlock`s its group holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stored {
    track: u8,
    simple: bool,
    flags: u8,
    references: usize,
}

/// Every Block of the file, in storage order. Clusters of unknown size
/// (the live layout) are walked up to the next Top-Level element.
fn stored_blocks(bytes: &[u8]) -> Vec<Stored> {
    let mut cur = Cursor::new(bytes);
    let ebml = read_element_header(&mut cur).unwrap();
    cur.set_position(cur.position() + ebml.size);
    let seg = read_element_header(&mut cur).unwrap();
    assert_eq!(seg.id, ids::SEGMENT);
    let mut out = Vec::new();
    while (cur.position() as usize) < bytes.len() {
        let e = read_element_header(&mut cur).unwrap();
        let body = cur.position();
        match e.id {
            // Descend: the children are read by this same loop.
            ids::CLUSTER => {}
            ids::SIMPLE_BLOCK => {
                let b = &bytes[body as usize..];
                out.push(Stored {
                    track: b[0] & 0x7F,
                    simple: true,
                    flags: b[3],
                    references: 0,
                });
                cur.set_position(body + e.size);
            }
            ids::BLOCK_GROUP => {
                let end = body + e.size;
                let mut s = Stored {
                    track: 0,
                    simple: false,
                    flags: 0,
                    references: 0,
                };
                while cur.position() < end {
                    let c = read_element_header(&mut cur).unwrap();
                    let c_body = cur.position() as usize;
                    match c.id {
                        ids::BLOCK => {
                            s.track = bytes[c_body] & 0x7F;
                            s.flags = bytes[c_body + 3];
                        }
                        ids::REFERENCE_BLOCK => s.references += 1,
                        _ => {}
                    }
                    cur.set_position(c_body as u64 + c.size);
                }
                out.push(s);
            }
            _ => {
                assert_ne!(e.size, VINT_UNKNOWN_SIZE);
                cur.set_position(body + e.size);
            }
        }
    }
    out
}

/// A VP9 + Opus + SubRip programme, two seconds long, whose audio and
/// subtitle packets all arrive WITHOUT the key-frame flag.
fn programme() -> (Vec<StreamInfo>, Vec<Packet>) {
    let streams = vec![
        stream(0, video()),
        stream(1, audio("opus")),
        stream(2, CodecParameters::subtitle(CodecId::new("subrip"))),
    ];
    let mut packets = Vec::new();
    for i in 0..100i64 {
        if i % 2 == 0 {
            let n = i / 2;
            packets.push(packet(0, n * 40, Some(40), n % 25 == 0, vec![n as u8; 90]));
        }
        // A 20 ms Opus packet (TOC: config 31, mono, one frame).
        packets.push(packet(1, i * 20, Some(20), false, vec![0xF8, i as u8, 3]));
        if i % 40 == 5 {
            packets.push(packet(2, i * 20, Some(300), false, b"line".to_vec()));
        }
    }
    (streams, packets)
}

type Configure = fn(&mut MkvMuxer);

fn modes() -> Vec<(&'static str, bool, Configure)> {
    vec![
        ("matroska file", false, |_| {}),
        ("matroska live", false, |m| {
            m.with_live_streaming().unwrap();
        }),
        ("matroska front index", false, |m| {
            m.with_front_cues(4096).unwrap();
        }),
        ("matroska small clusters", false, |m| {
            m.with_cluster_limits(100, 1 << 20).unwrap();
        }),
        ("matroska laced", false, |m| {
            m.with_block_lacing(LacingMode::Xiph).unwrap();
            m.set_track_timing(
                1,
                MkvTrackTiming::default().with_default_duration(Some(20_000_000)),
            )
            .unwrap();
        }),
        ("webm file", true, |_| {}),
        ("webm live", true, |m| {
            m.with_live_streaming().unwrap();
        }),
    ]
}

fn mux(webm: bool, configure: Configure, streams: &[StreamInfo], packets: &[Packet]) -> Vec<u8> {
    let sink = Sink::default();
    let mut mux = if webm {
        MkvMuxer::new_webm(Box::new(sink.clone()), streams).unwrap()
    } else {
        MkvMuxer::new_matroska(Box::new(sink.clone()), streams).unwrap()
    };
    configure(&mut mux);
    mux.write_header().unwrap();
    for p in packets {
        mux.write_packet(p).unwrap();
    }
    mux.write_trailer().unwrap();
    drop(mux);
    sink.bytes()
}

fn assert_stored_as_key_frames(label: &str, bytes: &[u8], video_keys: usize) {
    let blocks = stored_blocks(bytes);
    assert!(!blocks.is_empty(), "{label}: no Blocks found");
    for b in &blocks {
        if b.track == 1 {
            continue;
        }
        if b.simple {
            assert_eq!(
                b.flags & 0x80,
                0x80,
                "{label}: track {} SimpleBlock without the key-frame bit",
                b.track
            );
        } else {
            assert_eq!(
                b.references, 0,
                "{label}: track {} BlockGroup with a ReferenceBlock",
                b.track
            );
        }
    }
    // Video keeps what the packets said.
    let keys = blocks
        .iter()
        .filter(|b| b.track == 1 && b.simple && b.flags & 0x80 != 0)
        .count();
    assert_eq!(keys, video_keys, "{label}: video key frames");
}

#[test]
fn unflagged_audio_and_subtitle_packets_are_stored_as_key_frames_in_every_mode() {
    let (streams, packets) = programme();
    for (label, webm, configure) in modes() {
        let streams: Vec<StreamInfo> = if webm {
            streams[..2].to_vec()
        } else {
            streams.clone()
        };
        let packets: Vec<Packet> = packets
            .iter()
            .filter(|p| (p.stream_index as usize) < streams.len())
            .cloned()
            .collect();
        let bytes = mux(webm, configure, &streams, &packets);
        assert_stored_as_key_frames(label, &bytes, 2);
        let mut dmx = open(bytes);
        let read = drain(&mut dmx);
        assert_eq!(read.len(), packets.len(), "{label}");
        for p in &read {
            let expect = p.stream_index != 0 || p.pts.unwrap() % 1000 == 0;
            assert_eq!(p.flags.keyframe, expect, "{label}: {:?}", p.pts);
        }
    }
}

#[test]
fn the_registry_muxers_store_unflagged_audio_as_key_frames() {
    let mut reg = ContainerRegistry::new();
    oxideav_mkv::register_containers(&mut reg);
    let (streams, packets) = programme();
    for name in ["webm", "matroska"] {
        let n = if name == "webm" { 2 } else { 3 };
        let sink = Sink::default();
        let mut mux = reg
            .open_muxer(name, Box::new(sink.clone()), &streams[..n])
            .unwrap();
        mux.write_header().unwrap();
        for p in packets.iter().filter(|p| (p.stream_index as usize) < n) {
            mux.write_packet(p).unwrap();
        }
        mux.write_trailer().unwrap();
        drop(mux);
        assert_stored_as_key_frames(name, &sink.bytes(), 2);
    }
}

#[test]
fn an_audio_only_file_has_every_block_and_cue_on_a_key_frame() {
    let streams = [stream(0, audio("opus"))];
    let packets: Vec<Packet> = (0..500)
        .map(|i| packet(0, i * 20, Some(20), false, vec![0xF8, i as u8]))
        .collect();
    for webm in [false, true] {
        let bytes = mux(webm, |_| {}, &streams, &packets);
        let blocks = stored_blocks(&bytes);
        assert_eq!(blocks.len(), 500);
        assert!(blocks.iter().all(|b| b.simple && b.flags & 0x80 != 0));
        let mut dmx = open(bytes);
        // Cues every half second at most (§22.1), each on a Block that
        // reads back as a key frame at the Cue's time.
        let times: Vec<u64> = dmx.cue_points().iter().map(|c| c.time).collect();
        assert!(times.len() >= 10, "{times:?}");
        for t in times {
            let landed = dmx.seek_to(0, t as i64).unwrap();
            assert_eq!(landed, t as i64);
            let p = dmx.next_packet().unwrap();
            assert_eq!(p.pts, Some(t as i64));
            assert!(p.flags.keyframe);
        }
    }
}

#[test]
fn a_block_group_on_an_audio_or_subtitle_track_never_references() {
    let (streams, _) = programme();
    let sink = Sink::default();
    let mut mux = MkvMuxer::new_matroska(Box::new(sink.clone()), &streams).unwrap();
    mux.write_header().unwrap();
    mux.write_packet(&packet(0, 0, Some(40), true, vec![1; 40]))
        .unwrap();
    // DiscardPadding forces the BlockGroup form; the caller also hands
    // over a ReferenceBlock list (as a copy of a mis-written file would).
    let opts = BlockGroupOptions::default().with_discard_padding(Some(1_000_000));
    mux.write_packet_with_block_group(&packet(1, 0, Some(20), false, vec![0xF8, 1]), &opts)
        .unwrap();
    let opts = BlockGroupOptions::default().with_reference_blocks(vec![-20]);
    mux.write_packet_with_block_group(&packet(1, 20, Some(20), false, vec![0xF8, 2]), &opts)
        .unwrap();
    // A subtitle is always a BlockGroup (it needs its BlockDuration).
    mux.write_packet(&packet(2, 0, Some(500), false, b"a".to_vec()))
        .unwrap();
    // Video: an unflagged packet in a BlockGroup still references.
    mux.write_packet_with_block_group(
        &packet(0, 40, Some(40), false, vec![2; 40]),
        &BlockGroupOptions::default(),
    )
    .unwrap();
    mux.write_trailer().unwrap();
    drop(mux);
    let bytes = sink.bytes();
    let blocks = stored_blocks(&bytes);
    let groups: Vec<_> = blocks.iter().filter(|b| !b.simple).collect();
    assert_eq!(groups.len(), 4);
    for g in &groups {
        assert_eq!(g.references, usize::from(g.track == 1), "{g:?}");
    }
    let mut dmx = open(bytes);
    for p in drain(&mut dmx) {
        let expect = p.stream_index != 0 || p.pts == Some(0);
        assert_eq!(p.flags.keyframe, expect);
    }
}

#[test]
fn codecs_with_dependent_audio_frames_keep_their_flags() {
    // MLP / TrueHD: a decoder starts only at a major sync, so the flag
    // carries information and is stored and read back as given.
    for codec in ["truehd", "mlp"] {
        let streams = [stream(0, audio(codec))];
        let packets: Vec<Packet> = (0..64)
            .map(|i| packet(0, i * 5, None, i % 16 == 0, vec![i as u8; 30]))
            .collect();
        let bytes = mux(false, |_| {}, &streams, &packets);
        let blocks = stored_blocks(&bytes);
        assert_eq!(blocks.iter().filter(|b| b.flags & 0x80 != 0).count(), 4);
        let mut dmx = open(bytes);
        // Every Cue is on a key frame.
        for c in dmx.cue_points() {
            assert_eq!(c.time % 80, 0, "Cue on a dependent frame: {}", c.time);
        }
        let read = drain(&mut dmx);
        for (r, w) in read.iter().zip(&packets) {
            assert_eq!(r.flags.keyframe, w.flags.keyframe);
        }
    }
}

// ---------------------------------------------------------------------
// Reading a file whose writer left the bit clear
// ---------------------------------------------------------------------

fn elem(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out = write_element_id(id);
    out.extend_from_slice(&write_vint(body.len() as u64, 0));
    out.extend_from_slice(body);
    out
}

fn uint(id: u32, value: u64) -> Vec<u8> {
    let bytes = value.to_be_bytes();
    let skip = bytes.iter().take_while(|b| **b == 0).count().min(7);
    elem(id, &bytes[skip..])
}

fn track_entry(number: u64, kind: u64, codec: &str) -> Vec<u8> {
    let mut t = uint(ids::TRACK_NUMBER, number);
    t.extend(uint(ids::TRACK_UID, number));
    t.extend(uint(ids::TRACK_TYPE, kind));
    t.extend(elem(ids::CODEC_ID, codec.as_bytes()));
    elem(ids::TRACK_ENTRY, &t)
}

/// A file with an audio track (number 1), a subtitle track (2) and a
/// video track (3) whose Blocks are all stored as NON key frames:
/// SimpleBlocks with the bit clear, and BlockGroups with a
/// ReferenceBlock.
fn file_without_key_flags() -> Vec<u8> {
    let mut header = uint(ids::EBML_VERSION, 1);
    header.extend(uint(ids::EBML_READ_VERSION, 1));
    header.extend(elem(ids::EBML_DOC_TYPE, b"matroska"));
    header.extend(uint(ids::EBML_DOC_TYPE_VERSION, 4));
    header.extend(uint(ids::EBML_DOC_TYPE_READ_VERSION, 2));
    let mut out = elem(ids::EBML_HEADER, &header);

    let info = uint(ids::TIMECODE_SCALE, 1_000_000);
    let mut tracks = track_entry(1, 2, "A_OPUS");
    tracks.extend(track_entry(2, 0x11, "S_TEXT/UTF8"));
    tracks.extend(track_entry(3, 1, "V_VP9"));

    let mut cluster = uint(ids::TIMECODE, 0);
    for i in 0..10u8 {
        let t = (i as i16 * 20).to_be_bytes();
        // Audio: SimpleBlock, flags 0x00.
        cluster.extend(elem(ids::SIMPLE_BLOCK, &[0x81, t[0], t[1], 0x00, 0xF8, i]));
        // Subtitle: BlockGroup with a ReferenceBlock.
        let mut group = elem(ids::BLOCK, &[0x82, t[0], t[1], 0x00, b'x']);
        group.extend(uint(ids::BLOCK_DURATION, 10));
        group.extend(elem(ids::REFERENCE_BLOCK, &[0xEC]));
        cluster.extend(elem(ids::BLOCK_GROUP, &group));
        // Video: SimpleBlock, key only on the first.
        let flags = if i == 0 { 0x80 } else { 0x00 };
        cluster.extend(elem(ids::SIMPLE_BLOCK, &[0x83, t[0], t[1], flags, i, i]));
    }
    let mut segment = elem(ids::INFO, &info);
    segment.extend(elem(ids::TRACKS, &tracks));
    segment.extend(elem(ids::CLUSTER, &cluster));
    out.extend(elem(ids::SEGMENT, &segment));
    out
}

#[test]
fn audio_and_subtitle_packets_read_as_key_frames_whatever_the_file_says() {
    let mut dmx = open(file_without_key_flags());
    let read = drain(&mut dmx);
    assert_eq!(read.len(), 30);
    for p in &read {
        let expect = p.stream_index != 2 || p.pts == Some(0);
        assert_eq!(p.flags.keyframe, expect, "stream {}", p.stream_index);
    }
}

#[test]
fn a_seek_lands_on_the_audio_block_at_the_target_without_key_flags() {
    // No Cues: the landing comes from walking Block heads, which must
    // take every audio Block as a key frame too.
    let mut dmx = open(file_without_key_flags());
    let landed = dmx.seek_to(0, 130).unwrap();
    assert_eq!(landed, 120);
    let first_audio = loop {
        let p = dmx.next_packet().unwrap();
        if p.stream_index == 0 {
            break p;
        }
    };
    assert_eq!(first_audio.pts, Some(120));
    assert!(first_audio.flags.keyframe);
    // The video track still lands on its one real key frame.
    let mut dmx = open(file_without_key_flags());
    assert_eq!(dmx.seek_to(2, 130).unwrap(), 0);
}
