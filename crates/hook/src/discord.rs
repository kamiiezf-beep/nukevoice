//! The Discord voice module: find it, resolve its symbols, hook it.
//!
//! # How the instance is found without a hardcoded offset
//!
//! `Discord` is a C++ class. Its methods are exported with `this` as the first
//! argument, so any call to one of them hands us a live instance pointer in
//! `RCX`. Rather than guess which of the 101 member methods Discord happens to
//! call first, this module detours two of the cheapest ones and takes whichever
//! arrives:
//!
//! * `SetVoiceSampleRateCap` - called while the voice engine is being brought
//!   up, before any audio flows
//! * `SetMicVolume` - called every time the slider moves, and at connect
//!
//! Both are pass-through: the replacement stores `this` and forwards to the
//! trampoline, so Discord's own behaviour is unchanged.
//!
//! # Why the audio tap is not in this file yet
//!
//! `StartRecordingRawSamples` takes an MSVC `std::function`, which is 64 bytes
//! of implementation-defined layout. Constructing one from Rust would be a
//! guess dressed as code. What *is* safe is detouring the registration and
//! recording the blob Discord passes in, which is what this file does: that
//! gives the exact bytes and the exact callable pointer on a real build, which
//! is the one piece of information needed to finish the tap instead of
//! reverse-engineering it from a disassembly with no ground truth.
//!
//! Until then the hook does the things that need no sample access: it turns off
//! Discord's own automatic gain control so nothing fights the chain, it records
//! the sample-rate and channel caps the client accepts, and it logs every step
//! so a failure is a readable line rather than a silent no-op.

use crate::detour::Detour;
use crate::settings::Actions;
use crate::{blob, log, Config};

use std::ffi::c_void;
use std::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering,
};

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const u8;
    fn GetTickCount64() -> u64;
    fn GetCurrentProcessId() -> u32;
}

/// The decorated names, in one place.
///
/// They live in `nukevoice-scan` because every consumer of them is a reader, and
/// a reader should not have to link the detour engine for a string. The hook
/// re-exports the module so `discord::names::…` keeps working at the call sites.
pub use nukevoice_scan::names;

/// Process-wide state. Everything here is written once during install and read
/// from hooked code afterwards.
pub struct State {
    /// The live `Discord*`, captured from the first hooked call. Zero until then.
    instance: AtomicPtr<c_void>,
    agc_disabled: AtomicBool,
    /// Floats through the volume setter so the log does not fill with the same
    /// line every time the slider is dragged.
    last_volume_bits: AtomicU32,
    /// Size of the `std::function` blob Discord registers with the raw tap.
    raw_tap_blob: AtomicLast,
    /// Where the blob was when Discord passed it in, so the report can say
    /// whether an inline callable points into its own storage.
    raw_tap_addr: AtomicUsize,
    /// The loaded voice module, for range-checking the blob's words.
    module_base: AtomicUsize,
    /// `SizeOfImage` of that module, or zero when the header could not be read.
    module_size: AtomicUsize,
    installed: AtomicBool,
    ticks_at_install: AtomicU32,
    /// The last non-zero cap Discord passed to `SetVoiceSampleRateCap`. Shown in
    /// the panel because it is the one number that proves the client's own idea
    /// of the ceiling, rather than this project's. Zero means "cleared", which
    /// Discord does immediately after it sets a real cap, so the calls counter
    /// keeps the two apart.
    rate_cap_seen: AtomicU32,
    /// How many times `SetVoiceSampleRateCap` has been called at all.
    rate_cap_calls: AtomicU32,
}

/// A 64-byte copy of an MSVC `std::function`, plus how many bytes were read.
pub struct AtomicLast {
    bytes: [AtomicU32; 16],
    len: AtomicU32,
}

impl AtomicLast {
    const fn new() -> Self {
        Self {
            bytes: [
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
                AtomicU32::new(0),
            ],
            len: AtomicU32::new(0),
        }
    }

    /// Copy up to 64 bytes, four at a time. Only ever called from the thread
    /// that registered the tap, and read by the logger.
    fn store(&self, source: *const u8, len: usize) {
        let len = len.min(64);
        for (i, slot) in self.bytes.iter().enumerate() {
            if i * 4 >= len {
                slot.store(0, Ordering::Relaxed);
                continue;
            }
            let mut word = [0u8; 4];
            for (j, byte) in word.iter_mut().enumerate() {
                let at = i * 4 + j;
                if at < len {
                    *byte = unsafe { *source.add(at) };
                }
            }
            slot.store(u32::from_le_bytes(word), Ordering::Relaxed);
        }
        self.len.store(len as u32, Ordering::Release);
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let len = self.len.load(Ordering::Acquire) as usize;
        let mut out = Vec::with_capacity(len);
        for slot in self.bytes.iter() {
            out.extend_from_slice(&slot.load(Ordering::Relaxed).to_le_bytes());
        }
        out.truncate(len);
        out
    }
}

pub static STATE: State = State {
    instance: AtomicPtr::new(std::ptr::null_mut()),
    agc_disabled: AtomicBool::new(false),
    last_volume_bits: AtomicU32::new(u32::MAX),
    raw_tap_blob: AtomicLast::new(),
    raw_tap_addr: AtomicUsize::new(0),
    module_base: AtomicUsize::new(0),
    module_size: AtomicUsize::new(0),
    installed: AtomicBool::new(false),
    ticks_at_install: AtomicU32::new(0),
    rate_cap_seen: AtomicU32::new(0),
    rate_cap_calls: AtomicU32::new(0),
};

/// The resolved addresses, held so the setters can be called later.
struct Api {
    agc: Option<unsafe extern "system" fn(*mut c_void, bool)>,
    noise_suppression: Option<unsafe extern "system" fn(*mut c_void, bool)>,
    bypass_system: Option<unsafe extern "system" fn(*mut c_void, bool)>,
    sample_rate_cap: Option<unsafe extern "system" fn(*mut c_void, u32)>,
}

static API: std::sync::Mutex<Option<Api>> = std::sync::Mutex::new(None);

/// What the config asked for. Written once in `install`, read by `apply_settings`
/// on whichever thread first captures an instance.
static ACTIONS: std::sync::Mutex<Option<Actions>> = std::sync::Mutex::new(None);

// Rail 1: sets the sample-rate cap, captures the instance on the way through.
unsafe extern "system" fn hook_sample_rate_cap(this: *mut c_void, cap: u32) {
    capture(this, "SetVoiceSampleRateCap");
    STATE.rate_cap_calls.fetch_add(1, Ordering::Relaxed);
    // Discord calls this twice: once with the real cap and once with zero to
    // hand the ceiling back. Remembering the zero would make the panel claim the
    // function was never called, so the counter carries that fact instead.
    if cap != 0
        && STATE
            .rate_cap_seen
            .swap(cap, Ordering::AcqRel)
            != cap
    {
        log(&format!("discord set the sample-rate cap to {cap} Hz"));
    } else if cap == 0 {
        log("discord cleared the sample-rate cap");
    }
    let next = ORIGINAL_SAMPLE_RATE_CAP.load(Ordering::Acquire);
    if !next.is_null() {
        let original: unsafe extern "system" fn(*mut c_void, u32) = std::mem::transmute(next);
        original(this, cap);
    }
}

// Rail 2: the mic volume slider, which is the most reliably-called method with
// a live instance attached.
unsafe extern "system" fn hook_mic_volume(this: *mut c_void, volume: f32) {
    capture(this, "SetMicVolume");
    let bits = volume.to_bits();
    if STATE.last_volume_bits.swap(bits, Ordering::AcqRel) != bits {
        log(&format!(
            "discord called SetMicVolume({volume:.2}) - instance is live, leaving it alone"
        ));
    }
    let next = ORIGINAL_MIC_VOLUME.load(Ordering::Acquire);
    if !next.is_null() {
        let original: unsafe extern "system" fn(*mut c_void, f32) = std::mem::transmute(next);
        original(this, volume);
    }
}

// Rail 3: the raw-sample registration. Pass-through, but it records the
// `std::function` blob, which is the missing piece for the sample tap.
unsafe extern "system" fn hook_raw_tap(this: *mut c_void, callback: *const u8) {
    capture(this, "StartRecordingRawSamples");
    if !callback.is_null() {
        STATE.raw_tap_blob.store(callback, 64);
        STATE.raw_tap_addr.store(callback as usize, Ordering::Release);
        let bytes = STATE.raw_tap_blob.to_bytes();
        let words: Vec<String> = bytes
            .chunks(8)
            .map(|chunk| {
                chunk
                    .iter()
                    .map(|b| format!("{b:02X}"))
                    .collect::<Vec<_>>()
                    .join("")
            })
            .collect();
        log(&format!(
            "raw tap registered at {callback:p}, std::function blob ({} bytes): {}",
            bytes.len(),
            words.join(" ")
        ));
        // The words only mean something next to the image they might point
        // into, so the annotated form is logged once, here, while the module
        // base is known and the object is guaranteed to be the real one.
        let base = STATE.module_base.load(Ordering::Acquire) as u64;
        let size = STATE.module_size.load(Ordering::Acquire) as u64;
        if base != 0 && size != 0 {
            for line in blob::report(&bytes, base, size) {
                log(&line);
            }
        } else {
            log("raw tap blob not range-checked: module image size is unknown");
        }
    }
    let next = ORIGINAL_RAW_TAP.load(Ordering::Acquire);
    if !next.is_null() {
        let original: unsafe extern "system" fn(*mut c_void, *const u8) = std::mem::transmute(next);
        original(this, callback);
    }
}

static ORIGINAL_SAMPLE_RATE_CAP: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_MIC_VOLUME: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());
static ORIGINAL_RAW_TAP: AtomicPtr<u8> = AtomicPtr::new(std::ptr::null_mut());

/// Keep the installed detours alive for the life of the process.
static KEEP: std::sync::Mutex<Vec<Detour>> = std::sync::Mutex::new(Vec::new());

fn capture(this: *mut c_void, from: &str) {
    if this.is_null() {
        return;
    }
    let previous = STATE.instance.swap(this, Ordering::AcqRel);
    if previous.is_null() {
        log(&format!(
            "captured Discord instance {this:p} from {from} - this is the first contact"
        ));
        apply_settings();
        // The startup summary is printed before any call, so its `instance=0x0`
        // is honest about the moment and useless about the session. Print it
        // again now that the pointer is real, because that is the state a
        // support question is actually about.
        log(&report());
    }
}

/// The things that can be done safely once an instance is known. Each one is
/// skipped when the config turned it off, and every skip is logged, so the log
/// answers "did nukevoice touch this?" without reading the ini back.
fn apply_settings() {
    let guard = API.lock().unwrap_or_else(|e| e.into_inner());
    let Some(api) = guard.as_ref() else { return };
    let instance = STATE.instance.load(Ordering::Acquire);
    if instance.is_null() {
        return;
    }
    let actions = (*ACTIONS.lock().unwrap_or_else(|e| e.into_inner())).unwrap_or_default();
    unsafe {
        // Off, because the chain has its own rider and two controllers fighting
        // over the same gain is worse than either one alone.
        match (actions.disable_agc, api.agc) {
            (true, Some(agc)) => {
                agc(instance, false);
                STATE.agc_disabled.store(true, Ordering::Release);
                log("automatic gain control: off");
            }
            (true, None) => log("automatic gain control: wanted off, symbol did not resolve"),
            (false, _) => log("automatic gain control: left alone by config"),
        }
        // Off, because a gate that closes on a quiet syllable is the exact thing
        // the rider exists to prevent.
        match (actions.disable_noise_suppression, api.noise_suppression) {
            (true, Some(suppression)) => {
                suppression(instance, false);
                log("noise suppression: off");
            }
            (true, None) => log("noise suppression: wanted off, symbol did not resolve"),
            (false, _) => log("noise suppression: left alone by config"),
        }
        // On, so the chain is the only thing processing the mic before it
        // reaches the encoder.
        match (actions.bypass_system_processing, api.bypass_system) {
            (true, Some(bypass)) => {
                bypass(instance, true);
                log("system input processing: bypassed");
            }
            (true, None) => log("system input processing: wanted bypassed, symbol did not resolve"),
            (false, _) => log("system input processing: left alone by config"),
        }
        // Ask for the widest voice stream the client will accept. Not a gain
        // trick - it is headroom for the limiter's lookahead.
        match (actions.sample_rate_cap, api.sample_rate_cap) {
            (Some(cap), Some(setter)) => {
                setter(instance, cap);
                log(&format!("voice sample rate cap: {cap}"));
            }
            (Some(cap), None) => log(&format!("voice sample rate cap: wanted {cap}, symbol did not resolve")),
            (None, _) => log("voice sample rate cap: left at Discord's own"),
        }
    }
}

/// Wrap a symbol pointer in a typed call, only if it resolved.
unsafe fn typed<F: Copy>(address: *const u8) -> Option<F> {
    if address.is_null() {
        return None;
    }
    Some(std::mem::transmute_copy(&address))
}

/// The actions this process actually installed from.
///
/// `install` runs before the panel thread exists, so the panel cannot read the
/// config file again and get the same answer — somebody may have edited it in
/// between. This is the copy that was used.
pub fn last_actions() -> Actions {
    (*ACTIONS.lock().unwrap_or_else(|e| e.into_inner())).unwrap_or_default()
}

/// Record a change to one action so a later `reapply` uses it.
pub fn remember(update: impl FnOnce(&mut Actions)) {
    let mut guard = ACTIONS.lock().unwrap_or_else(|e| e.into_inner());
    let mut actions = guard.unwrap_or_default();
    update(&mut actions);
    *guard = Some(actions);
}

/// Ask Discord for a new sample-rate cap.
///
/// This is the one setter that does something even without an instance: the
/// symbol call needs `this`, but the intent is remembered in `ACTIONS` so the
/// next `apply_settings` — triggered by the next voice join — uses it.
pub fn set_sample_rate_cap(cap: u32) {
    remember(|actions| actions.sample_rate_cap = Some(cap));
    let api = API.lock().unwrap_or_else(|e| e.into_inner());
    let Some(setter) = api.as_ref().and_then(|api| api.sample_rate_cap) else {
        log(&format!("panel: sample-rate cap {cap} Hz remembered, symbol did not resolve"));
        return;
    };
    let instance = STATE.instance.load(Ordering::Acquire);
    if instance.is_null() {
        log(&format!("panel: sample-rate cap {cap} Hz remembered, no instance yet"));
        return;
    }
    unsafe { setter(instance, cap) };
    // The rail does not see this call: the panel goes straight to the export,
    // not through the detoured entry point.
    STATE.rate_cap_calls.fetch_add(1, Ordering::Relaxed);
    if cap != 0 {
        STATE.rate_cap_seen.store(cap, Ordering::Release);
    }
    log(&format!("panel: sample-rate cap set to {cap} Hz"));
}

/// Turn automatic gain control on or off through the resolved symbol.
pub fn set_agc(on: bool) {
    remember(|actions| actions.disable_agc = !on);
    let api = API.lock().unwrap_or_else(|e| e.into_inner());
    let Some(set) = api.as_ref().and_then(|api| api.agc) else {
        log("panel: AGC remembered, symbol did not resolve");
        return;
    };
    let instance = STATE.instance.load(Ordering::Acquire);
    if instance.is_null() {
        log("panel: AGC remembered, no instance yet");
        return;
    }
    unsafe { set(instance, on) };
    STATE.agc_disabled.store(!on, Ordering::Release);
    log(&format!("panel: automatic gain control {}", if on { "on" } else { "off" }));
}

/// Turn noise suppression on or off.
pub fn set_noise_suppression(on: bool) {
    remember(|actions| actions.disable_noise_suppression = !on);
    let api = API.lock().unwrap_or_else(|e| e.into_inner());
    let Some(set) = api.as_ref().and_then(|api| api.noise_suppression) else {
        log("panel: noise suppression remembered, symbol did not resolve");
        return;
    };
    let instance = STATE.instance.load(Ordering::Acquire);
    if instance.is_null() {
        log("panel: noise suppression remembered, no instance yet");
        return;
    }
    unsafe { set(instance, on) };
    log(&format!(
        "panel: noise suppression {}",
        if on { "on" } else { "off" }
    ));
}

/// Bypass (or restore) the system's own input processing.
pub fn set_bypass(on: bool) {
    remember(|actions| actions.bypass_system_processing = on);
    let api = API.lock().unwrap_or_else(|e| e.into_inner());
    let Some(set) = api.as_ref().and_then(|api| api.bypass_system) else {
        log("panel: bypass remembered, symbol did not resolve");
        return;
    };
    let instance = STATE.instance.load(Ordering::Acquire);
    if instance.is_null() {
        log("panel: bypass remembered, no instance yet");
        return;
    }
    unsafe { set(instance, on) };
    log(&format!("panel: system input processing bypass {}", if on { "on" } else { "off" }));
}

/// `SizeOfImage` out of a module's in-memory PE header.
///
/// The blob report needs a range to test pointers against, and the range has to
/// be the loaded image rather than the file on disk: some of the module is zero
/// on disk and populated by the loader. Every read is checked against the header
/// it just found, and anything unfamiliar returns `None` rather than a truncated
/// number — a wrong size would silently turn "outside the module" into
/// "inside", which is the one answer the report must not fake.
unsafe fn image_size(base: *const u8) -> Option<u32> {
    let lfanew = std::ptr::read_unaligned(base.add(0x3C) as *const u32) as usize;
    // A PE header inside the first page, and a signature that says PE\0\0.
    if lfanew == 0 || lfanew > 0x1000 {
        return None;
    }
    if std::ptr::read_unaligned(base.add(lfanew) as *const u32) != 0x0000_4550 {
        return None;
    }
    let optional = base.add(lfanew + 24);
    if std::ptr::read_unaligned(optional as *const u16) != 0x020B {
        // PE32 and anything else: refuse rather than read the field at an
        // offset that only happens to line up for PE32+.
        return None;
    }
    let size = std::ptr::read_unaligned(optional.add(0x38) as *const u32);
    if size == 0 {
        None
    } else {
        Some(size)
    }
}

/// Resolve everything and install the rails. Runs once.
pub fn install(config: &Config) {
    if STATE.installed.swap(true, Ordering::AcqRel) {
        return;
    }
    *ACTIONS.lock().unwrap_or_else(|e| e.into_inner()) = Some(config.actions);
    log(&config.actions.describe());

    let module = find_module(config.module_wait_ms);
    let Some(module) = module else {
        log("discord_voice.node never appeared; nothing installed");
        STATE.installed.store(false, Ordering::Release);
        return;
    };

    unsafe {
        STATE.module_base.store(module as usize, Ordering::Release);
        let size = image_size(module as *const u8);
        STATE
            .module_size
            .store(size.unwrap_or(0) as usize, Ordering::Release);
        match size {
            Some(size) => log(&format!("module image size 0x{size:X}")),
            None => log("module image size unreadable; blob words will not be range-checked"),
        }

        let sample_rate_cap = GetProcAddress(module, names::SAMPLE_RATE_CAP.as_ptr());
        let channel_cap = GetProcAddress(module, names::CHANNEL_CAP.as_ptr());
        let mic_volume = GetProcAddress(module, names::MIC_VOLUME.as_ptr());
        let agc = GetProcAddress(module, names::AGC_OFF.as_ptr());
        let noise_suppression = GetProcAddress(module, names::NOISE_SUPPRESSION.as_ptr());
        let raw_tap = GetProcAddress(module, names::RAW_TAP.as_ptr());
        let bypass = GetProcAddress(module, names::BYPASS_SYSTEM_PROCESSING.as_ptr());

        log(&format!(
            "discord_voice.node at {module:p}; resolved sample_rate_cap={} channel_cap={} mic_volume={} agc={} noise_suppression={} raw_tap={} bypass={}",
            !sample_rate_cap.is_null(),
            !channel_cap.is_null(),
            !mic_volume.is_null(),
            !agc.is_null(),
            !noise_suppression.is_null(),
            !raw_tap.is_null(),
            !bypass.is_null(),
        ));
        let _ = channel_cap; // resolved for the log; the cap itself is set through sample_rate_cap

        // A missing symbol is information, not a reason to abort everything: the
        // rails that did resolve still work, and the log names what did not.
        *API.lock().unwrap_or_else(|e| e.into_inner()) = Some(Api {
            agc: typed(agc),
            noise_suppression: typed(noise_suppression),
            bypass_system: typed(bypass),
            sample_rate_cap: typed(sample_rate_cap),
        });

        let mut keep = KEEP.lock().unwrap_or_else(|e| e.into_inner());

        if config.actions.install_rate_cap_rail {
            match Detour::install(sample_rate_cap as *mut u8, hook_sample_rate_cap as *const u8) {
                Ok(detour) => {
                    ORIGINAL_SAMPLE_RATE_CAP.store(detour.original() as *mut u8, Ordering::Release);
                    keep.push(detour);
                    log("rail installed: SetVoiceSampleRateCap");
                }
                Err(e) => log(&format!("rail refused: SetVoiceSampleRateCap - {e}")),
            }
        } else {
            log("rail skipped by config: SetVoiceSampleRateCap");
        }

        if config.actions.install_mic_volume_rail {
            match Detour::install(mic_volume as *mut u8, hook_mic_volume as *const u8) {
                Ok(detour) => {
                    ORIGINAL_MIC_VOLUME.store(detour.original() as *mut u8, Ordering::Release);
                    keep.push(detour);
                    log("rail installed: SetMicVolume");
                }
                Err(e) => log(&format!("rail refused: SetMicVolume - {e}")),
            }
        } else {
            log("rail skipped by config: SetMicVolume");
        }

        if config.actions.install_raw_tap_rail {
            match Detour::install(raw_tap as *mut u8, hook_raw_tap as *const u8) {
                Ok(detour) => {
                    ORIGINAL_RAW_TAP.store(detour.original() as *mut u8, Ordering::Release);
                    keep.push(detour);
                    log("rail installed: StartRecordingRawSamples");
                }
                Err(e) => log(&format!("rail refused: StartRecordingRawSamples - {e}")),
            }
        } else {
            log("rail skipped by config: StartRecordingRawSamples");
        }

        // The effect chain goes in after the rails, because the rails are what
        // make the log useful when the encoder scan fails on a new build: the
        // file still says which symbols resolved and which did not.
        if config.actions.install_encoder_hook {
            crate::opus::install(module, config.actions.hook_mode);
        } else {
            log("encoder hook skipped by config");
        }

        // Codec spoofing is separate from the effects: it changes what the
        // renderer tells the addon before an encoder exists at all, and it has
        // to be in place before the first voice connection, not after.
        if config.actions.install_codec_spoof {
            crate::napi::install();
        } else {
            log("codec spoof skipped by config");
        }

        // The class is normally registered before this process was injected, so
        // the descriptor path above may never fire. Patching the two method
        // bodies is what actually bites, and it works on an already-registered
        // class because V8 called into the body through the pointer it copied.
        if config.actions.stealth_speaking {
            let base = STATE.module_base.load(Ordering::Acquire);
            let size = STATE.module_size.load(Ordering::Acquire);
            crate::napi::install_speaking_hooks(base, size);
        } else {
            log("stealth speaking skipped by config");
        }

        // The bitrate lift works on the encoder object the encode hook already
        // receives, so it costs nothing to arm here and only takes effect on the
        // first encoded frame.
        crate::turbo::set_enabled(config.actions.turbo_encoder);

        STATE
            .ticks_at_install
            .store((GetTickCount64() & 0xFFFF_FFFF) as u32, Ordering::Release);
    }
}

/// Poll for the module. Discord loads the voice module when it first joins a
/// voice channel, which can be minutes after the process starts, so the wait is
/// bounded by the caller's patience rather than by a sleep loop that never ends.
fn find_module(wait_ms: u64) -> Option<*mut c_void> {
    let wide: Vec<u16> = "discord_voice.node\0".encode_utf16().collect();
    let deadline = now_ms().saturating_add(wait_ms);
    loop {
        unsafe {
            let module = GetModuleHandleW(wide.as_ptr());
            if !module.is_null() {
                return Some(module);
            }
        }
        if now_ms() >= deadline {
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

fn now_ms() -> u64 {
    unsafe { GetTickCount64() }
}

/// A point-in-time copy of the hook's state, for the panel.
///
/// Everything here is read with `Acquire`/`Relaxed` loads from the same atomics
/// the hooked code writes, so a snapshot can be one frame stale but can never be
/// torn: each field is a single atomic read.
pub struct Snapshot {
    pub module_base: usize,
    pub module_size: usize,
    pub instance: *mut c_void,
    /// How many of the three rails have a live trampoline. A rail that was
    /// refused leaves its original null, so this is the count of what actually
    /// installed rather than what was asked for.
    pub rails: usize,
    pub blob_len: usize,
    pub rate_cap_seen: u32,
    /// How many times Discord called `SetVoiceSampleRateCap`. Zero means the
    /// client has not started its voice engine yet, which is different from a
    /// cap that was set and then cleared.
    pub rate_cap_calls: u32,
    pub last_volume: Option<f32>,
    pub installed: bool,
    pub uptime_ms: u64,
}

impl Snapshot {
    /// One line for under the title: which build this is watching.
    pub fn headline(&self) -> String {
        let pid = unsafe { GetCurrentProcessId() };
        if self.module_base == 0 {
            return format!("pid {pid}  ·  waiting for discord_voice.node to load");
        }
        format!(
            "pid {pid}  ·  discord_voice.node {:p}  ·  image 0x{:X}",
            self.module_base as *const c_void, self.module_size
        )
    }

    /// `mm:ss` since the DLL attached, or `--:--` in the impossible case that the
    /// tick counter read back as zero.
    pub fn uptime(&self) -> String {
        if self.uptime_ms == 0 {
            return "--:--".to_string();
        }
        let seconds = self.uptime_ms / 1000;
        format!("{:02}:{:02}", seconds / 60, seconds % 60)
    }
}

pub fn snapshot() -> Snapshot {
    let rails = [
        ORIGINAL_SAMPLE_RATE_CAP.load(Ordering::Acquire),
        ORIGINAL_MIC_VOLUME.load(Ordering::Acquire),
        ORIGINAL_RAW_TAP.load(Ordering::Acquire),
    ]
    .iter()
    .filter(|p| !p.is_null())
    .count();

    let bits = STATE.last_volume_bits.load(Ordering::Acquire);
    let ticks = {
        let installed = STATE.ticks_at_install.load(Ordering::Acquire);
        if installed != 0 {
            installed
        } else {
            crate::ATTACHED_AT.load(Ordering::Acquire)
        }
    } as u64;
    let now = now_ms() & 0xFFFF_FFFF;

    Snapshot {
        module_base: STATE.module_base.load(Ordering::Acquire),
        module_size: STATE.module_size.load(Ordering::Acquire),
        instance: STATE.instance.load(Ordering::Acquire),
        rails,
        blob_len: STATE.raw_tap_blob.to_bytes().len(),
        rate_cap_seen: STATE.rate_cap_seen.load(Ordering::Acquire),
        rate_cap_calls: STATE.rate_cap_calls.load(Ordering::Acquire),
        // `u32::MAX` is the sentinel for "never called"; every float that is not
        // a NaN has a different bit pattern, so this cannot collide with a real
        // volume of 1.0 or 0.0.
        last_volume: if bits == u32::MAX {
            None
        } else {
            Some(f32::from_bits(bits))
        },
        installed: STATE.installed.load(Ordering::Acquire),
        uptime_ms: if ticks == 0 {
            0
        } else {
            now.saturating_sub(ticks) & 0xFFFF_FFFF
        },
    }
}

/// Run `apply_settings` again against the captured instance.
///
/// The hook applies the config once, the first time Discord hands it a live
/// `Discord*`. That is the right default — nothing to fight over — but it also
/// means an ini edit needs a restart, and a call that started before the module
/// was hooked has already had its settings set. This is the manual override: same
/// code path, same guards, called from the panel button instead of from
/// `capture`.
pub fn reapply() -> &'static str {
    if STATE.instance.load(Ordering::Acquire).is_null() {
        log("re-apply requested before an instance exists; nothing to apply to");
        return "no instance yet - join a voice channel";
    }
    apply_settings();
    log("settings re-applied from the panel");
    "settings re-applied"
}

/// Called from the exported entry point once the process is past loader lock.
pub fn report() -> String {
    let instance = STATE.instance.load(Ordering::Acquire);
    let blob = STATE.raw_tap_blob.to_bytes();
    format!(
        "nukevoice-hook: instance={instance:p} agc_off={} raw_tap_blob={} bytes installed={} encoder={}",
        STATE.agc_disabled.load(Ordering::Acquire),
        blob.len(),
        STATE.installed.load(Ordering::Acquire),
        if crate::opus::installed() {
            crate::opus::mode().as_str()
        } else {
            "none"
        },
    )
}
#[cfg(test)]
mod tests {
    use super::*;

    fn wide(name: &str) -> Vec<u16> {
        name.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// `image_size` is the only part of the blob report that reads a live PE
    /// header, so it is checked against a module this process has already
    /// loaded: `GetVersion` must land inside the range the header declares.
    /// A wrong offset would make the report call module pointers "outside".
    #[test]
    fn image_size_brackets_a_real_export() {
        unsafe {
            let kernel = GetModuleHandleW(wide("kernel32.dll").as_ptr());
            assert!(!kernel.is_null(), "kernel32 is always loaded");
            let size = image_size(kernel as *const u8).expect("kernel32 has a PE header");
            assert!(size > 0x10_000, "implausibly small image: 0x{size:X}");
            assert!(size < 0x0400_0000, "implausibly large image: 0x{size:X}");
            assert_eq!(size % 0x1000, 0, "SizeOfImage must be page aligned");

            let proc = GetProcAddress(kernel, b"GetVersion\0".as_ptr());
            assert!(!proc.is_null(), "GetVersion is exported by kernel32");
            let base = kernel as usize;
            let at = proc as usize;
            assert!(at >= base, "export below its own module base");
            assert!(
                at - base < size as usize,
                "export at +0x{:X} is outside the 0x{size:X} image",
                at - base
            );
        }
    }

    /// A null base must not be treated as a header, and must not read anything.
    ///
    /// `image_size` cannot read at address 0x3C without faulting, so the guard
    /// is the caller: `install` only calls this with a module handle it just
    /// resolved. This test pins the contract, not an impossible call.
    #[test]
    fn the_caller_never_passes_a_null_base() {
        // A stored module base of zero is what "unknown" looks like, and the
        // blob report branches on it before reading anything.
        assert_eq!(STATE.module_base.load(Ordering::Acquire), 0);
        assert_eq!(STATE.module_size.load(Ordering::Acquire), 0);
    }
}