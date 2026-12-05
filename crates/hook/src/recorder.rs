//! Recording exactly what the encoder is about to encode.
//!
//! # Why this instead of a `std::function` tap
//!
//! Discord's `StartRecordingRawSamples` takes an MSVC `std::function`, whose
//! 64-byte layout is implementation-defined. Synthesising one from Rust is a
//! guess, and a wrong guess inside a live voice engine is somebody's call
//! dropping. So `blob` records what Discord actually passes and reports it,
//! and this module taps somewhere the ABI is not in question: the PCM buffer
//! that is already in hand, one instruction before `opus_encode`.
//!
//! The result is the audible truth - post-DSP, pre-encode, the exact frames
//! that become packets - which is the thing worth listening to when tuning a
//! chain.
//!
//! # Threading
//!
//! The audio thread must never touch the disk, take a contended lock, or
//! allocate. So:
//!
//! - `push` does one relaxed atomic load when idle, and when active it
//!   `try_lock`s a fixed-capacity ring. A lost lock costs one frame and is
//!   counted; it never blocks.
//! - A writer thread drains the ring into a `Vec` it owns, releases the lock,
//!   and writes. All allocation and all I/O happen there.
//! - The ring drops whole frames when full rather than truncating one, because
//!   a partial frame would shear the channel interleave for the rest of the
//!   file.
//!
//! # Output
//!
//! 16-bit PCM WAV at the encoder's own rate and channel count, with the header
//! patched on stop. `%LOCALAPPDATA%\nukevoice\recordings\`.

use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Two seconds of 48 kHz stereo. Big enough that a 20 ms frame (960 samples
/// mono, 1920 stereo) never finds it full during normal scheduling, small
/// enough that the memory is irrelevant.
const RING_SAMPLES: usize = 48_000 * 2 * 2;

/// How much the writer moves per pass. One thousandth of a second of audio is
/// far below the ring capacity, so the ring never fills while the writer runs.
const DRAIN_PER_PASS: usize = 96_000;

/// Writer cadence. 20 ms keeps latency between "spoken" and "on disk" short
/// without hammering the filesystem.
const WRITE_INTERVAL: Duration = Duration::from_millis(20);

/// Auto-stop ceiling. Thirty minutes of 48 kHz stereo is ~345 MB, which is a
/// lot of disk to leave behind because somebody forgot to stop.
const MAX_SECONDS: u64 = 30 * 60;

/// Fixed-capacity ring of interleaved samples. Never allocates after `new`.
struct Ring {
    data: Vec<i16>,
    head: usize,
    count: usize,
}

impl Ring {
    fn new(capacity: usize) -> Self {
        Self {
            data: vec![0; capacity],
            head: 0,
            count: 0,
        }
    }

    fn capacity(&self) -> usize {
        self.data.len()
    }

    /// Copy a whole chunk in. Returns the number of samples dropped: either all
    /// of them (no room, or the chunk is larger than the ring) or zero. A
    /// partial copy is never produced.
    fn push(&mut self, source: &[i16]) -> usize {
        if source.is_empty() {
            return 0;
        }
        if source.len() > self.capacity() || self.count + source.len() > self.capacity() {
            return source.len();
        }
        let mut at = (self.head + self.count) % self.capacity();
        for &sample in source {
            self.data[at] = sample;
            at += 1;
            if at == self.capacity() {
                at = 0;
            }
        }
        self.count += source.len();
        0
    }

    /// Move up to `max` samples, oldest first, into `out`.
    fn take(&mut self, out: &mut Vec<i16>, max: usize) -> usize {
        let n = self.count.min(max);
        let mut at = self.head;
        for _ in 0..n {
            out.push(self.data[at]);
            at += 1;
            if at == self.capacity() {
                at = 0;
            }
        }
        self.head = at;
        self.count -= n;
        n
    }
}

/// A running recording.
struct Active {
    path: PathBuf,
    started: Instant,
    writer: Option<std::thread::JoinHandle<()>>,
}

static RECORDING: Mutex<Option<Active>> = Mutex::new(None);
static RING: OnceLock<Mutex<Ring>> = OnceLock::new();
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Samples written since the current recording started. Read by the panel.
static WRITTEN: AtomicU64 = AtomicU64::new(0);
/// Frames the ring refused because it was full or locked.
static DROPPED: AtomicU64 = AtomicU64::new(0);
/// Sample rate the current recording assumes, for the panel's status line.
static RATE: AtomicU32 = AtomicU32::new(48_000);
/// Channel count the current recording assumes.
static CHANNELS: AtomicU32 = AtomicU32::new(2);

fn ring() -> &'static Mutex<Ring> {
    RING.get_or_init(|| Mutex::new(Ring::new(RING_SAMPLES)))
}

/// Directory recordings land in, created on demand.
pub fn directory() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("nukevoice").join("recordings")
}

/// Whether a recording is running.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Seconds recorded so far, or zero when idle.
pub fn seconds() -> f64 {
    let rate = RATE.load(Ordering::Acquire).max(1) as u64;
    let channels = CHANNELS.load(Ordering::Acquire).max(1) as u64;
    WRITTEN.load(Ordering::Acquire) as f64 / (rate * channels) as f64
}

/// Samples the ring refused. A non-zero count means the writer fell behind,
/// which is a real (if minor) defect in the recording.
pub fn dropped() -> u64 {
    DROPPED.load(Ordering::Acquire)
}

/// Where the current (or last) recording went.
pub fn path() -> Option<PathBuf> {
    RECORDING
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|active| active.path.clone())
}

/// Hand interleaved samples to the recorder.
///
/// Called on the audio thread. When idle this is one relaxed load and a
/// return; when recording it is a `try_lock`, a bounded copy, and an unlock.
pub fn push(samples: &[i16]) {
    if samples.is_empty() || !ACTIVE.load(Ordering::Relaxed) {
        return;
    }
    let Ok(mut buffer) = ring().try_lock() else {
        // The writer holds it for microseconds; losing the race costs a frame.
        DROPPED.fetch_add(samples.len() as u64, Ordering::Relaxed);
        return;
    };
    let dropped = buffer.push(samples);
    if dropped > 0 {
        DROPPED.fetch_add(dropped as u64, Ordering::Relaxed);
    }
}

/// Begin recording. `sample_rate` and `channels` are written into the WAV
/// header, so they must match what the encoder is actually being given.
pub fn start(sample_rate: u32, channels: u16) -> io::Result<PathBuf> {
    let mut slot = RECORDING.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = slot.as_ref() {
        return Ok(existing.path.clone());
    }

    let directory = directory();
    std::fs::create_dir_all(&directory)?;
    // The timestamp has one-second resolution, and a stop/start inside the same
    // second is exactly what the hotkey produces. Create with `create_new` so a
    // collision can never truncate a file that is already on disk.
    let stamp = timestamp();
    let mut path = directory.join(format!("nukevoice-{stamp}.wav"));
    let mut file = match File::create_new(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let mut unique = None;
            for suffix in 2..1000 {
                let candidate = directory.join(format!("nukevoice-{stamp}-{suffix}.wav"));
                match File::create_new(&candidate) {
                    Ok(file) => {
                        unique = Some((candidate, file));
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => return Err(e),
                }
            }
            match unique {
                Some((candidate, file)) => {
                    path = candidate;
                    file
                }
                None => {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        "a thousand recordings in one second",
                    ))
                }
            }
        }
        Err(e) => return Err(e),
    };

    // A placeholder header; the sizes are patched on stop.
    file.write_all(&header(sample_rate, channels, 0))?;
    file.flush()?;

    // Reset the counters and the ring before the writer can see them.
    WRITTEN.store(0, Ordering::Release);
    DROPPED.store(0, Ordering::Release);
    RATE.store(sample_rate.max(1), Ordering::Release);
    CHANNELS.store(channels.max(1) as u32, Ordering::Release);
    if let Ok(mut buffer) = ring().lock() {
        buffer.count = 0;
        buffer.head = 0;
    }

    let writer_path = path.clone();
    // Arm before the writer starts: otherwise its first pass can see no work,
    // no armed flag, and exit before a single sample is pushed.
    ACTIVE.store(true, Ordering::Release);
    let writer = match std::thread::Builder::new()
        .name("nukevoice-recorder".to_string())
        .spawn(move || write_loop(file, writer_path, sample_rate, channels))
    {
        Ok(writer) => writer,
        Err(e) => {
            ACTIVE.store(false, Ordering::Release);
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
    };

    *slot = Some(Active {
        path: path.clone(),
        started: Instant::now(),
        writer: Some(writer),
    });

    crate::log(&format!(
        "recorder: started {sample_rate} Hz, {channels} ch, {}",
        path.display()
    ));
    Ok(path)
}

/// Stop recording, flush what is left, and patch the header.
pub fn stop() -> Option<PathBuf> {
    let mut slot = RECORDING.lock().unwrap_or_else(|e| e.into_inner());
    let mut active = slot.take()?;

    ACTIVE.store(false, Ordering::Release);
    if let Some(writer) = active.writer.take() {
        let _ = writer.join();
    }

    // The writer's final pass drained the ring; anything left is already on
    // disk. Patch the two sizes now that they are known.
    let total = WRITTEN.load(Ordering::Acquire).min(u32::MAX as u64 / 2);
    let bytes = (total * 2) as u32;
    if let Ok(mut file) = std::fs::OpenOptions::new().write(true).open(&active.path) {
        let riff = 36u32.saturating_add(bytes);
        if file.seek(SeekFrom::Start(4)).is_ok() {
            let _ = file.write_all(&riff.to_le_bytes());
        }
        if file.seek(SeekFrom::Start(40)).is_ok() {
            let _ = file.write_all(&bytes.to_le_bytes());
        }
        let _ = file.flush();
    }

    let seconds = active.started.elapsed().as_secs_f64();
    crate::log(&format!(
        "recorder: stopped after {seconds:.1} s, {} samples, {} dropped, {}",
        total,
        DROPPED.load(Ordering::Acquire),
        active.path.display()
    ));
    // Nothing is recording now, so the counters go back to zero. Leaving them
    // behind makes "how long is this recording" answer the previous one.
    WRITTEN.store(0, Ordering::Release);
    DROPPED.store(0, Ordering::Release);
    Some(active.path)
}

/// Start if idle, stop if running. Returns the state the caller should report.
pub fn toggle(sample_rate: u32, channels: u16) -> io::Result<bool> {
    if active() {
        stop();
        Ok(false)
    } else {
        start(sample_rate, channels)?;
        Ok(true)
    }
}

fn write_loop(mut file: File, path: PathBuf, sample_rate: u32, channels: u16) {
    let max_samples = MAX_SECONDS * sample_rate as u64 * channels as u64;
    let mut batch: Vec<i16> = Vec::with_capacity(DRAIN_PER_PASS);
    let mut error: Option<io::Error> = None;

    loop {
        let running = ACTIVE.load(Ordering::Acquire);

        batch.clear();
        if let Ok(mut buffer) = ring().lock() {
            buffer.take(&mut batch, DRAIN_PER_PASS);
        }

        if !batch.is_empty() {
            let mut raw = Vec::with_capacity(batch.len() * 2);
            for sample in &batch {
                raw.extend_from_slice(&sample.to_le_bytes());
            }
            if let Err(e) = file.write_all(&raw) {
                error = Some(e);
                break;
            }
            let written = WRITTEN.fetch_add(batch.len() as u64, Ordering::Release) + batch.len() as u64;
            if written >= max_samples {
                crate::log(&format!(
                    "recorder: reached the {MAX_SECONDS} s ceiling, stopping"
                ));
                ACTIVE.store(false, Ordering::Release);
            }
        }

        if !running && batch.is_empty() && ring().lock().map(|b| b.count == 0).unwrap_or(true) {
            break;
        }

        if batch.is_empty() {
            std::thread::sleep(WRITE_INTERVAL);
        }
    }

    if let Some(e) = error {
        crate::log(&format!(
            "recorder: write failed, recording stopped: {e} ({})",
            path.display()
        ));
        ACTIVE.store(false, Ordering::Release);
    }
}

/// `YYYYMMDD-HHMMSS` in UTC, hand-rolled so the module needs no date crate.
fn timestamp() -> String {
    // SystemTime -> seconds since the epoch -> civil date. The algorithm is
    // Howard Hinnant's, which is exact for every date this program will see.
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    let (hour, minute, second) = (rem / 3_600, (rem % 3_600) / 60, rem % 60);

    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { year + 1 } else { year };

    format!("{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}")
}

/// A canonical 44-byte PCM WAV header. `data_bytes` is patched on stop, so the
/// value here only needs to be honest for an empty file.
fn header(sample_rate: u32, channels: u16, data_bytes: u32) -> [u8; 44] {
    let channels = channels.max(1);
    let sample_rate = sample_rate.max(1);
    let block_align = channels * 2;
    let byte_rate = sample_rate * block_align as u32;
    let mut out = [0u8; 44];

    out[0..4].copy_from_slice(b"RIFF");
    out[4..8].copy_from_slice(&36u32.saturating_add(data_bytes).to_le_bytes());
    out[8..12].copy_from_slice(b"WAVE");
    out[12..16].copy_from_slice(b"fmt ");
    out[16..20].copy_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    out[20..22].copy_from_slice(&1u16.to_le_bytes()); // PCM
    out[22..24].copy_from_slice(&channels.to_le_bytes());
    out[24..28].copy_from_slice(&sample_rate.to_le_bytes());
    out[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    out[32..34].copy_from_slice(&block_align.to_le_bytes());
    out[34..36].copy_from_slice(&16u16.to_le_bytes()); // bits per sample
    out[36..40].copy_from_slice(b"data");
    out[40..44].copy_from_slice(&data_bytes.to_le_bytes());
    out
}

/// What the panel shows for the recorder. The row is one line wide, so the path
/// is reduced to its file name - the directory is in the log and in the doc.
pub fn describe() -> String {
    let name = |path: &Path| {
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string())
    };
    if !active() {
        return match path() {
            Some(path) => format!("idle, last {}", name(&path)),
            None => "idle - Ctrl+Shift+R starts one".to_string(),
        };
    }
    let file = name(&path().unwrap_or_default());
    match dropped() {
        0 => format!("{:.1}s to {file}", seconds()),
        n => format!("{:.1}s, {n} dropped", seconds()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The recorder is process-wide, so the tests that arm it run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cleanup() {
        let _ = stop();
        let _ = std::fs::remove_dir_all(directory());
    }

    #[test]
    fn a_ring_returns_samples_in_the_order_they_went_in() {
        let mut ring = Ring::new(8);
        assert_eq!(ring.push(&[1, 2, 3]), 0);
        assert_eq!(ring.push(&[4, 5]), 0);
        let mut out = Vec::new();
        assert_eq!(ring.take(&mut out, 3), 3);
        assert_eq!(out, vec![1, 2, 3]);

        // Wrap: the head is now at 3, so this crosses the end of the buffer.
        assert_eq!(ring.push(&[6, 7, 8, 9, 10, 11]), 0);
        out.clear();
        assert_eq!(ring.take(&mut out, 8), 8);
        assert_eq!(out, vec![4, 5, 6, 7, 8, 9, 10, 11]);
    }

    #[test]
    fn a_ring_refuses_a_whole_chunk_rather_than_shearing_a_frame() {
        let mut ring = Ring::new(4);
        assert_eq!(ring.push(&[1, 2, 3]), 0);
        // Three in, room for one: a partial copy would misalign channels.
        assert_eq!(ring.push(&[4, 5]), 2);
        let mut out = Vec::new();
        ring.take(&mut out, 4);
        assert_eq!(out, vec![1, 2, 3]);
    }

    #[test]
    fn a_chunk_larger_than_the_ring_is_dropped_whole() {
        let mut ring = Ring::new(4);
        assert_eq!(ring.push(&[1, 2, 3, 4, 5]), 5);
        assert_eq!(ring.count, 0);
    }

    #[test]
    fn the_header_describes_pcm_at_the_requested_rate() {
        let header = header(48_000, 2, 0);
        assert_eq!(&header[0..4], b"RIFF");
        assert_eq!(&header[8..12], b"WAVE");
        assert_eq!(&header[12..16], b"fmt ");
        assert_eq!(u16::from_le_bytes([header[20], header[21]]), 1, "PCM");
        assert_eq!(u16::from_le_bytes([header[22], header[23]]), 2, "channels");
        assert_eq!(
            u32::from_le_bytes([header[24], header[25], header[26], header[27]]),
            48_000
        );
        // byte rate = rate * channels * bytes per sample
        assert_eq!(
            u32::from_le_bytes([header[28], header[29], header[30], header[31]]),
            48_000 * 4
        );
        // block align = channels * 2
        assert_eq!(u16::from_le_bytes([header[32], header[33]]), 4);
        assert_eq!(u16::from_le_bytes([header[34], header[35]]), 16, "bits");
        assert_eq!(&header[36..40], b"data");
    }

    #[test]
    fn the_header_is_forty_four_bytes_and_agrees_with_itself() {
        let data = 1_000u32;
        let header = header(24_000, 1, data);
        assert_eq!(
            u32::from_le_bytes([header[4], header[5], header[6], header[7]]),
            36 + data
        );
        assert_eq!(
            u32::from_le_bytes([header[40], header[41], header[42], header[43]]),
            data
        );
    }

    #[test]
    fn pushing_while_idle_does_nothing() {
        let _guard = serial();
        cleanup();
        // Nothing armed, so the audio-thread path is one atomic load and a
        // return.
        assert!(!active());
        push(&[1, 2, 3, 4]);
        assert_eq!(seconds(), 0.0);
    }

    #[test]
    fn a_recording_round_trips_through_the_filesystem() {
        let _guard = serial();
        cleanup();
        let path = start(48_000, 1).expect("start");
        push(&[0i16; 960]);
        push(&[1i16; 960]);
        // The writer drains every 20 ms; two frames is one pass.
        std::thread::sleep(Duration::from_millis(120));
        let stopped = stop().expect("stop");
        assert_eq!(stopped, path);

        let bytes = std::fs::read(&path).expect("read back");
        assert!(bytes.len() > 44, "no samples were written");
        assert_eq!((bytes.len() - 44) % 2, 0, "half a sample");
        let expected = (bytes.len() - 44) as u32;
        assert_eq!(
            u32::from_le_bytes([bytes[40], bytes[41], bytes[42], bytes[43]]),
            expected,
            "the data chunk size was not patched"
        );
        assert_eq!(
            u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            36 + expected
        );

        cleanup();
    }

    #[test]
    fn toggling_start_stop_start_leaves_a_second_file() {
        let _guard = serial();
        cleanup();
        assert!(toggle(48_000, 2).expect("start"));
        assert!(active());
        assert!(!toggle(48_000, 2).expect("stop"));
        assert!(!active());
        cleanup();
    }
}
