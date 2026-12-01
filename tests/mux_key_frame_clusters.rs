//! Cluster layout around video key frames.
//!
//! WebM container guidelines, muxer section (whose SHOULDs a muxer is
//! told to treat as MUST): "Key frames SHOULD be placed at the beginning
//! of clusters", "Audio blocks that contain the video key frame's
//! timecode SHOULD be in the same cluster as the video key frame block",
//! "The Cues element SHOULD contain only video key frames". RFC 9559
//! §10.1 / §11.2: a Block's timestamp is a signed offset from its
//! Cluster's Timestamp.

use std::io::Cursor;
use std::sync::{Arc, Mutex};

use oxideav_core::{
    CodecId, CodecParameters, Demuxer, Error, Muxer, NullCodecResolver, Packet, Rational, ReadSeek,
    StreamInfo, TimeBase,
};
use oxideav_mkv::demux::{MkvDemuxer, open_typed};
use oxideav_mkv::ebml::{VINT_UNKNOWN_SIZE, read_element_header};
use oxideav_mkv::ids;
use oxideav_mkv::mux::{MkvMuxer, MkvTrackCodecTiming};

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

fn video(codec: &str) -> CodecParameters {
    let mut p = CodecParameters::video(CodecId::new(codec));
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

fn drain(dmx: &mut MkvDemuxer) -> Vec<Packet> {
    let mut out = Vec::new();
    loop {
        match dmx.next_packet() {
            Ok(p) => out.push(p),
            Err(Error::Eof) => return out,
            Err(e) => panic!("{e}"),
        }
    }
}

/// A Block as stored: (track number, absolute timestamp, key frame).
type Stored = (u8, i64, bool);

/// The Clusters of a file: (Segment Position, Timestamp, Blocks).
fn clusters(bytes: &[u8]) -> Vec<(u64, i64, Vec<Stored>)> {
    let mut cur = Cursor::new(bytes);
    let ebml = read_element_header(&mut cur).unwrap();
    cur.set_position(cur.position() + ebml.size);
    let seg = read_element_header(&mut cur).unwrap();
    assert_eq!(seg.id, ids::SEGMENT);
    let segment_body = cur.position();
    let mut out: Vec<(u64, i64, Vec<Stored>)> = Vec::new();
    while (cur.position() as usize) < bytes.len() {
        let at = cur.position();
        let e = read_element_header(&mut cur).unwrap();
        let body = cur.position() as usize;
        match e.id {
            ids::CLUSTER => out.push((at - segment_body, 0, Vec::new())),
            ids::TIMECODE if !out.is_empty() => {
                let mut v = 0i64;
                for b in &bytes[body..body + e.size as usize] {
                    v = v << 8 | *b as i64;
                }
                out.last_mut().unwrap().1 = v;
                cur.set_position(body as u64 + e.size);
            }
            ids::SIMPLE_BLOCK => {
                let b = &bytes[body..];
                let offset = i16::from_be_bytes([b[1], b[2]]) as i64;
                let c = out.last_mut().unwrap();
                c.2.push((b[0] & 0x7F, c.1 + offset, b[3] & 0x80 != 0));
                cur.set_position(body as u64 + e.size);
            }
            ids::BLOCK_GROUP => {
                let end = body as u64 + e.size;
                let (mut block, mut referenced) = (None, false);
                while cur.position() < end {
                    let c = read_element_header(&mut cur).unwrap();
                    let c_body = cur.position() as usize;
                    match c.id {
                        ids::BLOCK => {
                            let b = &bytes[c_body..];
                            block = Some((b[0] & 0x7F, i16::from_be_bytes([b[1], b[2]]) as i64));
                        }
                        ids::REFERENCE_BLOCK => referenced = true,
                        _ => {}
                    }
                    cur.set_position(c_body as u64 + c.size);
                }
                let (track, offset) = block.unwrap();
                let c = out.last_mut().unwrap();
                c.2.push((track, c.1 + offset, !referenced));
            }
            _ => {
                assert_ne!(e.size, VINT_UNKNOWN_SIZE);
                cur.set_position(body as u64 + e.size);
            }
        }
    }
    out
}

/// Ten seconds of 25 fps video with a key frame every two seconds and
/// 20 ms audio packets, interleaved by timestamp with the audio packet
/// ahead of the video frame of the same time. The audio track is
/// written 7 ms late (a `CodecDelay`), so that an audio Block straddles
/// every video key frame.
fn programme() -> (Vec<StreamInfo>, Vec<Packet>) {
    let streams = vec![stream(0, video("vp9")), stream(1, audio("opus"))];
    let mut packets = Vec::new();
    for i in 0..500i64 {
        packets.push(packet(1, i * 20, Some(20), false, vec![0xF8, i as u8, 1]));
        if i % 2 == 0 {
            let n = i / 2;
            packets.push(packet(0, n * 40, Some(40), n % 50 == 0, vec![n as u8; 120]));
        }
    }
    (streams, packets)
}

fn mux(
    webm: bool,
    streams: &[StreamInfo],
    packets: &[Packet],
    configure: impl FnOnce(&mut MkvMuxer),
) -> Vec<u8> {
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

fn delayed_audio(m: &mut MkvMuxer) {
    m.set_track_codec_timing(1, MkvTrackCodecTiming::new(Some(6_500_000), None))
        .unwrap();
}

#[test]
fn a_key_frame_after_dependent_frames_starts_a_cluster() {
    let (streams, packets) = programme();
    for (webm, live) in [(false, false), (true, false), (true, true)] {
        let bytes = mux(webm, &streams, &packets, |m| {
            delayed_audio(m);
            if live {
                m.with_live_streaming().unwrap();
            }
        });
        let clusters = clusters(&bytes);
        assert_eq!(clusters.len(), 5, "webm {webm} live {live}");
        for (n, (_, ts, blocks)) in clusters.iter().enumerate() {
            let key_ms = n as i64 * 2000;
            // The Cluster holds exactly one video key frame, with only
            // audio ahead of it.
            let keys: Vec<usize> = blocks
                .iter()
                .enumerate()
                .filter(|(_, b)| b.0 == 1 && b.2)
                .map(|(i, _)| i)
                .collect();
            assert_eq!(keys.len(), 1, "cluster {n}");
            let at = keys[0];
            assert_eq!(blocks[at].1, key_ms);
            assert!(blocks[..at].iter().all(|b| b.0 == 2), "cluster {n}");
            // What is ahead of it is the audio still sounding at the
            // key frame's timestamp (20 ms frames) and the audio packet
            // that arrived after that one, nothing older.
            assert!(at <= 2, "cluster {n}: {at} Blocks before the key frame");
            for b in &blocks[..at] {
                assert!(b.1 + 20 > key_ms, "cluster {n}: stale audio {b:?}");
            }
            // A live stream holds nothing back: the key frame is the
            // first Block of its Cluster.
            if live {
                if n > 0 {
                    assert_eq!(at, 0, "cluster {n}");
                    assert_eq!(*ts, key_ms);
                }
                continue;
            }
            // The audio Block that straddles the key frame is here, not
            // at the end of the Cluster before.
            if n > 0 {
                let (_, _, before) = &clusters[n - 1];
                assert!(
                    before.iter().all(|b| b.0 != 2 || b.1 + 20 <= key_ms),
                    "cluster {}: holds audio that sounds at {key_ms}",
                    n - 1
                );
                assert_eq!(blocks[0], (2, key_ms - 13, true));
                assert_eq!(*ts, key_ms - 13);
            }
        }
        // Nothing moved: the file reads back in the order written.
        let mut dmx = open(bytes);
        let read = drain(&mut dmx);
        assert_eq!(read.len(), packets.len());
        for (r, w) in read.iter().zip(&packets) {
            assert_eq!((r.stream_index, r.pts), (w.stream_index, w.pts));
            assert_eq!(r.data, w.data);
        }
    }
}

#[test]
fn the_cluster_limits_still_apply_between_key_frames() {
    let (streams, packets) = programme();
    let bytes = mux(false, &streams, &packets, |m| {
        m.with_cluster_limits(500, 1 << 20).unwrap();
    });
    let clusters = clusters(&bytes);
    // 2 s between key frames, a Cluster every 500 ms at most.
    assert!(clusters.len() >= 20, "{}", clusters.len());
    for (_, ts, blocks) in &clusters {
        assert!(blocks.iter().all(|b| b.1 - ts <= 500));
    }
    // Every key frame is still the first video Block of its Cluster.
    for (_, _, blocks) in &clusters {
        let video: Vec<&Stored> = blocks.iter().filter(|b| b.0 == 1).collect();
        assert!(video.iter().skip(1).all(|b| !b.2));
    }
}

#[test]
fn switching_key_frame_clusters_off_leaves_the_limits_alone_in_charge() {
    let (streams, packets) = programme();
    let bytes = mux(false, &streams, &packets, |m| {
        assert!(m.key_frame_clusters());
        m.with_key_frame_clusters(false).unwrap();
        assert!(!m.key_frame_clusters());
    });
    // The default five-second budget: two Clusters for ten seconds.
    assert_eq!(clusters(&bytes).len(), 2);
    let mut m = MkvMuxer::new_matroska(Box::new(Sink::default()), &streams).unwrap();
    m.write_header().unwrap();
    assert!(m.with_key_frame_clusters(true).is_err());
}

#[test]
fn a_track_of_key_frames_only_does_not_get_a_cluster_per_frame() {
    let streams = [stream(0, video("ffv1")), stream(1, audio("flac"))];
    let mut packets = Vec::new();
    for i in 0..100i64 {
        packets.push(packet(1, i * 40, Some(40), true, vec![1; 50]));
        packets.push(packet(0, i * 40, Some(40), true, vec![2; 300]));
    }
    let bytes = mux(false, &streams, &packets, |_| {});
    assert_eq!(clusters(&bytes).len(), 1);
}

#[test]
fn a_webm_index_lists_video_key_frames_only() {
    let (streams, packets) = programme();
    let bytes = mux(true, &streams, &packets, delayed_audio);
    let clusters_at: Vec<u64> = clusters(&bytes).iter().map(|c| c.0).collect();
    let mut dmx = open(bytes);
    let cues: Vec<(u64, Vec<(u64, u64)>)> = dmx
        .cue_points()
        .iter()
        .map(|c| {
            (
                c.time,
                c.track_positions
                    .iter()
                    .map(|p| (p.track, p.cluster_position.unwrap()))
                    .collect(),
            )
        })
        .collect();
    assert_eq!(cues.len(), 5);
    for (n, (time, positions)) in cues.iter().enumerate() {
        assert_eq!(*time, n as u64 * 2000);
        assert_eq!(positions, &vec![(1, clusters_at[n])]);
    }
    // The audio track, which the index does not list, is still sought:
    // to the audio Block at the target.
    assert_eq!(dmx.seek_to(1, 5000).unwrap(), 5000);
    let p = loop {
        let p = dmx.next_packet().unwrap();
        if p.stream_index == 1 {
            break p;
        }
    };
    assert_eq!(p.pts, Some(5000));
}

#[test]
fn a_matroska_index_keeps_audio_every_half_second() {
    let (streams, packets) = programme();
    let bytes = mux(false, &streams, &packets, |_| {});
    let dmx = open(bytes);
    let audio: Vec<u64> = dmx
        .cue_points()
        .iter()
        .filter(|c| c.track_positions.iter().any(|p| p.track == 2))
        .map(|c| c.time)
        .collect();
    assert!(audio.len() >= 19, "{audio:?}");
    assert!(audio.windows(2).all(|w| w[1] - w[0] >= 500));
    // WebM without a video track: the audio is all there is to index.
    let bytes = mux(true, &streams[1..], &audio_only(&packets), |_| {});
    assert!(open(bytes).cue_points().len() >= 19);
}

fn audio_only(packets: &[Packet]) -> Vec<Packet> {
    packets
        .iter()
        .filter(|p| p.stream_index == 1)
        .map(|p| {
            let mut p = p.clone();
            p.stream_index = 0;
            p
        })
        .collect()
}

#[test]
fn reordered_frames_stay_in_their_cluster_with_negative_offsets() {
    // Decode order of a stream with two reordered frames between each
    // pair of anchors: timestamps go back by up to 80 ms.
    let streams = [stream(0, video("h264"))];
    let order = [0i64, 3, 1, 2, 6, 4, 5, 9, 7, 8, 12, 10, 11];
    let packets: Vec<Packet> = order
        .iter()
        .map(|n| packet(0, 1000 + n * 40, Some(40), *n == 0, vec![*n as u8; 60]))
        .collect();
    // The first packet written is not the earliest one either.
    let mut packets = packets;
    packets.swap(0, 2);
    packets[0].flags.keyframe = true;
    packets[2].flags.keyframe = false;
    let bytes = mux(false, &streams, &packets, |_| {});
    let clusters = clusters(&bytes);
    assert_eq!(clusters.len(), 1);
    assert_eq!(clusters[0].1, 1040);
    assert!(clusters[0].2.iter().any(|b| b.1 < clusters[0].1));
    let mut dmx = open(bytes);
    let read = drain(&mut dmx);
    let got: Vec<i64> = read.iter().map(|p| p.pts.unwrap()).collect();
    let want: Vec<i64> = packets.iter().map(|p| p.pts.unwrap()).collect();
    assert_eq!(got, want);
}

#[test]
fn held_audio_keeps_the_timestamps_the_muxer_counts_for_it() {
    // No packet states a timestamp: each track's clock runs on the
    // durations, also for the audio packets that wait for the next
    // video frame before they are written.
    let (streams, packets) = programme();
    let unstamped: Vec<Packet> = packets
        .iter()
        .map(|p| {
            let mut p = p.clone();
            p.pts = None;
            p
        })
        .collect();
    let bytes = mux(true, &streams, &unstamped, |_| {});
    assert_eq!(clusters(&bytes).len(), 5);
    let mut dmx = open(bytes);
    let read = drain(&mut dmx);
    assert_eq!(read.len(), packets.len());
    for (r, w) in read.iter().zip(&packets) {
        assert_eq!((r.stream_index, r.pts), (w.stream_index, w.pts));
    }
}

#[test]
fn audio_after_the_last_video_frame_is_all_written() {
    let (streams, mut packets) = programme();
    // The video track ends after one second; the audio goes on.
    packets.retain(|p| p.stream_index == 1 || p.pts.unwrap() < 1000);
    for live in [false, true] {
        let bytes = mux(false, &streams, &packets, |m| {
            if live {
                m.with_live_streaming().unwrap();
            }
        });
        let mut dmx = open(bytes);
        let read = drain(&mut dmx);
        assert_eq!(read.len(), packets.len());
        for (r, w) in read.iter().zip(&packets) {
            assert_eq!((r.stream_index, r.pts), (w.stream_index, w.pts));
        }
    }
}

#[test]
fn a_stated_frame_rate_becomes_the_default_duration() {
    let mut params = video("vp9");
    params.frame_rate = Some(Rational::new(30_000, 1001));
    let streams = [stream(0, params), stream(1, video("vp8"))];
    let packets = [
        packet(0, 0, None, true, vec![1; 20]),
        packet(1, 0, None, true, vec![2; 20]),
    ];
    let bytes = mux(true, &streams, &packets, |_| {});
    let dmx = open(bytes);
    assert_eq!(
        dmx.track_timing(0).unwrap().default_duration(),
        Some(33_366_667)
    );
    assert_eq!(dmx.track_timing(1).unwrap().default_duration(), None);
    let rate = dmx.streams()[0].params.frame_rate.unwrap();
    assert!((rate.num as f64 / rate.den as f64 - 29.97).abs() < 0.001);
}

#[test]
fn the_index_is_in_time_order_when_the_key_frames_were_not_written_so() {
    // Two video tracks, the second written half a second behind the
    // first: the records are collected out of order and stored sorted
    // (RFC 9559 §22.1: "CuePoint elements SHOULD be numerically sorted
    // in storage order by the value of the CueTime element"), the
    // entries of one timestamp under one CuePoint.
    let streams = [stream(0, video("vp9")), stream(1, video("vp8"))];
    let mut packets = Vec::new();
    for n in 0..20i64 {
        packets.push(packet(0, 1000 + n * 500, Some(500), true, vec![1; 30]));
        packets.push(packet(1, n * 500, Some(500), true, vec![2; 30]));
    }
    let bytes = mux(false, &streams, &packets, |_| {});
    let dmx = open(bytes);
    let times: Vec<u64> = dmx.cue_points().iter().map(|c| c.time).collect();
    assert_eq!(times, (0..22).map(|n| n * 500).collect::<Vec<u64>>());
    for c in dmx.cue_points() {
        let tracks: Vec<u64> = c.track_positions.iter().map(|p| p.track).collect();
        let want: Vec<u64> = match c.time {
            0 | 500 => vec![2],
            10_000 | 10_500 => vec![1],
            _ => vec![1, 2],
        };
        assert_eq!(tracks, want, "CuePoint {}", c.time);
    }
}

#[test]
fn a_long_run_of_unstamped_audio_keeps_its_clock() {
    // More audio packets between two video frames than the muxer holds
    // back, none with a timestamp: the oldest are written while newer
    // ones are still being counted.
    let streams = [stream(0, video("vp9")), stream(1, audio("opus"))];
    let mut packets = vec![packet(0, 0, Some(40), true, vec![1; 40])];
    for i in 0..300 {
        let mut p = packet(1, 0, Some(20), false, vec![0xF8, i as u8]);
        p.pts = None;
        packets.push(p);
    }
    packets.push(packet(0, 6000, Some(40), false, vec![2; 40]));
    let bytes = mux(false, &streams, &packets, |_| {});
    let mut dmx = open(bytes);
    let audio: Vec<i64> = drain(&mut dmx)
        .iter()
        .filter(|p| p.stream_index == 1)
        .map(|p| p.pts.unwrap())
        .collect();
    assert_eq!(audio, (0..300).map(|i| i * 20).collect::<Vec<i64>>());
}
