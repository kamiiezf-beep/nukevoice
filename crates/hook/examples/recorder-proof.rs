//! Prove the recorder without Discord.
//!
//! Starts a capture, pushes a 440 Hz tone through the same `recorder::push`
//! entry point the audio thread calls, stops it, and then re-reads the file
//! that landed on disk. Everything the shipped path does is exercised except
//! the one instruction that decides *which* buffer is pushed.
//!
//! Run it with `cargo run --release --example recorder-proof`.
//!
//! The check is deliberately paranoid. A WAV that plays but whose sizes are
//! wrong is a file some players silently truncate, and the failure looks like
//! "the recorder dropped audio" rather than "the header was not patched".

use std::io::Read;
use std::path::Path;
use std::time::Duration;

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn main() {
    // The recorder is process-wide, so a leftover recording from an earlier run
    // would be reused. There is never one in a fresh process, but the check is
    // cheap and it makes the proof honest.
    let _ = nukevoice_hook::recorder::stop();

    let rate = 48_000u32;
    let channels = 2u16;
    let path = nukevoice_hook::recorder::start(rate, channels).expect("start");
    println!("recording → {}", path.display());

    // One second of a 440 Hz tone, pushed in 20 ms frames exactly as the encoder
    // hook does it: interleaved, whole frames, no partial writes.
    let frame_samples = 960usize * channels as usize;
    let frames = 50usize;
    let mut frame = vec![0i16; frame_samples];
    for index in 0..frames {
        for sample in 0..frame_samples {
            let n = index * frame_samples + sample;
            let t = n as f64 / (rate as f64 * channels as f64);
            let value = (t * 440.0 * std::f64::consts::TAU).sin() * 12_000.0;
            frame[sample] = value as i16;
        }
        nukevoice_hook::recorder::push(&frame);
        // Twenty milliseconds is one frame at this rate; sleeping here keeps the
        // ring from being asked to hold a second of audio in one burst, which is
        // the shape the real audio thread has.
        std::thread::sleep(Duration::from_millis(20));
    }

    println!("during → {}", nukevoice_hook::recorder::describe());
    let path = nukevoice_hook::recorder::stop().expect("stop");
    println!("after  → {}", nukevoice_hook::recorder::describe());

    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .expect("read back");

    let mut failures: Vec<String> = Vec::new();
    let mut check = |ok: bool, message: String| {
        if ok {
            println!("  ok    {message}");
        } else {
            println!("  FAIL  {message}");
            failures.push(message);
        }
    };

    check(bytes.len() >= 44, format!("{} byte file", bytes.len()));
    check(&bytes[0..4] == b"RIFF", "RIFF".into());
    check(&bytes[8..12] == b"WAVE", "WAVE".into());
    check(&bytes[12..16] == b"fmt ", "fmt chunk".into());
    check(u16_at(&bytes, 20) == 1, "PCM format 1".into());
    check(u16_at(&bytes, 22) == channels, format!("{channels} channels"));
    check(u32_at(&bytes, 24) == rate, format!("{rate} Hz"));
    check(
        u32_at(&bytes, 28) == rate * channels as u32 * 2,
        "byte rate".into(),
    );
    check(
        u16_at(&bytes, 32) == channels * 2,
        "block align".into(),
    );
    check(u16_at(&bytes, 34) == 16, "16 bits per sample".into());
    check(&bytes[36..40] == b"data", "data chunk".into());

    let data = u32_at(&bytes, 40);
    check(
        bytes.len() as u32 - 44 == data,
        format!("data size {data} matches the payload"),
    );
    check(
        u32_at(&bytes, 4) == 36 + data,
        format!("RIFF size {} consistent", u32_at(&bytes, 4)),
    );
    check(data % (channels as u32 * 2) == 0, "whole frames only".into());

    // Peak of the payload. A file that is all zeros passes every header check
    // and contains no audio, which is the failure the header checks cannot see.
    let peak = bytes[44..]
        .chunks_exact(2)
        .map(|pair| i16::from_le_bytes([pair[0], pair[1]]).unsigned_abs())
        .max()
        .unwrap_or(0);
    check(
        peak > 11_000 && peak <= 12_000,
        format!("peak amplitude {peak} is the tone that went in"),
    );

    let expected = (frames * frame_samples) as u32 * 2;
    check(
        data == expected,
        format!("{data} bytes written for {expected} pushed"),
    );
    check(
        nukevoice_hook::recorder::dropped() == 0,
        format!("{} samples dropped", nukevoice_hook::recorder::dropped()),
    );

    println!();
    if failures.is_empty() {
        println!("PASS - {}", Path::new(&path).display());
        // Leave the file: it is the evidence, and the directory is the normal
        // place for it.
    } else {
        println!("FAIL - {} check(s) did not hold", failures.len());
        std::process::exit(1);
    }
}
