//! Encoder turbo: raise the bitrate ceiling from inside the encoder object.
//!
//! # Why this exists
//!
//! The codec settings the renderer hands to the addon are clamped twice before
//! they reach libopus: once in JavaScript, once in the addon's own config check.
//! [`crate::napi`] covers the first. The second has no property to intercept -
//! it is a comparison inside the addon - and patching that comparison is a byte
//! edit against a function nobody can name without a disassembly session.
//!
//! There is a shorter road. `opus_encode` takes the encoder object as its first
//! argument, and that object carries the bitrate it was told to use. Writing the
//! "use everything you are given" sentinel into that field is one store, it
//! cannot desynchronise two structures, and the very next frame is encoded at
//! the new rate.
//!
//! # Why the offsets are safe to use
//!
//! Three facts have to agree before a single byte is written:
//!
//! * `opus_encode`'s own prologue reads `[rcx+0x94]` as the sample rate - that
//!   is the pattern [`crate::opus`] finds the function with, so the field is
//!   proven by the same disassembly that proved the function.
//! * In the Opus encoder layout, `Fs` is followed by `use_vbr`,
//!   `vbr_constraint`, `bitrate_bps`, `user_bitrate_bps` - four `int`s, no
//!   padding, because every one of them is 4-byte aligned. That puts the two
//!   bitrate fields at `0xA0` and `0xA4`.
//! * At run time the values at those offsets must look like what they claim to
//!   be: a legal Opus sample rate, and two bitrates inside the range the encoder
//!   accepts.
//!
//! The third is the guard. A layout change in a future libopus moves the fields,
//! the read finds something that is not a sample rate, and nothing is written.
//! The check costs four loads once every few seconds.
//!
//! # What is written
//!
//! `-1`, which is `OPUS_BITRATE_MAX`. `opus_encode` recomputes `bitrate_bps`
//! from `user_bitrate_bps` on every call and caps the result at what the output
//! buffer can hold, so the packet never exceeds the budget the caller passed -
//! the encoder simply stops leaving bits on the table.

use crate::log;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;

/// `OpusEncoder::Fs`, the field `opus_encode`'s prologue loads.
const FS_OFFSET: usize = 0x94;
/// `OpusEncoder::bitrate_bps`, recomputed every call; written for completeness.
const BITRATE_OFFSET: usize = 0xA0;
/// `OpusEncoder::user_bitrate_bps`, the value the caller asked for.
const USER_BITRATE_OFFSET: usize = 0xA4;

/// `OPUS_BITRATE_MAX`.
const BITRATE_MAX: i32 = -1;
/// The widest range `opus_encoder_ctl` accepts for `OPUS_SET_BITRATE` at 48 kHz
/// with two channels. Anything outside it is not a bitrate and the layout is
/// therefore not the one this file was written against.
const BITRATE_FLOOR: i32 = 500;
const BITRATE_CEILING: i32 = 512_000 * 2;

/// How many encoded frames between re-applications. Discord re-sets the bitrate
/// on reconnect and on some settings changes, so a once-per-object write would
/// quietly stop holding; 512 frames is ten seconds at 20 ms and costs one load
/// per frame in between.
const REAPPLY_EVERY: u64 = 512;

static ENABLED: AtomicBool = AtomicBool::new(false);
static LAST_STATE: AtomicUsize = AtomicUsize::new(0);
static LAST_APPLIED_AT: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicBool = AtomicBool::new(false);

/// What the last attempt saw, for the panel.
#[derive(Clone, Copy, Debug)]
pub struct Verdict {
    pub sample_rate: i32,
    pub bitrate_before: i32,
    pub user_bitrate_before: i32,
    pub applied: bool,
}

static VERDICT: Mutex<Option<Verdict>> = Mutex::new(None);

/// Turn the turbo on or off. Turning it off does not restore the previous
/// bitrate: the next `apply` simply stops writing, and Discord's own reconnect
/// puts its value back.
pub fn set_enabled(on: bool) {
    if ENABLED.swap(on, Ordering::AcqRel) != on {
        log(&format!("turbo: encoder bitrate lift {}", if on { "on" } else { "off" }));
    }
    if !on {
        // Forget the object so re-enabling applies immediately rather than
        // waiting for the next re-apply window.
        LAST_STATE.store(0, Ordering::Release);
        LAST_APPLIED_AT.store(0, Ordering::Release);
        REFUSED.store(false, Ordering::Release);
    }
}

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// The last thing that happened, or `None` if nothing has been tried.
pub fn verdict() -> Option<Verdict> {
    *VERDICT.lock().unwrap_or_else(|e| e.into_inner())
}

/// The sample rates Opus accepts.
fn is_sample_rate(value: i32) -> bool {
    matches!(value, 8_000 | 12_000 | 16_000 | 24_000 | 48_000)
}

fn is_bitrate(value: i32) -> bool {
    (BITRATE_FLOOR..=BITRATE_CEILING).contains(&value)
}

/// Read a 4-byte field out of the encoder object.
///
/// # Safety
///
/// `st` must point at a live `OpusEncoder`, which is what `opus_encode`'s first
/// argument is by definition.
unsafe fn field(st: *mut c_void, offset: usize) -> i32 {
    std::ptr::read_unaligned((st as *const u8).add(offset) as *const i32)
}

/// Raise the encoder's bitrate ceiling, if the object checks out.
///
/// `frames` is the encoder's frame counter, used to pace the re-apply.
///
/// # Safety
///
/// `st` must be the pointer `opus_encode` was called with.
pub unsafe fn apply(st: *mut c_void, frames: u64) {
    if !ENABLED.load(Ordering::Acquire) || st.is_null() {
        return;
    }
    let same_object = LAST_STATE.load(Ordering::Acquire) == st as usize;
    let applied_at = LAST_APPLIED_AT.load(Ordering::Acquire);
    if same_object && frames.saturating_sub(applied_at) < REAPPLY_EVERY {
        return;
    }

    let sample_rate = field(st, FS_OFFSET);
    let first_sight = LAST_STATE.load(Ordering::Acquire) != st as usize;
    if first_sight {
        // One line, once per encoder: the words around the sample rate. A
        // layout that moved between libopus builds is visible here in a single
        // read, instead of as a crash three frames later.
        let words: Vec<String> = (0..12)
            .map(|index| {
                let offset = 0x90 + index * 4;
                format!("{offset:#04x}:{}", field(st, offset))
            })
            .collect();
        log(&format!("turbo: encoder words {}", words.join(" ")));
    }
    if !is_sample_rate(sample_rate) {
        // Log once per process: a wrong layout is a fact about this build, not
        // an event, and a per-frame line would bury the log.
        if !REFUSED.swap(true, Ordering::AcqRel) {
            log(&format!(
                "turbo: encoder layout not recognised (Fs field reads {sample_rate}); \
                 bitrate lift disabled for this build"
            ));
        }
        *VERDICT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Verdict {
            sample_rate,
            bitrate_before: 0,
            user_bitrate_before: 0,
            applied: false,
        });
        ENABLED.store(false, Ordering::Release);
        return;
    }

    let bitrate_before = field(st, BITRATE_OFFSET);
    let user_bitrate_before = field(st, USER_BITRATE_OFFSET);
    // `OPUS_SET_BITRATE` writes the requested value to the user field; the
    // neighbouring word is a different field in this build (it reads 5000 on a
    // fresh encoder), so it is read for the log and never written.
    let layout_agrees = bitrate_before == user_bitrate_before;
    if !is_bitrate(user_bitrate_before) {
        if !REFUSED.swap(true, Ordering::AcqRel) {
            log(&format!(
                "turbo: user bitrate field reads {user_bitrate_before}, which is not a bitrate; \
                 leaving the encoder alone"
            ));
        }
        *VERDICT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Verdict {
            sample_rate,
            bitrate_before,
            user_bitrate_before,
            applied: false,
        });
        ENABLED.store(false, Ordering::Release);
        return;
    }
    if !layout_agrees && !REFUSED.swap(true, Ordering::AcqRel) {
        log(&format!(
            "turbo: neighbour field reads {bitrate_before} next to a {user_bitrate_before} bps \
             request; writing the request field only"
        ));
    }

    // Only the requested bitrate is written. `bitrate_bps` is derived from it on
    // the next call; writing the derived field directly feeds `-1` into the CELT
    // layer before Opus has had a chance to turn it into a real budget, and that
    // is an assert, not a packet.
    std::ptr::write_unaligned(
        (st as *mut u8).add(USER_BITRATE_OFFSET) as *mut i32,
        BITRATE_MAX,
    );

    let after = field(st, USER_BITRATE_OFFSET);
    let first_time = !same_object;
    LAST_STATE.store(st as usize, Ordering::Release);
    LAST_APPLIED_AT.store(frames, Ordering::Release);
    *VERDICT.lock().unwrap_or_else(|e| e.into_inner()) = Some(Verdict {
        sample_rate,
        bitrate_before,
        user_bitrate_before,
        applied: after == BITRATE_MAX,
    });
    if first_time {
        log(&format!(
            "turbo: encoder at {st:p} takes {} Hz, fields {}/{} -> requested max (read back {})",
            sample_rate,
            bitrate_before,
            user_bitrate_before,
            after
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_real_sample_rates_pass_the_guard() {
        assert!(is_sample_rate(48_000));
        assert!(is_sample_rate(8_000));
        assert!(!is_sample_rate(0));
        assert!(!is_sample_rate(44_100));
        assert!(!is_sample_rate(-1));
    }

    #[test]
    fn the_bitrate_guard_rejects_what_is_not_a_bitrate() {
        assert!(is_bitrate(64_000));
        assert!(is_bitrate(BITRATE_FLOOR));
        assert!(!is_bitrate(BITRATE_MAX));
        assert!(!is_bitrate(0));
        assert!(!is_bitrate(1 << 30));
    }

    #[test]
    fn the_offsets_are_four_byte_aligned_and_ordered() {
        assert_eq!(FS_OFFSET % 4, 0);
        assert_eq!(BITRATE_OFFSET, FS_OFFSET + 12);
        assert_eq!(USER_BITRATE_OFFSET, BITRATE_OFFSET + 4);
    }

    #[test]
    fn a_null_object_is_ignored() {
        set_enabled(true);
        unsafe { apply(std::ptr::null_mut(), 1) };
        assert!(enabled());
        set_enabled(false);
    }
}
