//! The control panel: a real window with tabs, sliders and toggles, painted by
//! hand on `user32` and `gdi32`.
//!
//! # Why not a toolkit
//!
//! A toolkit is a dependency tree inside somebody else's audio process, and a
//! window procedure that only this DLL understands. What the panel actually needs
//! is seven kinds of control, one paint pass and one hit test - which is less
//! code than the toolkit's initialisation, and none of its load-time risk.
//!
//! # How input works without a retained tree
//!
//! Layout runs inside the paint handler, which records every interactive
//! rectangle into [`HOT`] as it draws it. A click is then a lookup in that list
//! rather than a second copy of the layout: the rectangle that is painted is, by
//! construction, the rectangle that is clickable. A slider that is being dragged
//! keeps its id in [`ACTIVE`] and owns the mouse until the button comes up, which
//! is what stops the knob from jumping when the pointer leaves the track.
//!
//! # Threading
//!
//! Win32 windows belong to the thread that pumps their messages, so the panel
//! runs its own thread and blocks on `GetMessageW`. Closing the window does not
//! unload anything: every detour stays installed, and `nukevoice-panel` raises a
//! fresh window.

use crate::discord;
use crate::dsp::MAX_CHANNELS;
use crate::opus;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::Mutex;

// ---------------------------------------------------------------------------
// Win32
// ---------------------------------------------------------------------------

type Hwnd = *mut c_void;
type Hdc = *mut c_void;
type Hbrush = *mut c_void;
type Hfont = *mut c_void;
type Hinstance = *mut c_void;
type Hicon = *mut c_void;
type Hcursor = *mut c_void;
type Hgdiobj = *mut c_void;
type Hglobal = *mut c_void;

#[repr(C)]
struct WndClassExW {
    cb_size: u32,
    style: u32,
    wnd_proc: Option<unsafe extern "system" fn(Hwnd, u32, usize, isize) -> isize>,
    cls_extra: i32,
    wnd_extra: i32,
    instance: Hinstance,
    icon: Hicon,
    cursor: Hcursor,
    background: Hbrush,
    menu_name: *const u16,
    class_name: *const u16,
    icon_small: Hicon,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Rect {
    const fn new(left: i32, top: i32, right: i32, bottom: i32) -> Self {
        Self {
            left,
            top,
            right,
            bottom,
        }
    }

    fn width(self) -> i32 {
        self.right - self.left
    }

    fn height(self) -> i32 {
        self.bottom - self.top
    }

    fn contains(self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }
}

#[repr(C)]
struct PaintStruct {
    hdc: Hdc,
    erase: i32,
    paint: Rect,
    restore: i32,
    inc_update: i32,
    reserved: [u8; 32],
}

#[repr(C)]
struct Msg {
    hwnd: Hwnd,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: [i32; 2],
    private: u32,
}

const CS_HREDRAW: u32 = 0x0002;
const CS_VREDRAW: u32 = 0x0001;
const WS_OVERLAPPEDWINDOW: u32 = 0x00CF_0000;
const WS_POPUP: u32 = 0x8000_0000;
/// No taskbar entry, no Alt+Tab entry. Without it the panel becomes the process'
/// "main window" as far as `Process.MainWindowTitle` is concerned.
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const SW_SHOWNORMAL: i32 = 1;
const SW_HIDE: i32 = 0;
const CW_USEDEFAULT: i32 = 0x8000_0000u32 as i32;
const IDC_ARROW: usize = 32512;

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_PAINT: u32 = 0x000F;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_TIMER: u32 = 0x0113;
const WM_HOTKEY: u32 = 0x0312;
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_MOUSEWHEEL: u32 = 0x020A;

const DT_LEFT: u32 = 0x0000;
const DT_RIGHT: u32 = 0x0002;
const DT_CENTER: u32 = 0x0001;
const DT_SINGLELINE: u32 = 0x0020;
const DT_VCENTER: u32 = 0x0004;
const DT_NOPREFIX: u32 = 0x0800;

const FW_BOLD: i32 = 700;
const FW_NORMAL: i32 = 400;
const DEFAULT_CHARSET: u32 = 1;
const CLEARTYPE_QUALITY: u32 = 5;

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x0002;
const GW_OWNER: u32 = 4;
const TRANSPARENT: i32 = 1;

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetCurrentProcessId() -> u32;
    fn GlobalAlloc(flags: u32, bytes: usize) -> Hglobal;
    fn GlobalLock(handle: Hglobal) -> *mut c_void;
    fn GlobalUnlock(handle: Hglobal) -> i32;
}

#[link(name = "user32")]
extern "system" {
    fn RegisterClassExW(class: *const WndClassExW) -> u16;
    fn CreateWindowExW(
        ex_style: u32,
        class_name: *const u16,
        title: *const u16,
        style: u32,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        parent: Hwnd,
        menu: *mut c_void,
        instance: Hinstance,
        param: *mut c_void,
    ) -> Hwnd;
    fn DefWindowProcW(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn EnumWindows(callback: unsafe extern "system" fn(Hwnd, isize) -> i32, param: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: Hwnd, pid: *mut u32) -> u32;
    fn GetWindow(hwnd: Hwnd, command: u32) -> Hwnd;
    fn IsWindowVisible(hwnd: Hwnd) -> i32;
    fn IsWindow(hwnd: Hwnd) -> i32;
    fn GetWindowRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn ShowWindow(hwnd: Hwnd, command: i32) -> i32;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn SetWindowPos(
        hwnd: Hwnd,
        after: isize,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
        flags: u32,
    ) -> i32;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn PostQuitMessage(code: i32);
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn SetTimer(hwnd: Hwnd, id: usize, ms: u32, proc_: *const c_void) -> usize;
    fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
    fn RegisterHotKey(hwnd: Hwnd, id: i32, modifiers: u32, key: u32) -> i32;
    fn UnregisterHotKey(hwnd: Hwnd, id: i32) -> i32;
    fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: i32) -> i32;
    fn BeginPaint(hwnd: Hwnd, paint: *mut PaintStruct) -> Hdc;
    fn EndPaint(hwnd: Hwnd, paint: *const PaintStruct) -> i32;
    fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn DrawTextW(hdc: Hdc, text: *const u16, len: i32, rect: *mut Rect, format: u32) -> i32;
    fn FillRect(hdc: Hdc, rect: *const Rect, brush: Hbrush) -> i32;
    fn LoadCursorW(instance: Hinstance, name: *const u16) -> Hcursor;
    fn SetCapture(hwnd: Hwnd) -> Hwnd;
    fn ReleaseCapture() -> i32;
    fn OpenClipboard(hwnd: Hwnd) -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, memory: Hglobal) -> *mut c_void;
    fn CloseClipboard() -> i32;
}

#[link(name = "gdi32")]
extern "system" {
    fn SetBkMode(hdc: Hdc, mode: i32) -> i32;
    fn SetTextColor(hdc: Hdc, color: u32) -> u32;
    fn CreateSolidBrush(color: u32) -> Hbrush;
    fn CreateFontW(
        height: i32,
        width: i32,
        escape: i32,
        orientation: i32,
        weight: i32,
        italic: u32,
        underline: u32,
        strike: u32,
        charset: u32,
        precision: u32,
        clip: u32,
        quality: u32,
        pitch: u32,
        face: *const u16,
    ) -> Hfont;
    fn SelectObject(hdc: Hdc, object: Hgdiobj) -> Hgdiobj;
    fn DeleteObject(object: Hgdiobj) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: Hwnd,
        verb: *const u16,
        file: *const u16,
        parameters: *const u16,
        directory: *const u16,
        show: i32,
    ) -> Hinstance;
}

// ---------------------------------------------------------------------------
// Palette and geometry
// ---------------------------------------------------------------------------

const BACKGROUND: u32 = 0x0017_161C;
const SURFACE: u32 = 0x0021_1F28;
const SURFACE_HI: u32 = 0x002C_2935;
const TRACK: u32 = 0x0034_3140;
const TEXT: u32 = 0x00EF_EDF4;
const MUTED: u32 = 0x008B_8798;
const ACCENT: u32 = 0x00FF_B37A;
const ACCENT_DIM: u32 = 0x006B_4B34;
const GOOD: u32 = 0x0098_D6A4;
const WARN: u32 = 0x00F0_97A8;

const WIDTH: i32 = 640;
const HEIGHT: i32 = 700;
const PAD: i32 = 20;
const TAB_HEIGHT: i32 = 38;
const HEADER_HEIGHT: i32 = 62;
const FOOTER_HEIGHT: i32 = 56;
const ROW: i32 = 46;

/// Every interactive element carries one of these. They are constants rather
/// than per-frame counters so the id that owns the mouse during a drag is the
/// same id next frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Id {
    Tab(usize),
    Master,
    Gain,
    Limiter,
    Drive,
    ReverbMix,
    ReverbSize,
    ReverbDamp,
    Width,
    Crush,
    Telephone,
    Channel(usize),
    RateCap(usize),
    Agc,
    NoiseSuppression,
    Bypass,
    Bitrate(usize),
    PacketLoss(usize),
    Fec,
    Turbo,
    Stealth,
    Preset(usize),
    ApplyVoice,
    CopyReport,
    OpenLog,
    Close,
}

impl Id {
    fn key(self) -> u32 {
        match self {
            Id::Tab(index) => 1 + index as u32,
            Id::Channel(index) => 20 + index as u32,
            Id::RateCap(index) => 30 + index as u32,
            Id::Preset(index) => 40 + index as u32,
            Id::Master => 50,
            Id::Gain => 51,
            Id::Limiter => 52,
            Id::Drive => 53,
            Id::ReverbMix => 54,
            Id::ReverbSize => 55,
            Id::ReverbDamp => 56,
            Id::Width => 57,
            Id::Crush => 58,
            Id::Telephone => 59,
            Id::Agc => 60,
            Id::NoiseSuppression => 61,
            Id::Bypass => 62,
            Id::Fec => 63,
            Id::Turbo => 64,
            Id::Stealth => 65,
            Id::Bitrate(index) => 80 + index as u32,
            Id::PacketLoss(index) => 90 + index as u32,
            Id::ApplyVoice => 70,
            Id::CopyReport => 71,
            Id::OpenLog => 72,
            Id::Close => 73,
        }
    }
}

const TAB_NAMES: [&str; 4] = ["Status", "Effects", "Voice", "About"];

/// Presets, in the order `apply_preset` handles them. The first one is the
/// off-switch, which is why it is not called "default": a user who wants the
/// bench's voice back wants everything off, not a tuned version of on.
const PRESET_NAMES: [&str; 4] = ["Clean", "Loudest", "Hall", "Radio"];

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// One panel per process.
static OPEN: AtomicBool = AtomicBool::new(false);
static WINDOW: AtomicUsize = AtomicUsize::new(0);
static TAB: AtomicUsize = AtomicUsize::new(0);
static ACTIVE: AtomicU32 = AtomicU32::new(0);
static MOUSE: AtomicI32 = AtomicI32::new(-1);
static MOUSE_DOWN: AtomicBool = AtomicBool::new(false);
static HOT: Mutex<Vec<(u32, Rect)>> = Mutex::new(Vec::new());

/// The voice settings the panel owns that are not part of the DSP block.
pub struct VoiceState {
    /// 0 mono, 1 stereo, 2 six-channel.
    pub channel_mode: AtomicU32,
    pub agc: AtomicBool,
    pub noise_suppression: AtomicBool,
    pub bypass: AtomicBool,
    pub rate_cap: AtomicU32,
    /// `encodingVoiceBitRate`, in bits per second.
    pub bitrate: AtomicU32,
    /// `packetLossRate`, as the integer percent the renderer uses.
    pub packet_loss: AtomicU32,
    pub fec: AtomicBool,
    /// Hide the speaking indicator: the renderer's speaking callback is replaced
    /// with a no-op so no SPEAKING opcode leaves the client.
    pub stealth: AtomicBool,
}

pub static VOICE: VoiceState = VoiceState {
    channel_mode: AtomicU32::new(1),
    agc: AtomicBool::new(false),
    noise_suppression: AtomicBool::new(false),
    bypass: AtomicBool::new(true),
    rate_cap: AtomicU32::new(48_000),
    bitrate: AtomicU32::new(510_000),
    packet_loss: AtomicU32::new(0),
    fec: AtomicBool::new(false),
    stealth: AtomicBool::new(true),
};

const RATE_CAPS: [u32; 5] = [8_000, 16_000, 24_000, 32_000, 48_000];
const CHANNEL_NAMES: [&str; 3] = ["Mono", "Stereo", "5.1"];
/// The four bitrates worth a button. `510_000` is WebRTC's hard ceiling for
/// Opus, which is also why it is the top of the list and not, say, 512k.
const BITRATES: [u32; 4] = [64_000, 128_000, 256_000, 510_000];
const PACKET_LOSS_NAMES: [&str; 4] = ["0%", "1%", "5%", "10%"];

/// Raise a window above everything without leaving it pinned on top.
///
/// `SetForegroundWindow` is refused when the calling process does not hold the
/// foreground, and the voice engine's process never does - the panel was created
/// visible and still ended up behind Discord. A topmost round trip moves it to
/// the front, and the second call drops the flag again so the panel still goes
/// behind Discord when the user clicks Discord.
unsafe fn raise(hwnd: Hwnd) {
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const HWND_TOPMOST: isize = -1;
    const HWND_NOTOPMOST: isize = -2;
    SetWindowPos(
        hwnd,
        HWND_TOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE,
    );
    SetWindowPos(
        hwnd,
        HWND_NOTOPMOST,
        0,
        0,
        0,
        0,
        SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE,
    );
}

/// The summon key: Ctrl+Shift+N, registered on its own thread.
///
/// Without it the panel is unreachable the moment Discord takes the foreground,
/// because the voice engine's process is never allowed to call
/// `SetForegroundWindow` for itself. A thread with no window can still own a
/// hotkey - `WM_HOTKEY` is posted to that thread's queue when the registration
/// used a null window - so this costs one thread and no window at all.
const HOTKEY_ID: i32 = 0x4E56;
const VK_N: u32 = 0x4E;
/// The recorder key. A separate id so one registration failing cannot shadow
/// the other - hotkey ids are per-thread-queue, and a taken combination fails
/// at `RegisterHotKey`, not at the message.
const RECORD_HOTKEY_ID: i32 = 0x4E57;
const VK_R: u32 = 0x52;
const MOD_ALT: u32 = 0x0001;
const MOD_CONTROL: u32 = 0x0002;
const MOD_SHIFT: u32 = 0x0004;
const MOD_NOREPEAT: u32 = 0x4000;

static SUMMON_THREAD: AtomicBool = AtomicBool::new(false);

/// Start the summon thread. Safe to call more than once; only the first call
/// spawns anything.
pub fn summon() {
    if SUMMON_THREAD.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::Builder::new()
        .name("nukevoice-summon".into())
        .spawn(|| unsafe {
            // Two combinations, because Ctrl+Shift+N is a browser shortcut and
            // sometimes belongs to another overlay. Either one brings the panel
            // up; whichever registers first is the one that fires.
            let primary = RegisterHotKey(
                std::ptr::null_mut(),
                HOTKEY_ID,
                MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                VK_N,
            );
            let fallback = if primary == 0 {
                RegisterHotKey(
                    std::ptr::null_mut(),
                    HOTKEY_ID,
                    MOD_CONTROL | MOD_ALT | MOD_NOREPEAT,
                    VK_N,
                )
            } else {
                0
            };
            if primary == 0 && fallback == 0 {
                crate::log("panel: Ctrl+Shift+N and Ctrl+Alt+N are both taken; no summon key");
                return;
            }
            crate::log(if primary != 0 {
                "panel: Ctrl+Shift+N summons the panel"
            } else {
                "panel: Ctrl+Shift+N was taken, Ctrl+Alt+N summons the panel"
            });

            let record = RegisterHotKey(
                std::ptr::null_mut(),
                RECORD_HOTKEY_ID,
                MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT,
                VK_R,
            );
            crate::log(if record != 0 {
                "panel: Ctrl+Shift+R starts and stops a recording"
            } else {
                "panel: Ctrl+Shift+R is taken; the recorder has no key"
            });

            let mut msg = Msg {
                hwnd: std::ptr::null_mut(),
                message: 0,
                wparam: 0,
                lparam: 0,
                time: 0,
                point: [0, 0],
                private: 0,
            };
            loop {
                let result = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
                if result <= 0 {
                    break;
                }
                if msg.message == WM_HOTKEY {
                    match msg.wparam as i32 {
                        HOTKEY_ID => show(),
                        RECORD_HOTKEY_ID => toggle_recording(),
                        _ => {}
                    }
                }
            }
            UnregisterHotKey(std::ptr::null_mut(), HOTKEY_ID);
            UnregisterHotKey(std::ptr::null_mut(), RECORD_HOTKEY_ID);
            SUMMON_THREAD.store(false, Ordering::Release);
        })
        .ok();
}

/// Start or stop the WAV tap.
///
/// Runs on the hotkey thread, not the paint thread, so the join at the end of a
/// recording cannot stall a frame. The header is written with the shape the
/// encoder is actually being handed - the same statics the chain reads, not a
/// guess from the frame size.
fn toggle_recording() {
    let channels = opus::channels().clamp(1, crate::dsp::MAX_CHANNELS as u32) as u16;
    let sample_rate = opus::status().sample_rate.max(1);
    match crate::recorder::toggle(sample_rate, channels) {
        Ok(true) => crate::log(&format!(
            "recorder: writing {sample_rate} Hz, {channels} ch - Ctrl+Shift+R stops it"
        )),
        Ok(false) => {}
        Err(e) => crate::log(&format!("recorder: could not start: {e}")),
    }
}

/// Create the panel on its own thread. Returns immediately.
pub fn show() {
    if OPEN.swap(true, Ordering::AcqRel) {
        let existing = WINDOW.load(Ordering::Acquire);
        if existing != 0 && unsafe { IsWindow(existing as Hwnd) } != 0 {
            unsafe {
                ShowWindow(existing as Hwnd, SW_SHOWNORMAL);
                SetForegroundWindow(existing as Hwnd);
                raise(existing as Hwnd);
            }
            return;
        }
        // The handle is stale: the window died with its owner. Fall through and
        // make a new one instead of pretending to raise a window that is gone.
        OPEN.store(false, Ordering::Release);
        if OPEN.swap(true, Ordering::AcqRel) {
            return;
        }
    }
    match std::thread::Builder::new()
        .name("nukevoice-panel".to_string())
        .spawn(run)
    {
        Ok(_) => {}
        Err(e) => {
            OPEN.store(false, Ordering::Release);
            crate::log(&format!("panel thread did not start: {e}"));
        }
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------------------------------------------------------------------
// Owner window
// ---------------------------------------------------------------------------

static OWNER_PID: AtomicU32 = AtomicU32::new(0);
static OWNER_BEST: AtomicUsize = AtomicUsize::new(0);
static OWNER_AREA: AtomicUsize = AtomicUsize::new(0);

unsafe extern "system" fn owner_probe(hwnd: Hwnd, _param: isize) -> i32 {
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, &mut pid);
    if pid != OWNER_PID.load(Ordering::Acquire) {
        return 1;
    }
    if IsWindowVisible(hwnd) == 0 || !GetWindow(hwnd, GW_OWNER).is_null() {
        return 1;
    }
    let mut rect = Rect::new(0, 0, 0, 0);
    if GetWindowRect(hwnd, &mut rect) == 0 {
        return 1;
    }
    let area = (rect.width().max(0) as usize) * (rect.height().max(0) as usize);
    if area > OWNER_AREA.load(Ordering::Acquire) {
        OWNER_AREA.store(area, Ordering::Release);
        OWNER_BEST.store(hwnd as usize, Ordering::Release);
    }
    1
}

/// The largest visible unowned top-level window of this process.
///
/// In the main Discord process that is the client window, and owning the panel to
/// it gets the behaviour that makes sense: it minimises with Discord, it is
/// skipped by `Process.MainWindowTitle`, and it disappears when the client does.
///
/// Discord's utility processes have no such window. Rather than leave the panel
/// unowned - which would make it the process' reported main window, a loud and
/// pointless fingerprint - the caller falls back to a hidden owner that lives as
/// long as this DLL does.
fn find_owner(wait_ms: u64) -> Hwnd {
    let pid = unsafe { GetCurrentProcessId() };
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(wait_ms);
    loop {
        OWNER_PID.store(pid, Ordering::Release);
        OWNER_BEST.store(0, Ordering::Release);
        OWNER_AREA.store(0, Ordering::Release);
        unsafe {
            EnumWindows(owner_probe, 0);
        }
        let best = OWNER_BEST.load(Ordering::Acquire);
        if best != 0 {
            return best as Hwnd;
        }
        if std::time::Instant::now() >= deadline {
            return std::ptr::null_mut();
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// A never-shown window used as the owner when the process has no visible
/// top-level window of its own.
///
/// An owned window is skipped by the enumeration Windows uses to answer "what is
/// this process' main window", and a hidden window is skipped because it is not
/// visible - so the pair is invisible twice over.
unsafe fn hidden_owner(class_name: &[u16], instance: Hinstance) -> Hwnd {
    let title = wide("");
    CreateWindowExW(
        WS_EX_TOOLWINDOW,
        class_name.as_ptr(),
        title.as_ptr(),
        WS_POPUP,
        0,
        0,
        1,
        1,
        std::ptr::null_mut(),
        std::ptr::null_mut(),
        instance,
        std::ptr::null_mut(),
    )
}

fn run() {
    let class_name = wide("nukevoice.panel");
    let title = wide("nukevoice");
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };

    let class = WndClassExW {
        cb_size: std::mem::size_of::<WndClassExW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        wnd_proc: Some(window_proc),
        cls_extra: 0,
        wnd_extra: 0,
        instance,
        icon: std::ptr::null_mut(),
        cursor: unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW as *const u16) },
        background: std::ptr::null_mut(),
        menu_name: std::ptr::null(),
        class_name: class_name.as_ptr(),
        icon_small: std::ptr::null_mut(),
    };
    // A second registration would collide, which `OPEN` prevents. `ERROR_CLASS_
    // ALREADY_EXISTS` is not an error here: the class already describes this
    // exact window.
    unsafe {
        RegisterClassExW(&class);
    }

    // Give Discord a moment to have a window at all: the injection can land
    // before the client has finished creating its frame, and a panel that owns
    // itself to nothing is a panel in the wrong z-order group.
    let owner = find_owner(4_000);
    let owner = if owner.is_null() {
        crate::log("panel: no visible owner window in this process; using a hidden one");
        unsafe { hidden_owner(&class_name, instance) }
    } else {
        owner
    };

    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            WIDTH,
            HEIGHT,
            owner,
            std::ptr::null_mut(),
            instance,
            std::ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        crate::log("panel window could not be created");
        OPEN.store(false, Ordering::Release);
        return;
    }
    WINDOW.store(hwnd as usize, Ordering::Release);

    // The voice tab starts from what the hook actually did at install time, so
    // the panel does not display a default that disagrees with the process.
    let actions = discord::last_actions();
    VOICE.agc.store(!actions.disable_agc, Ordering::Release);
    VOICE
        .noise_suppression
        .store(!actions.disable_noise_suppression, Ordering::Release);
    VOICE.bypass.store(actions.bypass_system_processing, Ordering::Release);
    VOICE.stealth.store(actions.stealth_speaking, Ordering::Release);
    if let Some(cap) = actions.sample_rate_cap {
        VOICE.rate_cap.store(cap, Ordering::Release);
    }
    opus::set_channels(match VOICE.channel_mode.load(Ordering::Acquire) {
        0 => 1,
        1 => 2,
        _ => 6,
    });

    // The codec spoof is seeded from the same state the Voice tab paints. Left
    // alone it would answer with the last value any earlier panel wrote, which
    // after a restart is not what the sliders say.
    crate::napi::set_channels(match VOICE.channel_mode.load(Ordering::Acquire) {
        0 => 1,
        1 => 2,
        _ => 6,
    });
    crate::napi::set_bitrate(VOICE.bitrate.load(Ordering::Acquire));
    crate::napi::set_fec(Some(VOICE.fec.load(Ordering::Acquire)));
    crate::napi::set_stealth(VOICE.stealth.load(Ordering::Acquire));

    unsafe {
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);
        raise(hwnd);
        // 250 ms: fast enough that a slider feels live, slow enough that the
        // panel costs nothing while Discord is encoding.
        SetTimer(hwnd, 1, 250, std::ptr::null());
    }
    crate::log("panel open");

    let mut msg = Msg {
        hwnd: std::ptr::null_mut(),
        message: 0,
        wparam: 0,
        lparam: 0,
        time: 0,
        point: [0, 0],
        private: 0,
    };
    loop {
        let result = unsafe { GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) };
        if result <= 0 {
            // 0 is WM_QUIT, which means the window was destroyed; -1 is a queue
            // error, which is a different bug entirely. Naming the number is what
            // keeps the log able to tell them apart.
            crate::log(&format!("panel message loop ended with {result}"));
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    WINDOW.store(0, Ordering::Release);
    if !owner.is_null() && owner != find_owner(0) {
        // A hidden owner we created is ours to free. Discord's window is not.
        unsafe {
            ShowWindow(owner, SW_HIDE);
            DestroyWindow(owner);
        }
    }
    OPEN.store(false, Ordering::Release);
    crate::log("panel closed; the hook is still installed");
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

struct Fonts {
    title: Hfont,
    heading: Hfont,
    label: Hfont,
    value: Hfont,
    small: Hfont,
}

impl Fonts {
    fn create() -> Self {
        let face = wide("Segoe UI");
        let make = |height: i32, weight: i32| unsafe {
            CreateFontW(
                height,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET,
                0,
                0,
                CLEARTYPE_QUALITY,
                0,
                face.as_ptr(),
            )
        };
        Self {
            title: make(-26, FW_BOLD),
            heading: make(-16, FW_BOLD),
            label: make(-14, FW_NORMAL),
            value: make(-14, FW_BOLD),
            small: make(-12, FW_NORMAL),
        }
    }

    fn destroy(&self) {
        for font in [self.title, self.heading, self.label, self.value, self.small] {
            unsafe {
                DeleteObject(font);
            }
        }
    }
}

struct Canvas {
    hdc: Hdc,
    fonts: Fonts,
    client: Rect,
}

impl Canvas {
    fn fill(&self, rect: Rect, color: u32) {
        let brush = unsafe { CreateSolidBrush(color) };
        unsafe {
            FillRect(self.hdc, &rect, brush);
            DeleteObject(brush);
        }
    }


    fn text(&self, font: Hfont, color: u32, value: &str, rect: Rect, format: u32) {
        let utf16: Vec<u16> = value.encode_utf16().collect();
        // `DrawTextW` with a zero count is not a no-op in every Windows build,
        // and the pointer for an empty vector is dangling by construction. A
        // blank line is skipped rather than handed over.
        if utf16.is_empty() {
            return;
        }
        let mut area = rect;
        unsafe {
            SelectObject(self.hdc, font);
            SetTextColor(self.hdc, color);
            DrawTextW(
                self.hdc,
                utf16.as_ptr(),
                utf16.len() as i32,
                &mut area,
                format | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
    }

    fn row_label(&self, rect: Rect, label: &str, value: &str, value_color: u32) {
        let mid = rect.top + 18;
        self.text(
            self.fonts.label,
            TEXT,
            label,
            Rect::new(rect.left, mid - 9, rect.left + 150, mid + 9),
            DT_LEFT,
        );
        self.text(
            self.fonts.value,
            value_color,
            value,
            Rect::new(rect.right - 250, mid - 9, rect.right, mid + 9),
            DT_RIGHT,
        );
    }
}

/// Record a widget rectangle so the click handler can find it.
fn hot(key: u32, rect: Rect) {
    if let Ok(mut list) = HOT.try_lock() {
        list.push((key, rect));
    }
}

fn hot_rect(key: u32) -> Option<Rect> {
    HOT.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .find(|(k, _)| *k == key)
        .map(|(_, rect)| *rect)
}

/// The topmost widget under a point: key and rectangle, guard already released.
fn find_hot(x: i32, y: i32) -> Option<(u32, Rect)> {
    HOT.lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .rev()
        .find(|(_, rect)| rect.contains(x, y))
        .copied()
}

/// Whether a key belongs to a slider, which is the set of controls that own the
/// mouse from press to release instead of acting on the click.
fn is_slider_key(key: u32) -> bool {
    (51..=58).contains(&key)
}

fn paint(hwnd: Hwnd, paint_struct: &mut PaintStruct) {
    let mut client = Rect::new(0, 0, 0, 0);
    unsafe {
        GetClientRect(hwnd, &mut client);
        SetBkMode(paint_struct.hdc, TRANSPARENT);
    }
    let canvas = Canvas {
        hdc: paint_struct.hdc,
        fonts: Fonts::create(),
        client,
    };
    canvas.fill(client, BACKGROUND);

    if let Ok(mut list) = HOT.try_lock() {
        list.clear();
    }

    header(&canvas);
    let tab = TAB.load(Ordering::Acquire).min(TAB_NAMES.len() - 1);
    tabs(&canvas, tab);
    let content = Rect::new(
        PAD,
        HEADER_HEIGHT + TAB_HEIGHT + 8,
        client.right - PAD,
        client.bottom - FOOTER_HEIGHT,
    );
    match tab {
        0 => status_tab(&canvas, content),
        1 => effects_tab(&canvas, content),
        2 => voice_tab(&canvas, content),
        _ => {
            about_tab(&canvas, content);
        }
    }
    footer(&canvas, client);


    canvas.fonts.destroy();
}

fn header(canvas: &Canvas) {
    let snapshot = discord::snapshot();
    canvas.text(
        canvas.fonts.title,
        ACCENT,
        "nukevoice",
        Rect::new(PAD, 14, PAD + 220, 48),
        DT_LEFT,
    );
    let state = if opus::installed() {
        "effects armed"
    } else {
        "effects unavailable"
    };
    let color = if opus::installed() { GOOD } else { WARN };
    canvas.text(
        canvas.fonts.small,
        color,
        state,
        Rect::new(PAD + 180, 20, canvas.client.right - PAD, 44),
        DT_RIGHT,
    );
    canvas.text(
        canvas.fonts.small,
        MUTED,
        &snapshot.headline(),
        Rect::new(PAD, 44, canvas.client.right - PAD, 60),
        DT_LEFT,
    );
}

fn tabs(canvas: &Canvas, active: usize) {
    let top = HEADER_HEIGHT;
    let width = (canvas.client.right - 2 * PAD) / TAB_NAMES.len() as i32;
    for (index, name) in TAB_NAMES.iter().enumerate() {
        let rect = Rect::new(
            PAD + index as i32 * width,
            top,
            PAD + (index as i32 + 1) * width - 4,
            top + TAB_HEIGHT - 8,
        );
        hot(Id::Tab(index).key(), rect);
        let selected = index == active;
        canvas.fill(rect, if selected { SURFACE_HI } else { SURFACE });
        canvas.text(
            if selected {
                canvas.fonts.heading
            } else {
                canvas.fonts.label
            },
            if selected { ACCENT } else { MUTED },
            name,
            rect,
            DT_CENTER,
        );
        if selected {
            canvas.fill(
                Rect::new(rect.left + 10, rect.bottom - 2, rect.right - 10, rect.bottom),
                ACCENT,
            );
        }
    }
}

fn status_tab(canvas: &Canvas, area: Rect) {
    let snapshot = discord::snapshot();
    let encoder = opus::status();
    let channel_word = match VOICE.channel_mode.load(Ordering::Acquire) {
        0 => "mono",
        1 => "stereo",
        _ => "5.1 (6ch)",
    };
    let rows: Vec<(String, String, bool)> = vec![
        (
            "rails".to_string(),
            format!("{} of 3 installed", snapshot.rails),
            snapshot.rails == 3,
        ),
        (
            "Discord instance".to_string(),
            if snapshot.instance.is_null() {
                "waiting for a voice call".to_string()
            } else {
                format!("{:p}", snapshot.instance)
            },
            !snapshot.instance.is_null(),
        ),
        (
            "encoder".to_string(),
            if encoder.target == 0 {
                "not found on this build".to_string()
            } else {
                // The mode belongs on this row: it is the one line that tells a
                // user whether `.text` was written or a debug register was armed.
                // The full symbol name does not fit beside it, and a clipped
                // value reads as a different answer ("code via breakpoint"), so
                // the short library name carries the identification and the log
                // and Copy report carry the whole thing.
                let short = if encoder.which.starts_with("libopus") {
                    "libopus"
                } else {
                    "webrtc"
                };
                format!(
                    "{} via {} @ 0x{:X}",
                    short,
                    encoder.mode.as_str(),
                    encoder.target - snapshot.module_base
                )
            },
            encoder.target != 0,
        ),
        (
            "frames encoded".to_string(),
            format!("{} seen, {} processed", encoder.frames, encoder.processed),
            encoder.frames > 0,
        ),
        (
            "chain".to_string(),
            if crate::opus::PARAMS.enabled.load(Ordering::Acquire) {
                format!("live, {channel_word}")
            } else {
                "bypassed".to_string()
            },
            crate::opus::PARAMS.enabled.load(Ordering::Acquire),
        ),
        (
            "rate cap seen".to_string(),
            match (snapshot.rate_cap_calls, snapshot.rate_cap_seen) {
                (0, _) => "not called yet".to_string(),
                (_, 0) => "set then cleared".to_string(),
                (_, hz) => format!("{hz} Hz"),
            },
            snapshot.rate_cap_calls > 0,
        ),
        (
            "raw tap".to_string(),
            match snapshot.blob_len {
                0 => "no call has registered one".to_string(),
                n => format!("{n} byte std::function"),
            },
            snapshot.blob_len > 0,
        ),
        (
            "recording".to_string(),
            crate::recorder::describe(),
            crate::recorder::active(),
        ),
        (
            "uptime".to_string(),
            snapshot.uptime(),
            snapshot.uptime_ms > 0,
        ),
    ];

    let mut y = area.top + 6;
    for (label, value, healthy) in rows {
        let rect = Rect::new(area.left, y, area.right, y + ROW);
        canvas.fill(rect, SURFACE);
        canvas.row_label(
            rect,
            &label,
            &value,
            if healthy { GOOD } else { MUTED },
        );
        y += ROW + 2;
    }

    // Presets sit at the bottom of the status page because that is the page a
    // user opens first: one click, one usable voice, no tab hunting.
    y += 6;
    canvas.text(
        canvas.fonts.small,
        MUTED,
        "one-click voice",
        Rect::new(area.left, y, area.right, y + 18),
        DT_LEFT,
    );
    y += 20;
    segmented(
        canvas,
        Id::Preset,
        &PRESET_NAMES[..],
        usize::MAX,
        Rect::new(area.left, y, area.right, y + 26),
    );
}

/// A slider: label, current value, and a track with a knob.
fn slider(
    canvas: &Canvas,
    id: Id,
    label: &str,
    value: f32,
    min: f32,
    max: f32,
    display: &str,
    rect: Rect,
) {
    hot(id.key(), rect);
    let mid = rect.top + 18;
    canvas.text(
        canvas.fonts.label,
        TEXT,
        label,
        Rect::new(rect.left, mid - 9, rect.left + 220, mid + 9),
        DT_LEFT,
    );
    canvas.text(
        canvas.fonts.value,
        ACCENT,
        display,
        Rect::new(rect.right - 150, mid - 9, rect.right, mid + 9),
        DT_RIGHT,
    );

    let track = Rect::new(rect.left, rect.top + 30, rect.right, rect.top + 38);
    canvas.fill(track, TRACK);
    let fraction = ((value - min) / (max - min)).clamp(0.0, 1.0);
    let filled = (track.width() as f32 * fraction).round() as i32;
    canvas.fill(
        Rect::new(track.left, track.top, track.left + filled, track.bottom),
        ACCENT_DIM,
    );
    canvas.fill(
        Rect::new(track.left, track.top, track.left + filled, track.top + 3),
        ACCENT,
    );
    let knob_x = track.left + filled;
    canvas.fill(
        Rect::new(knob_x - 2, track.top - 4, knob_x + 2, track.bottom + 4),
        TEXT,
    );
}

/// A pill toggle. Returns the current value for convenience; the click is applied
/// by the caller from the id.
fn toggle(canvas: &Canvas, id: Id, label: &str, on: bool, rect: Rect) {
    hot(id.key(), rect);
    let mid = rect.top + 18;
    canvas.text(
        canvas.fonts.label,
        TEXT,
        label,
        Rect::new(rect.left, mid - 9, rect.right - 100, mid + 9),
        DT_LEFT,
    );
    let pill = Rect::new(rect.right - 56, mid - 12, rect.right, mid + 12);
    canvas.fill(pill, if on { ACCENT_DIM } else { TRACK });
    let knob = Rect::new(
        if on { pill.right - 22 } else { pill.left + 2 },
        pill.top + 2,
        if on { pill.right - 2 } else { pill.left + 22 },
        pill.bottom - 2,
    );
    canvas.fill(knob, if on { ACCENT } else { MUTED });
}

fn segmented(
    canvas: &Canvas,
    id_of: impl Fn(usize) -> Id,
    options: &[&str],
    selected: usize,
    rect: Rect,
) {
    let width = rect.width() / options.len() as i32;
    for (index, name) in options.iter().enumerate() {
        let cell = Rect::new(
            rect.left + index as i32 * width,
            rect.top,
            rect.left + (index as i32 + 1) * width - 4,
            rect.bottom,
        );
        hot(id_of(index).key(), cell);
        let on = index == selected;
        canvas.fill(cell, if on { ACCENT_DIM } else { SURFACE });
        canvas.text(
            canvas.fonts.small,
            if on { ACCENT } else { MUTED },
            name,
            cell,
            DT_CENTER,
        );
    }
}

fn effects_tab(canvas: &Canvas, area: Rect) {
    let params = &crate::opus::PARAMS;
    let mut y = area.top + 4;
    let next = |y: &mut i32| {
        let rect = Rect::new(area.left, *y, area.right, *y + ROW);
        *y += ROW + 2;
        rect
    };

    toggle(
        canvas,
        Id::Master,
        "Effect chain",
        params.enabled.load(Ordering::Acquire),
        next(&mut y),
    );
    let gain = 20.0 * params.snapshot().gain.max(1e-6).log10();
    slider(
        canvas,
        Id::Gain,
        "Gain",
        gain,
        -20.0,
        40.0,
        &format!("{gain:+.1} dB"),
        next(&mut y),
    );
    toggle(
        canvas,
        Id::Limiter,
        "Limiter (keeps +40 dB from clipping)",
        params.limiter.load(Ordering::Acquire),
        next(&mut y),
    );
    let drive = f32::from_bits(params.drive.load(Ordering::Relaxed));
    slider(
        canvas,
        Id::Drive,
        "Drive / saturation",
        1.0,
        1.0,
        20.0,
        &format!("{drive:.1}x"),
        next(&mut y),
    );
    let mix = f32::from_bits(params.reverb_mix.load(Ordering::Relaxed)) * 100.0;
    slider(
        canvas,
        Id::ReverbMix,
        "Reverb mix",
        mix,
        0.0,
        100.0,
        &format!("{mix:.0}%"),
        next(&mut y),
    );
    let size = f32::from_bits(params.reverb_size.load(Ordering::Relaxed)) * 100.0;
    slider(
        canvas,
        Id::ReverbSize,
        "Reverb room size",
        size,
        0.0,
        100.0,
        &format!("{size:.0}%"),
        next(&mut y),
    );
    let damp = f32::from_bits(params.reverb_damping.load(Ordering::Relaxed)) * 100.0;
    slider(
        canvas,
        Id::ReverbDamp,
        "Reverb damping",
        damp,
        0.0,
        100.0,
        &format!("{damp:.0}%"),
        next(&mut y),
    );
    let width = f32::from_bits(params.width.load(Ordering::Relaxed)) * 100.0;
    slider(
        canvas,
        Id::Width,
        "Stereo width (0 is mono)",
        width,
        0.0,
        200.0,
        &format!("{width:.0}%"),
        next(&mut y),
    );
    let bits = params.crush_bits.load(Ordering::Relaxed);
    slider(
        canvas,
        Id::Crush,
        "Bit crush",
        bits as f32,
        0.0,
        16.0,
        if bits == 0 {
            "off".to_string()
        } else {
            format!("{bits} bit")
        }
        .as_str(),
        next(&mut y),
    );
    toggle(
        canvas,
        Id::Telephone,
        "Telephone band (300-3400 Hz)",
        params.telephone.load(Ordering::Acquire),
        next(&mut y),
    );
}

fn voice_tab(canvas: &Canvas, area: Rect) {
    let mut y = area.top + 4;
    let next = |y: &mut i32, height: i32| {
        let rect = Rect::new(area.left, *y, area.right, *y + height);
        *y += height + 6;
        rect
    };

    let mode = VOICE.channel_mode.load(Ordering::Acquire) as usize;
    let rect = next(&mut y, 24);
    canvas.text(
        canvas.fonts.label,
        TEXT,
        "Channel mode",
        Rect::new(rect.left, rect.top, rect.left + 150, rect.bottom),
        DT_LEFT,
    );
    segmented(
        canvas,
        Id::Channel,
        &CHANNEL_NAMES,
        mode.min(2),
        Rect::new(rect.left + 160, rect.top, rect.right, rect.bottom),
    );

    let cap = VOICE.rate_cap.load(Ordering::Acquire);
    let index = RATE_CAPS.iter().position(|rate| *rate == cap).unwrap_or(4);
    let rect = next(&mut y, 24);
    canvas.text(
        canvas.fonts.label,
        TEXT,
        "Sample rate cap",
        Rect::new(rect.left, rect.top, rect.left + 150, rect.bottom),
        DT_LEFT,
    );
    let names: Vec<String> = RATE_CAPS
        .iter()
        .map(|rate| format!("{}k", rate / 1000))
        .collect();
    let refs: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
    segmented(
        canvas,
        Id::RateCap,
        &refs,
        index,
        Rect::new(rect.left + 160, rect.top, rect.right, rect.bottom),
    );

    y += 8;
    toggle(
        canvas,
        Id::Agc,
        "Automatic gain control",
        VOICE.agc.load(Ordering::Acquire),
        next(&mut y, ROW),
    );
    toggle(
        canvas,
        Id::NoiseSuppression,
        "Noise suppression",
        VOICE.noise_suppression.load(Ordering::Acquire),
        next(&mut y, ROW),
    );
    toggle(
        canvas,
        Id::Bypass,
        "Bypass system input processing",
        VOICE.bypass.load(Ordering::Acquire),
        next(&mut y, ROW),
    );

    y += 6;
    canvas.text(
        canvas.fonts.small,
        MUTED,
        "codec options - what the addon is told before it opens Opus",
        Rect::new(area.left, y, area.right, y + 16),
        DT_LEFT,
    );
    y += 18;

    let bitrate = VOICE.bitrate.load(Ordering::Acquire);
    let bitrate_index = BITRATES
        .iter()
        .position(|rate| *rate == bitrate)
        .unwrap_or(BITRATES.len() - 1);
    let rect = next(&mut y, 24);
    canvas.text(
        canvas.fonts.label,
        TEXT,
        "Voice bitrate",
        Rect::new(rect.left, rect.top, rect.left + 150, rect.bottom),
        DT_LEFT,
    );
    let bitrate_names: Vec<String> = BITRATES
        .iter()
        .map(|rate| format!("{}k", rate / 1000))
        .collect();
    let bitrate_refs: Vec<&str> = bitrate_names.iter().map(|s| s.as_str()).collect();
    segmented(
        canvas,
        Id::Bitrate,
        &bitrate_refs,
        bitrate_index,
        Rect::new(rect.left + 160, rect.top, rect.right, rect.bottom),
    );

    let loss = VOICE.packet_loss.load(Ordering::Acquire) as usize;
    let rect = next(&mut y, 24);
    canvas.text(
        canvas.fonts.label,
        TEXT,
        "Packet loss rate",
        Rect::new(rect.left, rect.top, rect.left + 150, rect.bottom),
        DT_LEFT,
    );
    segmented(
        canvas,
        Id::PacketLoss,
        &PACKET_LOSS_NAMES,
        loss.min(PACKET_LOSS_NAMES.len() - 1),
        Rect::new(rect.left + 160, rect.top, rect.right, rect.bottom),
    );

    // Two short switches share one row. The voice tab is already one pixel away
    // from the content height, so the second toggle goes beside the first rather
    // than under it.
    let switches = next(&mut y, ROW);
    let middle = switches.left + (switches.width() / 2);
    toggle(
        canvas,
        Id::Fec,
        "In-band FEC",
        VOICE.fec.load(Ordering::Acquire),
        Rect::new(switches.left, switches.top, middle - 8, switches.bottom),
    );
    toggle(
        canvas,
        Id::Stealth,
        "Stealth speak",
        VOICE.stealth.load(Ordering::Acquire),
        Rect::new(middle + 8, switches.top, switches.right, switches.bottom),
    );

    // The bitrate lift lives next to the codec block because it is the same
    // question - how many bits Opus is allowed - asked one layer lower, where
    // the addon's own clamp would otherwise win.
    let verdict = crate::turbo::verdict();
    let turbo_note = match verdict {
        Some(v) if v.applied => format!("lifted from {} bps", v.user_bitrate_before),
        Some(_) => "encoder layout not recognised".to_string(),
        None => "applies on the first encoded frame".to_string(),
    };
    toggle(
        canvas,
        Id::Turbo,
        "Turbo encoder",
        crate::turbo::enabled(),
        next(&mut y, ROW),
    );
    canvas.text(
        canvas.fonts.small,
        MUTED,
        &turbo_note,
        Rect::new(area.left + 260, y - ROW - 2, area.right, y - 8),
        DT_RIGHT,
    );

    let apply = Rect::new(area.left, y + 4, area.left + 180, y + 40);
    hot(Id::ApplyVoice.key(), apply);
    canvas.fill(apply, ACCENT_DIM);
    canvas.text(canvas.fonts.label, ACCENT, "Apply to Discord", apply, DT_CENTER);

    canvas.text(
        canvas.fonts.small,
        MUTED,
        "Codec values reach the addon on the next voice join; effects are live.",
        Rect::new(area.left, y + 48, area.right, y + 66),
        DT_LEFT,
    );

    let encoder = opus::status();
    canvas.text(
        canvas.fonts.small,
        MUTED,
        &format!(
            "encoder: {} | chain channels: {} | thread {} | napi spoofs: {}",
            encoder.which,
            encoder.channels,
            opus::encoder_thread(),
            crate::napi::served()
        ),
        Rect::new(area.left, y + 70, area.right, y + 88),
        DT_LEFT,
    );
    let _ = MAX_CHANNELS;
}

fn about_tab(canvas: &Canvas, area: Rect) {
    let lines = [
        ("nukevoice", ACCENT),
        ("a native voice module for the Discord desktop client", MUTED),
        ("", MUTED),
        ("effects: gain, limiter, drive, Freeverb, width, bit crush, telephone", TEXT),
        ("codec: mono, stereo, 6-channel; 8-48 kHz cap", TEXT),
        ("discovery: instruction patterns and exported names, never offsets", TEXT),
        ("", MUTED),
        ("the hook never replaces a buffer it was given as const;", MUTED),
        ("it encodes a processed copy and forwards everything else untouched.", MUTED),
    ];
    let mut y = area.top + 8;
    for (line, color) in lines {
        canvas.text(
            canvas.fonts.label,
            color,
            line,
            Rect::new(area.left, y, area.right, y + 22),
            DT_LEFT,
        );
        y += 24;
    }
}

fn footer(canvas: &Canvas, client: Rect) {
    let top = client.bottom - FOOTER_HEIGHT + 10;
    let bottom = client.bottom - 14;
    let buttons = [
        (Id::CopyReport, "Copy report", 150),
        (Id::OpenLog, "Open log", 110),
        (Id::Close, "Close", 90),
    ];
    let mut x = PAD;
    for (id, label, width) in buttons {
        let rect = Rect::new(x, top, x + width, bottom);
        hot(id.key(), rect);
        canvas.fill(rect, SURFACE);
        canvas.text(canvas.fonts.label, TEXT, label, rect, DT_CENTER);
        x += width + 8;
    }
    canvas.text(
        canvas.fonts.small,
        MUTED,
        "saved on close",
        Rect::new(client.right - 140 - PAD, top, client.right - PAD, bottom),
        DT_RIGHT,
    );
}

// ---------------------------------------------------------------------------
// Input
// ---------------------------------------------------------------------------

fn slider_value(x: i32, rect: Rect, min: f32, max: f32) -> f32 {
    let track = Rect::new(rect.left, rect.top + 30, rect.right, rect.top + 38);
    let fraction = ((x - track.left) as f32 / track.width().max(1) as f32).clamp(0.0, 1.0);
    min + (max - min) * fraction
}

fn apply_slider(id: Id, x: i32) {
    let Some(rect) = hot_rect(id.key()) else {
        return;
    };
    let params = &opus::PARAMS;
    match id {
        Id::Gain => params.set_gain_db(slider_value(x, rect, -20.0, 40.0)),
        Id::Drive => {
            let value = slider_value(x, rect, 1.0, 20.0);
            crate::dsp::store_bits(&params.drive, value);
        }
        Id::ReverbMix => params.set_reverb_mix(slider_value(x, rect, 0.0, 1.0)),
        Id::ReverbSize => {
            let value = slider_value(x, rect, 0.0, 1.0);
            crate::dsp::store_bits(&params.reverb_size, value);
        }
        Id::ReverbDamp => {
            let value = slider_value(x, rect, 0.0, 1.0);
            crate::dsp::store_bits(&params.reverb_damping, value);
        }
        Id::Width => params.set_width(slider_value(x, rect, 0.0, 2.0)),
        Id::Crush => {
            let value = slider_value(x, rect, 0.0, 16.0).round() as u32;
            params.set_crush_bits(value);
        }
        _ => {}
    }
}

fn handle_click(hwnd: Hwnd, x: i32, y: i32) {
    let Some((key, _)) = find_hot(x, y) else {
        return;
    };

    let params = &opus::PARAMS;
    let id = key;
    if id == Id::Close.key() {
        unsafe {
            DestroyWindow(hwnd);
        }
        return;
    }
    if id <= TAB_NAMES.len() as u32 {
        TAB.store((id - 1) as usize, Ordering::Release);
        return;
    }
    if (20..23).contains(&id) {
        let mode = id - 20;
        VOICE.channel_mode.store(mode, Ordering::Release);
        let channels = match mode {
            0 => 1,
            1 => 2,
            _ => 6,
        };
        opus::set_channels(channels);
        // The renderer asks the addon for `channels`; without this the chain
        // could be processing a stereo frame that Opus was told is mono.
        crate::napi::set_channels(channels);
        return;
    }
    if (30..35).contains(&id) {
        let cap = RATE_CAPS[(id - 30) as usize];
        VOICE.rate_cap.store(cap, Ordering::Release);
        discord::set_sample_rate_cap(cap);
        return;
    }
    if (40..50).contains(&id) {
        apply_preset((id - 40) as usize);
        return;
    }
    match id {
        50 => params
            .enabled
            .store(!params.enabled.load(Ordering::Acquire), Ordering::Release),
        52 => params
            .limiter
            .store(!params.limiter.load(Ordering::Acquire), Ordering::Release),
        59 => params
            .telephone
            .store(!params.telephone.load(Ordering::Acquire), Ordering::Release),
        60 => {
            let on = !VOICE.agc.load(Ordering::Acquire);
            VOICE.agc.store(on, Ordering::Release);
            discord::set_agc(on);
        }
        61 => {
            let on = !VOICE.noise_suppression.load(Ordering::Acquire);
            VOICE.noise_suppression.store(on, Ordering::Release);
            discord::set_noise_suppression(on);
        }
        62 => {
            let on = !VOICE.bypass.load(Ordering::Acquire);
            VOICE.bypass.store(on, Ordering::Release);
            discord::set_bypass(on);
        }
        63 => {
            let on = !VOICE.fec.load(Ordering::Acquire);
            VOICE.fec.store(on, Ordering::Release);
            crate::napi::set_fec(Some(on));
        }
        64 => {
            let on = !crate::turbo::enabled();
            crate::turbo::set_enabled(on);
            // Remembered so the next launch arms it before the first frame
            // instead of after the panel has been opened and clicked.
            discord::remember(|actions| actions.turbo_encoder = on);
        }
        65 => {
            let on = !VOICE.stealth.load(Ordering::Acquire);
            VOICE.stealth.store(on, Ordering::Release);
            crate::napi::set_stealth(on);
            discord::remember(|actions| actions.stealth_speaking = on);
        }
        70 => {
            let cap = VOICE.rate_cap.load(Ordering::Acquire);
            discord::set_sample_rate_cap(cap);
            discord::set_agc(VOICE.agc.load(Ordering::Acquire));
            discord::set_noise_suppression(VOICE.noise_suppression.load(Ordering::Acquire));
            discord::set_bypass(VOICE.bypass.load(Ordering::Acquire));
            crate::log("panel: voice settings re-applied");
        }
        71 => copy_to_clipboard(hwnd, &discord::report()),
        72 => open_log(),
        _ if (80..84).contains(&id) => {
            let bitrate = BITRATES[(id - 80) as usize];
            VOICE.bitrate.store(bitrate, Ordering::Release);
            crate::napi::set_bitrate(bitrate);
        }
        _ if (90..94).contains(&id) => {
            let percent = [0.0, 1.0, 5.0, 10.0][(id - 90) as usize];
            VOICE.packet_loss.store(percent as u32, Ordering::Release);
            crate::napi::set_packet_loss(Some(percent));
        }
        _ => apply_slider(
            match id {
                51 => Id::Gain,
                53 => Id::Drive,
                54 => Id::ReverbMix,
                55 => Id::ReverbSize,
                56 => Id::ReverbDamp,
                57 => Id::Width,
                58 => Id::Crush,
                other => {
                    crate::log(&format!("panel: click on unknown control {other}"));
                    return;
                }
            },
            x,
        ),
    }
}

/// Presets are the point of a panel: one click that lands on a usable voice.
fn apply_preset(index: usize) {
    let params = &opus::PARAMS;
    match index {
        0 => {
            params.enabled.store(false, Ordering::Release);
            params.set_gain_db(0.0);
            params.set_reverb_mix(0.0);
            params.set_width(1.0);
            params.set_crush_bits(0);
            params.telephone.store(false, Ordering::Release);
        }
        1 => {
            // Loudest: 18 dB of clean gain into the limiter, no colouring.
            params.enabled.store(true, Ordering::Release);
            params.limiter.store(true, Ordering::Release);
            params.set_gain_db(18.0);
            crate::dsp::store_bits(&params.drive, 1.0);
            params.set_reverb_mix(0.0);
            params.set_width(1.0);
            params.set_crush_bits(0);
            params.telephone.store(false, Ordering::Release);
        }
        2 => {
            // Hall: wide, long, quiet dry signal behind it.
            params.enabled.store(true, Ordering::Release);
            params.limiter.store(true, Ordering::Release);
            params.set_gain_db(6.0);
            crate::dsp::store_bits(&params.drive, 1.0);
            params.set_reverb_mix(0.55);
            crate::dsp::store_bits(&params.reverb_size, 0.92);
            crate::dsp::store_bits(&params.reverb_damping, 0.25);
            params.set_width(1.6);
            params.set_crush_bits(0);
            params.telephone.store(false, Ordering::Release);
        }
        3 => {
            // Radio: telephone band, crushed, saturated.
            params.enabled.store(true, Ordering::Release);
            params.limiter.store(true, Ordering::Release);
            params.set_gain_db(12.0);
            crate::dsp::store_bits(&params.drive, 4.0);
            params.set_reverb_mix(0.0);
            params.set_width(0.0);
            params.set_crush_bits(10);
            params.telephone.store(true, Ordering::Release);
        }
        _ => {}
    }
    crate::log(&format!("panel: preset {index} applied"));
}

fn copy_to_clipboard(hwnd: Hwnd, value: &str) {
    let utf16: Vec<u16> = value.encode_utf16().chain(std::iter::once(0)).collect();
    let bytes = utf16.len() * 2;
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return;
        }
        EmptyClipboard();
        let memory = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if !memory.is_null() {
            let target = GlobalLock(memory) as *mut u16;
            if !target.is_null() {
                std::ptr::copy_nonoverlapping(utf16.as_ptr(), target, utf16.len());
                GlobalUnlock(memory);
                // On success the clipboard owns the block. On failure it is
                // still ours, and leaking 300 bytes beats double-freeing a
                // handle Windows may or may not have taken.
                SetClipboardData(CF_UNICODETEXT, memory);
            }
        }
        CloseClipboard();
    }
}

fn open_log() {
    let path = crate::log_path();
    let file = wide(&path.to_string_lossy());
    let verb = wide("open");
    unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            file.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        );
    }
}

unsafe extern "system" fn window_proc(hwnd: Hwnd, msg: u32, wparam: usize, lparam: isize) -> isize {
    let x = (lparam & 0xFFFF) as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
    match msg {
        WM_PAINT => {
            let mut paint_struct = PaintStruct {
                hdc: std::ptr::null_mut(),
                erase: 0,
                paint: Rect::new(0, 0, 0, 0),
                restore: 0,
                inc_update: 0,
                reserved: [0; 32],
            };
            let hdc = BeginPaint(hwnd, &mut paint_struct);
            if !hdc.is_null() {
                paint(hwnd, &mut paint_struct);
            }
            EndPaint(hwnd, &paint_struct);
            0
        }
        WM_ERASEBKGND => 1,
        WM_TIMER => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEMOVE => {
            MOUSE.store((y << 16) | (x & 0xFFFF), Ordering::Relaxed);
            let active = ACTIVE.load(Ordering::Acquire);
            if active != 0 && MOUSE_DOWN.load(Ordering::Acquire) {
                apply_slider_by_key(active, x);
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONDOWN => {
            MOUSE.store((y << 16) | (x & 0xFFFF), Ordering::Relaxed);
            MOUSE_DOWN.store(true, Ordering::Release);
            // One lock, one lookup, then the guard is gone. The old version
            // looked the widget up three times inside an `if let` whose
            // scrutinee temporary stayed alive for the whole block - a
            // self-deadlock on a non-reentrant mutex, and the panel hung on the
            // first click. `HOT` is never locked while another `HOT` guard is
            // live, and this is the only place that rule is easy to break.
            let hit = find_hot(x, y);
            // A slider claims the mouse on press so the drag survives the
            // pointer leaving the widget; every other control acts on release.
            if let Some((key, _)) = hit {
                if is_slider_key(key) {
                    ACTIVE.store(key, Ordering::Release);
                    apply_slider_by_key(key, x);
                    unsafe {
                        SetCapture(hwnd);
                    }
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_LBUTTONUP => {
            MOUSE_DOWN.store(false, Ordering::Release);
            let active = ACTIVE.swap(0, Ordering::AcqRel);
            if active != 0 {
                unsafe {
                    ReleaseCapture();
                }
            } else {
                handle_click(hwnd, x, y);
            }
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_MOUSEWHEEL => {
            let _ = wparam;
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            unsafe {
                KillTimer(hwnd, 1);
            }
            save_config();
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn apply_slider_by_key(key: u32, x: i32) {
    let id = match key {
        51 => Id::Gain,
        53 => Id::Drive,
        54 => Id::ReverbMix,
        55 => Id::ReverbSize,
        56 => Id::ReverbDamp,
        57 => Id::Width,
        58 => Id::Crush,
        _ => return,
    };
    apply_slider(id, x);
}

fn save_config() {
    let actions = discord::last_actions();
    if let Err(e) = crate::settings::save(&actions, true) {
        crate::log(&format!("panel: config not saved: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Rect {
        Rect::new(0, 0, WIDTH - 16, HEIGHT - 39)
    }

    #[test]
    fn the_content_area_fits_between_the_header_and_the_footer() {
        let client = client();
        let content = Rect::new(
            PAD,
            HEADER_HEIGHT + TAB_HEIGHT + 8,
            client.right - PAD,
            client.bottom - FOOTER_HEIGHT,
        );
        assert!(content.top < content.bottom);
        assert!(content.left < content.right);
    }

    #[test]
    fn the_status_rows_fit_inside_the_content_area() {
        let client = client();
        let content_height = client.bottom - FOOTER_HEIGHT - (HEADER_HEIGHT + TAB_HEIGHT + 8);
        // Nine status rows, then the "one-click voice" label and its segmented
        // control. A row added to `status_tab` without this number is how the
        // last one ends up under the footer.
        let rows = 9;
        let needed = 6 + rows * (ROW + 2) + 6 + 20 + 26;
        assert!(
            needed <= content_height,
            "status tab needs {needed} px, has {content_height}"
        );
    }

    #[test]
    fn the_effects_rows_fit_inside_the_content_area() {        let client = client();
        let content_height = client.bottom - FOOTER_HEIGHT - (HEADER_HEIGHT + TAB_HEIGHT + 8);
        // Ten rows plus the two-pixel gap between them.
        let needed = 10 * (ROW + 2) + 4;
        assert!(
            needed <= content_height,
            "effects tab needs {needed} px, has {content_height}"
        );
    }

    #[test]
    fn the_voice_tab_controls_fit_inside_the_content_area() {
        let client = client();
        let content_height = client.bottom - FOOTER_HEIGHT - (HEADER_HEIGHT + TAB_HEIGHT + 8);
        // Top pad, channel mode, sample-rate cap, three toggles, the codec
        // section label, bitrate, packet loss, the FEC toggle, the turbo
        // toggle, the apply button, and the three status lines underneath it.
        let needed =
            4 + 30 + 30 + 3 * (ROW + 6) + 24 + 30 + 30 + 2 * (ROW + 6) + 88;
        assert!(
            needed <= content_height,
            "voice tab needs {needed} px, has {content_height}"
        );
    }

    #[test]
    fn every_widget_key_is_unique() {
        let mut keys = vec![
            Id::Master.key(),
            Id::Gain.key(),
            Id::Limiter.key(),
            Id::Drive.key(),
            Id::ReverbMix.key(),
            Id::ReverbSize.key(),
            Id::ReverbDamp.key(),
            Id::Width.key(),
            Id::Crush.key(),
            Id::Telephone.key(),
            Id::Agc.key(),
            Id::NoiseSuppression.key(),
            Id::Bypass.key(),
            Id::Fec.key(),
            Id::Turbo.key(),
            Id::Stealth.key(),
            Id::ApplyVoice.key(),
            Id::CopyReport.key(),
            Id::OpenLog.key(),
            Id::Close.key(),
        ];
        for index in 0..4 {
            keys.push(Id::Tab(index).key());
        }
        for index in 0..3 {
            keys.push(Id::Channel(index).key());
        }
        for index in 0..RATE_CAPS.len() {
            keys.push(Id::RateCap(index).key());
        }
        for index in 0..BITRATES.len() {
            keys.push(Id::Bitrate(index).key());
        }
        for index in 0..PACKET_LOSS_NAMES.len() {
            keys.push(Id::PacketLoss(index).key());
        }
        for index in 0..PRESET_NAMES.len() {
            keys.push(Id::Preset(index).key());
        }
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), keys.len(), "two controls share a key");
    }

    #[test]
    fn a_slider_maps_its_track_ends_to_its_range_ends() {
        let rect = Rect::new(20, 100, 420, 146);
        assert_eq!(slider_value(rect.left, rect, -20.0, 40.0), -20.0);
        assert!((slider_value(rect.right, rect, -20.0, 40.0) - 40.0).abs() < 1e-3);
        let middle = slider_value((rect.left + rect.right) / 2, rect, 0.0, 1.0);
        assert!((middle - 0.5).abs() < 0.01, "{middle}");
    }

    #[test]
    fn the_tab_list_and_the_tab_controls_agree_on_how_many_there_are() {
        assert_eq!(TAB_NAMES.len(), 4);
    }
}
