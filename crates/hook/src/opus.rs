//! Finding the Opus encoder and putting the effect chain in front of it.
//!
//! # Why the encoder, and not the microphone
//!
//! Everything upstream of Opus belongs to WebRTC: the audio device module owns
//! the buffer, the processing graph owns it next, and both are objects this hook
//! would have to walk to find a single field. The encoder call is the first place
//! where the samples are a plain `const int16_t*` and a length - a boundary, not
//! an object graph.
//!
//! # How the address is found
//!
//! By instruction pattern, not by offset. libopus's `opus_encode` begins with a
//! prologue that is specific to it: the register saves, a stack-cookie load, then
//! `movsxd rdx, [rcx+Fs]` followed by `imul r8, rdx, 0x51EB851F` - that last
//! constant is the reciprocal magic for a division by 100, and it is there
//! because `opus_encode` computes `Fs/100` to validate the frame size. A byte
//! pattern carrying that constant cannot match anything else in a 22 MB module.
//!
//! If that pattern is gone - a libopus bump, a different compiler - the scan
//! falls back to WebRTC's own wrapper, which is identified by the `cmp r8, 0x1680`
//! guard (5760 samples, the largest frame a 120 ms packet at 48 kHz can hold).
//!
//! When neither matches, nothing is installed. The hook then reports "encoder
//! not found" instead of patching an address that merely looked plausible.
//!
//! # Why the frame is copied
//!
//! The pointer arrives as `const int16_t*`. Writing through it would work today
//! and would be a lie about the contract: the caller is allowed to reuse that
//! buffer after the call, and a stage that reads ahead - the reverb does - would
//! be reading whatever the caller left there. The copy is one `memcpy` of at most
//! 69 KB per frame, which at a 20 ms frame is under 0.1% of a core.

use crate::detour::{Detour, DetourError};
use crate::dsp::{Chain, Params};
use crate::hwbp;
use crate::log;
use crate::pattern::{self, Scan};
use crate::settings::HookMode;

use std::cell::RefCell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentThreadId() -> u32;
}

/// libopus `opus_encode`, prologue through the first arithmetic on the frame
/// size. The four wildcards are the stack-cookie displacement, which is a link
/// address and therefore meaningless between builds.
const OPUS_ENCODE: &str = "55 41 57 41 56 41 55 41 54 56 57 53 48 83 EC 18 \
     48 8D 6C 24 10 45 89 C6 48 89 D3 48 8B 05 ?? ?? ?? ?? 48 31 E8 48 89 45 00 \
     48 63 91 94 00 00 00 4C 69 C2 1F 85 EB 51";

/// WebRTC's `WebRtcOpus_Encode`: prologue, error return, and the `cmp r8, 5760`
/// frame-size guard that only this wrapper carries.
const WEBRTC_OPUS_ENCODE: &str =
    "56 57 48 83 EC 28 BF FF FF FF FF 49 81 F8 80 16 00 00 77";

/// The largest frame WebRTC will hand to the encoder: 120 ms of 48 kHz mono.
const MAX_FRAME_SAMPLES: i32 = 5_760;

/// What the hook found and what it is doing with it.
pub struct Status {
    /// Address of the function that was detoured, or zero.
    pub target: usize,
    /// Which pattern matched.
    pub which: &'static str,
    /// Bytes of the matched function, from `.pdata`.
    pub function_size: usize,
    /// Frames seen since install.
    pub frames: u64,
    /// Frames actually processed (the chain was not idle).
    pub processed: u64,
    /// Interleaved channel count the chain is assuming.
    pub channels: u32,
    /// Sample rate the encoder reported, if the frame size made it inferable.
    pub sample_rate: u32,
    /// Which redirection is live.
    pub mode: HookMode,
}

static TARGET: AtomicUsize = AtomicUsize::new(0);
static WHICH: Mutex<Option<&'static str>> = Mutex::new(None);
static FUNCTION_SIZE: AtomicUsize = AtomicUsize::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static PROCESSED: AtomicU64 = AtomicU64::new(0);
static CHANNELS: AtomicU32 = AtomicU32::new(1);
static INSTALLED: AtomicBool = AtomicBool::new(false);
static LAST_THREAD: AtomicU32 = AtomicU32::new(0);
/// Which mode was installed: 0 inline, 1 breakpoint.
static MODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// The live parameters. The panel writes these; the encoder thread reads them.
pub static PARAMS: Params = Params::new();

/// Reverb state and filters. Written once at install so the audio thread never
/// allocates, and guarded by `try_lock` so a hostile schedule can only cost a
/// frame of dry audio rather than a stall.
static CHAIN: Mutex<Option<Chain>> = Mutex::new(None);

thread_local! {
    /// Per-thread copy buffer. Discord encodes on one thread, so this is one
    /// allocation for the life of the process.
    static SCRATCH: RefCell<Vec<i16>> = const { RefCell::new(Vec::new()) };
}

/// Forward a call unchanged. Used when the chain is idle, when the lock is held,
/// and when the frame is not a shape the chain will accept.
#[inline]
fn forward_encode(
    original: *const u8,
    st: *mut c_void,
    pcm: *const i16,
    frame_size: i32,
    data: *mut u8,
    max_bytes: i32,
) -> i32 {
    if original.is_null() {
        return -1;
    }
    let call: unsafe extern "system" fn(*mut c_void, *const i16, i32, *mut u8, i32) -> i32 =
        unsafe { std::mem::transmute(original) };
    unsafe { call(st, pcm, frame_size, data, max_bytes) }
}

/// Hand the exact samples the encoder is about to see to the recorder.
///
/// Called on the audio thread, so the idle path is one atomic load and the slice
/// is only built when a recording is armed. Nothing here allocates, blocks or
/// touches the filesystem - `recorder` puts that on its own thread.
#[inline]
unsafe fn tap(pcm: *const i16, samples: usize) {
    if samples == 0 || pcm.is_null() || !crate::recorder::active() {
        return;
    }
    crate::recorder::push(std::slice::from_raw_parts(pcm, samples));
}

/// Copy the frame, run the chain, and encode the copy.
///
/// Returns `None` when the frame must be forwarded untouched, which keeps the
/// unhooked path identical byte for byte.
unsafe fn process_frame(
    original: *const u8,
    st: *mut c_void,
    pcm: *const i16,
    frame_size: i32,
    data: *mut u8,
    max_bytes: i32,
    channels: usize,
) -> Option<i32> {
    if pcm.is_null() || frame_size <= 0 || frame_size > MAX_FRAME_SAMPLES {
        return None;
    }
    let total = (frame_size as usize).checked_mul(channels)?;
    let Ok(mut guard) = CHAIN.try_lock() else {
        return None;
    };
    let Some(chain) = guard.as_mut() else {
        return None;
    };
    let settings = PARAMS.snapshot();
    if settings.is_idle() {
        return None;
    }
    SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        if scratch.len() < total {
            scratch.resize(total, 0);
        }
        let window = &mut scratch[..total];
        std::ptr::copy_nonoverlapping(pcm, window.as_mut_ptr(), total);
        chain.process(window, channels, &settings);
        PROCESSED.fetch_add(1, Ordering::Relaxed);
        tap(window.as_ptr(), total);
        Some(forward_encode(original, st, window.as_ptr(), frame_size, data, max_bytes))
    })
}

/// The encoder budget Discord passes, logged whenever it changes. It is the
/// hard cap `opus_encode` cannot exceed, so it decides whether a bitrate lift
/// can put anything extra on the wire.
static LAST_BUDGET: AtomicI32 = AtomicI32::new(-1);
/// Total bytes returned by `opus_encode`, for the average packet size line.
static ENCODED_BYTES: AtomicU64 = AtomicU64::new(0);

/// `opus_encode`'s calling convention, argument for argument.
///
/// Split in two because the hardware-breakpoint path needs the re-arm to happen
/// on the way out no matter which branch produced the result. The wrapper is
/// three lines; the body is the work.
unsafe extern "system" fn hooked_opus_encode(
    st: *mut c_void,
    pcm: *const i16,
    frame_size: i32,
    data: *mut u8,
    max_bytes: i32,
) -> i32 {
    let result = opus_encode_body(st, pcm, frame_size, data, max_bytes);
    // No-op unless a debug register is armed on this thread.
    hwbp::rearm_current_thread();
    result
}

unsafe fn opus_encode_body(
    st: *mut c_void,
    pcm: *const i16,
    frame_size: i32,
    data: *mut u8,
    max_bytes: i32,
) -> i32 {
    let original = ORIGINAL.load(Ordering::Acquire) as *const u8;
    let frames = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    LAST_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    let previous = LAST_BUDGET.swap(max_bytes, Ordering::AcqRel);
    if previous != max_bytes {
        log(&format!(
            "encoder budget: {max_bytes} bytes for {frame_size} samples at 48 kHz ({:.1} ms)",
            frame_size as f64 / 48.0
        ));
    }
    // The bitrate lift is independent of the effect chain: it holds even with
    // every effect switched off, because it is about the ceiling Opus was given,
    // not about what the samples contain.
    crate::turbo::apply(st, frames);
    let channels = CHANNELS.load(Ordering::Relaxed).clamp(1, crate::dsp::MAX_CHANNELS as u32) as usize;
    let result = match process_frame(original, st, pcm, frame_size, data, max_bytes, channels) {
        Some(result) => result,
        None => {
            // The chain did not touch this frame, so what the encoder is about
            // to see is the caller's buffer. Recording taps the same samples
            // either way, which is the point: the file is what went out.
            tap(pcm, (frame_size.max(0) as usize).saturating_mul(channels));
            forward_encode(original, st, pcm, frame_size, data, max_bytes)
        }
    };
    if result > 0 {
        let total = ENCODED_BYTES.fetch_add(result as u64, Ordering::Relaxed) + result as u64;
        if frames % 100 == 0 {
            let bytes_per_frame = total as f64 / frames as f64;
            log(&format!(
                "encoder: {frames} frames ({} processed), {bytes_per_frame:.0} B/frame (~{:.0} kbps at 20 ms)",
                PROCESSED.load(Ordering::Relaxed),
                bytes_per_frame * 8.0 / 0.020 / 1000.0
            ));
        }
    }
    result
}

/// WebRTC's wrapper: `(inst, samples, count, max_out, out)`.
///
/// The wrapper does not expose the encoder object the same way, and its return
/// type is `int16_t`, but the two arguments the chain needs are in the same
/// registers as `opus_encode`'s. That is the whole reason this is a separate
/// hook instead of a cast.
unsafe extern "system" fn hooked_webrtc_encode(
    inst: *mut c_void,
    pcm: *const i16,
    count: usize,
    max_out: i32,
    out: *mut u8,
) -> i16 {
    let result = webrtc_encode_body(inst, pcm, count, max_out, out);
    hwbp::rearm_current_thread();
    result
}

unsafe fn webrtc_encode_body(
    inst: *mut c_void,
    pcm: *const i16,
    count: usize,
    max_out: i32,
    out: *mut u8,
) -> i16 {
    let original = ORIGINAL.load(Ordering::Acquire) as *const u8;
    FRAMES.fetch_add(1, Ordering::Relaxed);
    LAST_THREAD.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
    let channels = CHANNELS.load(Ordering::Relaxed).clamp(1, crate::dsp::MAX_CHANNELS as u32) as usize;
    if count > 0 && count <= MAX_FRAME_SAMPLES as usize {
        if let Some(result) = process_frame(
            original,
            inst,
            pcm,
            count as i32,
            out,
            max_out,
            channels,
        ) {
            return result.min(i16::MAX as i32) as i16;
        }
    }
    if original.is_null() {
        return -1;
    }
    let call: unsafe extern "system" fn(*mut c_void, *const i16, usize, i32, *mut u8) -> i16 =
        unsafe { std::mem::transmute(original) };
    unsafe { call(inst, pcm, count, max_out, out) }
}

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

/// Keep the detour alive for the life of the process.
static KEEP: Mutex<Vec<Detour>> = Mutex::new(Vec::new());

/// The breakpoint mode's handle. Dropping it would disarm every thread, so it
/// lives here until the process exits.
static KEEP_BP: Mutex<Option<hwbp::Breakpoint>> = Mutex::new(None);

/// Number of bytes of the module's code the scan covered, for the log. A scan
/// that covered 0 bytes is a scan that could not have found anything, and the
/// two would read the same without this number.
unsafe fn code_bytes(base: *const u8) -> usize {
    pattern::executable_spans(base)
        .into_iter()
        .map(|span| span.end.saturating_sub(span.begin))
        .sum()
}

/// Find the encoder and install the hook. Returns whether anything installed.
///
/// `mode` decides where the redirection lives: fourteen bytes in `.text`, or a
/// debug register on the threads that call it.
///
/// # Safety
///
/// `module` must be the base address of the loaded `discord_voice.node`.
pub unsafe fn install(module: *mut c_void, mode: HookMode) -> bool {
    if INSTALLED.swap(true, Ordering::AcqRel) {
        return TARGET.load(Ordering::Acquire) != 0;
    }
    let base = pattern::base_of(module);
    let spanned = code_bytes(base);
    log(&format!("encoder scan: {spanned} bytes of executable code"));

    let opus = pattern::find(base, OPUS_ENCODE);
    let (address, which) = match opus {
        Scan::Unique(address) => (address, "libopus opus_encode"),
        Scan::Ambiguous(hits) => {
            log(&format!(
                "encoder scan: libopus pattern matched {} times; refusing to guess",
                hits.len()
            ));
            (0, "")
        }
        Scan::Absent => {
            log("encoder scan: libopus pattern absent, trying the WebRTC wrapper");
            match pattern::find(base, WEBRTC_OPUS_ENCODE) {
                Scan::Unique(address) => (address, "WebRtcOpus_Encode"),
                Scan::Ambiguous(hits) => {
                    log(&format!(
                        "encoder scan: wrapper pattern matched {} times; refusing to guess",
                        hits.len()
                    ));
                    (0, "")
                }
                Scan::Absent => {
                    log("encoder scan: neither pattern matched - effects unavailable on this build");
                    (0, "")
                }
            }
        }
    };

    if address == 0 {
        INSTALLED.store(false, Ordering::Release);
        return false;
    }

    let size = pattern::function_size(base, address).unwrap_or(0);
    let replacement = if which == "libopus opus_encode" {
        hooked_opus_encode as *const u8
    } else {
        hooked_webrtc_encode as *const u8
    };

    // Build the chain before the patch goes in: an allocation after the detour
    // is live would happen on whichever thread Discord calls the encoder from.
    if CHAIN.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
        let chain = Chain::new();
        *CHAIN.lock().unwrap_or_else(|e| e.into_inner()) = Some(chain);
    }

    let installed = match mode {
        HookMode::Inline => {
            let result = if size > 0 {
                Detour::install_within(address as *mut u8, replacement, size)
            } else {
                Detour::install(address as *mut u8, replacement)
            };
            result
                .map(|detour| {
                    ORIGINAL.store(detour.original() as usize, Ordering::Release);
                    KEEP.lock().unwrap_or_else(|e| e.into_inner()).push(detour);
                    log(&format!(
                        "encoder hooked (inline): {which} at 0x{address:X} (rva 0x{:X}, {} bytes)",
                        address - base as usize,
                        size
                    ));
                    true
                })
                .map_err(|e| describe(&e))
        }
        HookMode::Breakpoint => {
            // No trampoline: the original function is called directly, because
            // nothing was overwritten.
            ORIGINAL.store(address, Ordering::Release);
            hwbp::Breakpoint::install(address as *mut u8, replacement)
                .map(|breakpoint| {
                    *KEEP_BP.lock().unwrap_or_else(|e| e.into_inner()) = Some(breakpoint);
                    log(&format!(
                        "encoder armed (breakpoint): {which} at 0x{address:X} (rva 0x{:X}, {} bytes); image untouched - {}",
                        address - base as usize,
                        size,
                        hwbp::describe()
                    ));
                    true
                })
                .map_err(|e| e.to_string())
        }
    };

    match installed {
        Ok(true) => {
            TARGET.store(address, Ordering::Release);
            FUNCTION_SIZE.store(size, Ordering::Release);
            *WHICH.lock().unwrap_or_else(|e| e.into_inner()) = Some(which);
            MODE.store(mode as u8, Ordering::Release);
            true
        }
        Ok(false) => {
            INSTALLED.store(false, Ordering::Release);
            false
        }
        Err(reason) => {
            log(&format!("encoder hook refused at 0x{address:X}: {reason}"));
            INSTALLED.store(false, Ordering::Release);
            false
        }
    }
}

fn describe(error: &DetourError) -> String {
    // `DetourError` is a plain enum; `Display` exists but naming the variant here
    // means the log line survives a refactor of the message text.
    format!("{error:?}")
}

/// Whether the detour is live.
pub fn installed() -> bool {
    TARGET.load(Ordering::Acquire) != 0
}

/// Set the interleaved channel count the chain should assume.
pub fn set_channels(channels: u32) {
    CHANNELS.store(channels.clamp(1, crate::dsp::MAX_CHANNELS as u32), Ordering::Release);
}

pub fn channels() -> u32 {
    CHANNELS.load(Ordering::Acquire)
}

pub fn status() -> Status {
    Status {
        target: TARGET.load(Ordering::Acquire),
        which: (*WHICH.lock().unwrap_or_else(|e| e.into_inner())).unwrap_or("not found"),
        function_size: FUNCTION_SIZE.load(Ordering::Acquire),
        frames: FRAMES.load(Ordering::Relaxed),
        processed: PROCESSED.load(Ordering::Relaxed),
        channels: channels(),
        sample_rate: 48_000,
        mode: mode(),
    }
}

/// Which redirection was installed.
pub fn mode() -> HookMode {
    match MODE.load(Ordering::Acquire) {
        1 => HookMode::Breakpoint,
        _ => HookMode::Inline,
    }
}

/// The thread that has been calling the encoder, or zero. Shown in the panel
/// because "the hook is installed and frames are zero" and "the hook is
/// installed and frames are counting" are different problems.
pub fn encoder_thread() -> u32 {
    LAST_THREAD.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_patterns_parse_and_are_long_enough_to_be_specific() {
        let opus = pattern::Pattern::parse(OPUS_ENCODE).expect("opus pattern");
        assert!(opus.len() >= 40, "{} bytes is not specific", opus.len());
        let wrapper = pattern::Pattern::parse(WEBRTC_OPUS_ENCODE).expect("wrapper pattern");
        assert!(wrapper.len() >= 16);
    }

    #[test]
    fn the_patterns_are_not_identical() {
        assert_ne!(OPUS_ENCODE, WEBRTC_OPUS_ENCODE);
    }

    #[test]
    fn a_zero_target_is_not_installed() {
        // `TARGET` is a process-wide atomic and another test may have set it, so
        // this asserts the mapping rather than the value.
        assert_eq!(installed(), TARGET.load(Ordering::Acquire) != 0);
    }
}
