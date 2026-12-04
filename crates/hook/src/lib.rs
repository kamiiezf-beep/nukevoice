//! `nukevoice-hook` - the live-process half of nukevoice.
//!
//! # What it is
//!
//! A DLL you load into Discord. It finds `discord_voice.node` by name, resolves
//! the voice symbols the build actually exports, and installs detours that never
//! change Discord's own behaviour: every rail captures what it needs and then
//! calls the original through its trampoline.
//!
//! # Why it is loaded, not injected at startup
//!
//! `DllMain` does nothing but store the module handle, because doing real work
//! under the loader lock is how a DLL turns a clean attach into a deadlock. The
//! work happens in `nukevoice_start`, which the injector calls with a second
//! remote thread once `LoadLibraryW` has returned. Two remote threads, no lock,
//! no race.
//!
//! # Where the log goes
//!
//! `%LOCALAPPDATA%\nukevoice\nukevoice.log`, append-only, opened per write. A
//! hook that fails silently is indistinguishable from a hook that was never
//! loaded, and the log is how that distinction stays available.

#![deny(clippy::all)]
#![allow(clippy::missing_safety_doc)]

pub mod blob;
pub mod detour;
pub mod discord;
pub mod panel;
pub mod settings;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

/// How the hook behaves.
pub struct Config {
    /// How long to wait for `discord_voice.node` to appear before giving up.
    pub module_wait_ms: u64,
    /// Which rails to install and which of Discord's own stages to switch off.
    pub actions: settings::Actions,
    /// Whether to create the control panel window once the rails are in.
    pub show_panel: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            module_wait_ms: 30 * 60 * 1000,
            actions: settings::Actions::default(),
            show_panel: true,
        }
    }
}

impl Config {
    /// The defaults, overridden by whatever `nukevoice.ini` says.
    pub fn load() -> (Self, Vec<String>, Option<String>) {
        let (loaded, problem) = settings::load();
        (
            Self {
                module_wait_ms: loaded.module_wait_ms,
                actions: loaded.actions,
                show_panel: loaded.show_panel,
            },
            loaded.notes,
            problem,
        )
    }
}

static STARTED: AtomicBool = AtomicBool::new(false);

/// `GetTickCount64` when the DLL attached, low 32 bits. The panel shows uptime
/// from here until the rails are in, so the first frame already proves the timer
/// is running instead of showing a dash that looks like a dead window.
pub static ATTACHED_AT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentProcessId() -> u32;
}

/// Where the log lives. Created on first write.
fn log_path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("nukevoice").join("nukevoice.log")
}

/// Append one line. Every failure is swallowed on purpose: logging must never be
/// able to fault the process it is logging.
pub fn log(message: &str) {
    use std::io::Write;
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let pid = unsafe { GetCurrentProcessId() };
        let _ = writeln!(file, "[{pid}] {message}");
    }
}

/// Start the hook. Safe to call more than once; only the first call does
/// anything.
///
/// This is the entry point the injector calls, on a thread the injector creates,
/// so it is already out of the loader lock and may allocate, lock and sleep.
///
/// It returns immediately and does the install on a worker thread. The install
/// polls for `discord_voice.node` for up to `module_wait_ms` — thirty minutes by
/// default — because Discord only loads the voice module on the first
/// voice-channel join. Doing that on the injector's thread would leave
/// `nukevoice-inject` hung for the whole wait, and the wait is the point: the
/// user is expected to join a call after injecting.
#[no_mangle]
pub extern "system" fn nukevoice_start() -> i32 {
    if STARTED.swap(true, Ordering::AcqRel) {
        log("nukevoice_start called again; already running");
        return 0;
    }
    log("nukevoice_start");
    match std::thread::Builder::new()
        .name("nukevoice-init".to_string())
        .spawn(init)
    {
        Ok(_) => 0,
        Err(e) => {
            // Nothing was installed, so a later injection gets a clean try.
            log(&format!("init thread did not start: {e}"));
            STARTED.store(false, Ordering::Release);
            1
        }
    }
}

/// The waiting half: read the ini, then poll for the voice module and install.
fn init() {
    let (config, notes, problem) = Config::load();
    for note in notes {
        log(&note);
    }
    if let Some(problem) = problem {
        log(&problem);
    }
    // The panel comes first. `install` blocks until `discord_voice.node` exists,
    // which can be the whole wait budget, and a window that appears half an hour
    // after the injection is a window nobody connects to the injection. Opening
    // it here means the first frame says "waiting" and the rows fill in live.
    if config.show_panel {
        panel::show();
    } else {
        log("panel skipped by config: show_panel = false");
    }
    discord::install(&config);
    log(&discord::report());
}

/// Raise the panel again after it was closed. The hook keeps running either way;
/// this only re-creates the window.
#[no_mangle]
pub extern "system" fn nukevoice_panel() -> i32 {
    panel::show();
    0
}

/// Report the current state as a heap-allocated string the caller owns.
///
/// The injector frees it with `nukevoice_free`. Returning a pointer rather than
/// writing into a caller buffer keeps the allocation entirely on this side of
/// the boundary, where the allocator matches.
#[no_mangle]
pub extern "system" fn nukevoice_report() -> *mut c_char {
    let text = discord::report();
    match std::ffi::CString::new(text) {
        Ok(c) => c.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

/// Free a string returned by `nukevoice_report`.
#[no_mangle]
pub unsafe extern "system" fn nukevoice_free(text: *mut c_char) {
    if !text.is_null() {
        drop(std::ffi::CString::from_raw(text));
    }
}

use std::os::raw::c_char;

/// Stored so the module is pinned for the life of the process. Unloading a DLL
/// with live detours would leave jumps pointing into freed memory, so this
/// deliberately does nothing: the hook lives until Discord exits.
#[no_mangle]
pub extern "system" fn DllMain(_module: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        // A kernel32 call is safe under the loader lock; nothing here allocates,
        // opens a file or takes another lock, which is the only rule that matters
        // inside DllMain.
        ATTACHED_AT.store((unsafe { GetTickCount64() } & 0xFFFF_FFFF) as u32, Ordering::Release);
        log("DLL attached");
    }
    1
}

#[link(name = "kernel32")]
extern "system" {
    fn GetTickCount64() -> u64;
}
