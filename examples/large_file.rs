//! Dev helper: time this crate on a large synthetic file
//! (`cargo run --release --example large_file <phase> <path> <shape> <GiB>`).
//!
//! Phases: `mux` (write the file), `open` (open it `[times]`, 20 by default), `demux`
//! (read every packet), `seek` (2000 seeks, each followed by one
//! packet). Shapes: `audio` — one audio track, a 120-byte packet every
//! 20 ms, none flagged as a key frame; `av` — 30 fps video (24 KiB
//! frames, a key frame every 2 s) interleaved with that audio track.
//! Run each phase under `/usr/bin/time -l` for its peak memory.

use std::time::Instant;

use oxideav_core::{
    CodecId, CodecParameters, Demuxer, Error, Muxer, NullCodecResolver, Packet, ReadSeek,
    StreamInfo, TimeBase,
};
use oxideav_mkv::demux::open_typed;
use oxideav_mkv::mux::MkvMuxer;

const TB: TimeBase = TimeBase::new(1, 1000);
const AUDIO_BYTES: usize = 120;
const VIDEO_BYTES: usize = 24 * 1024;

fn streams(shape: &str) -> Vec<StreamInfo> {
    let mut audio = CodecParameters::audio(CodecId::new("opus"));
    audio.sample_rate = Some(48_000);
    audio.channels = Some(2);
    let mut video = CodecParameters::video(CodecId::new("vp9"));
    video.width = Some(1280);
    video.height = Some(720);
    let mut out = Vec::new();
    if shape == "av" {
        out.push(video);
    }
    out.push(audio);
    out.into_iter()
        .enumerate()
        .map(|(i, params)| StreamInfo {
            index: i as u32,
            time_base: TB,
            duration: None,
            start_time: Some(0),
            params,
        })
        .collect()
}

fn mux(path: &str, shape: &str, bytes: u64) -> Result<(), Box<dyn std::error::Error>> {
    let streams = streams(shape);
    let audio_index = streams.len() as u32 - 1;
    let mut mux = MkvMuxer::new_matroska(Box::new(std::fs::File::create(path)?), &streams)?;
    mux.write_header()?;
    // An Opus TOC octet for one 20 ms frame, then filler.
    let mut audio = vec![0x5Au8; AUDIO_BYTES];
    audio[0] = 0xF8;
    let video = vec![0xA5u8; VIDEO_BYTES];
    let (mut written, mut packets, mut ms) = (0u64, 0u64, 0i64);
    let start = Instant::now();
    while written < bytes {
        // One 100 ms round: five audio packets, three video frames.
        for step in 0..5i64 {
            let t = ms + step * 20;
            let mut p = Packet::new(audio_index, TB, audio.clone());
            p.pts = Some(t);
            p.duration = Some(20);
            mux.write_packet(&p)?;
            written += AUDIO_BYTES as u64;
            packets += 1;
            if shape == "av" && step % 2 == 0 {
                let frame = (ms / 100) * 3 + step / 2;
                let mut p = Packet::new(0, TB, video.clone());
                p.pts = Some(ms + step / 2 * 33);
                p.duration = Some(33);
                p.flags.keyframe = frame % 60 == 0;
                mux.write_packet(&p)?;
                written += VIDEO_BYTES as u64;
                packets += 1;
            }
        }
        ms += 100;
    }
    mux.write_trailer()?;
    drop(mux);
    let t = start.elapsed();
    let size = std::fs::metadata(path)?.len();
    println!(
        "mux {shape}: {packets} packets, {:.1} MiB, {:.0} s of media in {:.2} s — {:.0} MiB/s, {:.2} M packets/s",
        size as f64 / 1048576.0,
        ms as f64 / 1000.0,
        t.as_secs_f64(),
        size as f64 / 1048576.0 / t.as_secs_f64(),
        packets as f64 / 1e6 / t.as_secs_f64(),
    );
    Ok(())
}

fn open(path: &str) -> Result<oxideav_mkv::demux::MkvDemuxer, Box<dyn std::error::Error>> {
    let reader: Box<dyn ReadSeek> = Box::new(std::fs::File::open(path)?);
    Ok(open_typed(reader, &NullCodecResolver)?)
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [phase, path, rest @ ..] = args.as_slice() else {
        return Err("usage: large_file <mux|open|demux|seek> <path> [audio|av] [GiB]".into());
    };
    match phase.as_str() {
        "mux" => {
            let shape = rest.first().map(String::as_str).unwrap_or("audio");
            let gib: f64 = rest.get(1).map(|s| s.parse()).transpose()?.unwrap_or(1.0);
            mux(path, shape, (gib * 1073741824.0) as u64)?;
        }
        "open" => {
            let times: u32 = rest.first().map(|s| s.parse()).transpose()?.unwrap_or(20);
            let start = Instant::now();
            let mut cues = 0;
            for _ in 0..times {
                cues = open(path)?.cue_points().len();
            }
            println!(
                "open: {:.3} ms each ({times} times), {cues} CuePoints",
                start.elapsed().as_secs_f64() * 1000.0 / times as f64
            );
        }
        "demux" => {
            let mut dmx = open(path)?;
            let start = Instant::now();
            let (mut packets, mut bytes, mut keys) = (0u64, 0u64, 0u64);
            loop {
                match dmx.next_packet() {
                    Ok(p) => {
                        packets += 1;
                        bytes += p.data.len() as u64;
                        keys += u64::from(p.flags.keyframe);
                    }
                    Err(Error::Eof) => break,
                    Err(e) => return Err(e.into()),
                }
            }
            let t = start.elapsed().as_secs_f64();
            println!(
                "demux: {packets} packets ({keys} key), {:.1} MiB in {t:.2} s — {:.0} MiB/s, {:.2} M packets/s",
                bytes as f64 / 1048576.0,
                bytes as f64 / 1048576.0 / t,
                packets as f64 / 1e6 / t,
            );
        }
        "seek" => {
            let mut dmx = open(path)?;
            let duration_ms = dmx.duration_micros().unwrap_or(0) / 1000;
            let n = dmx.streams().len() as u32;
            let mut x = 0x9E37_79B9_7F4A_7C15u64;
            let start = Instant::now();
            for i in 0..2000u32 {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                let target = (x % duration_ms.max(1) as u64) as i64;
                dmx.seek_to(i % n, target)?;
                dmx.next_packet()?;
            }
            println!(
                "seek: {:.1} µs per seek + packet over {:.0} s",
                start.elapsed().as_secs_f64() * 1e6 / 2000.0,
                duration_ms as f64 / 1000.0
            );
        }
        _ => return Err("unknown phase".into()),
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("large_file: {e}");
        std::process::exit(1);
    }
}
