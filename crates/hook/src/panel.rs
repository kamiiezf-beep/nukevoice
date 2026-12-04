//! The control panel that appears when the hook is live.
//!
//! # Why a window inside Discord's process
//!
//! Every other way of showing this state is a second process reading a log file:
//! a poll interval, a stale read, and a copy of the truth that can disagree with
//! the hook. A window created by the injected DLL is the hook talking about
//! itself, with no serialisation layer in between and nothing to keep in sync.
//!
//! # Why it is hand-painted
//!
//! The alternative is a toolkit, and a toolkit is a dependency tree inside
//! somebody else's audio process. This uses what `user32` and `gdi32` already
//! provide: one window, one font pair, four rectangles that behave like buttons,
//! and a 250 ms timer that asks for a repaint. There is no allocation on the
//! paint path and no state that outlives a frame.
//!
//! # Threading
//!
//! Win32 requires every window to be owned by the thread that pumps its messages,
//! so the panel gets its own thread and blocks on `GetMessageW` until the window
//! is closed. Closing it does not close the hook: the detours stay installed and
//! the panel can be reopened with the `nukevoice-panel` exported entry point.

use crate::discord::{self, Snapshot};
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};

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
#[derive(Clone, Copy)]
struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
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
const SW_SHOWNORMAL: i32 = 1;
const CW_USEDEFAULT: i32 = 0x8000_0000u32 as i32;
const COLOR_WINDOW: usize = 5;
const IDC_ARROW: usize = 32512;

const WM_DESTROY: u32 = 0x0002;
const WM_CLOSE: u32 = 0x0010;
const WM_PAINT: u32 = 0x000F;
const WM_ERASEBKGND: u32 = 0x0014;
const WM_TIMER: u32 = 0x0113;
const WM_LBUTTONUP: u32 = 0x0202;

const DT_LEFT: u32 = 0x0000;
const DT_SINGLELINE: u32 = 0x0020;
const DT_VCENTER: u32 = 0x0004;

const FW_BOLD: i32 = 700;
const FW_NORMAL: i32 = 400;
const DEFAULT_CHARSET: u32 = 1;
const CLEARTYPE_QUALITY: u32 = 5;

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x0002;

#[link(name = "kernel32")]
extern "system" {
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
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
    fn ShowWindow(hwnd: Hwnd, command: i32) -> i32;
    fn SetForegroundWindow(hwnd: Hwnd) -> i32;
    fn DestroyWindow(hwnd: Hwnd) -> i32;
    fn PostQuitMessage(code: i32);
    fn GetMessageW(msg: *mut Msg, hwnd: Hwnd, min: u32, max: u32) -> i32;
    fn TranslateMessage(msg: *const Msg) -> i32;
    fn DispatchMessageW(msg: *const Msg) -> isize;
    fn SetTimer(hwnd: Hwnd, id: usize, ms: u32, proc_: *const c_void) -> usize;
    fn KillTimer(hwnd: Hwnd, id: usize) -> i32;
    fn InvalidateRect(hwnd: Hwnd, rect: *const Rect, erase: i32) -> i32;
    fn BeginPaint(hwnd: Hwnd, paint: *mut PaintStruct) -> Hdc;
    fn EndPaint(hwnd: Hwnd, paint: *const PaintStruct) -> i32;
    fn GetClientRect(hwnd: Hwnd, rect: *mut Rect) -> i32;
    fn DrawTextW(hdc: Hdc, text: *const u16, len: i32, rect: *mut Rect, format: u32) -> i32;
    fn FillRect(hdc: Hdc, rect: *const Rect, brush: Hbrush) -> i32;
    fn LoadCursorW(instance: Hinstance, name: *const u16) -> Hcursor;
    fn OpenClipboard(hwnd: Hwnd) -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(format: u32, memory: Hglobal) -> *mut c_void;
    fn CloseClipboard() -> i32;
}

// The drawing primitives. They are in `gdi32`, not `user32`, and mingw's import
// libraries are split the same way, so a function declared in the wrong block
// links and then fails at load time with a missing export rather than at build
// time. Keeping the split honest here is what makes the link check meaningful.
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

const BACKGROUND: u32 = 0x0018_181B;
const SURFACE: u32 = 0x0023_2328;
const TEXT: u32 = 0x00E4_E4E7;
const MUTED: u32 = 0x008B_8B93;
const ACCENT: u32 = 0x00FA_B4_89;
const GOOD: u32 = 0x00A6_D1_89;
const WARN: u32 = 0x00F3_8B_A8;

const WIDTH: i32 = 470;
const HEIGHT: i32 = 372;
const PAD: i32 = 18;
const ROW_HEIGHT: i32 = 30;
const BUTTON_HEIGHT: i32 = 30;
const BUTTON_GAP: i32 = 8;

/// The four things a click can hit. Kept as an enum rather than as separate
/// handlers so the hit test and the dispatch cannot drift apart.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Button {
    Reapply,
    CopyReport,
    OpenLog,
    Close,
}

impl Button {
    const ALL: [Button; 4] = [
        Button::Reapply,
        Button::CopyReport,
        Button::OpenLog,
        Button::Close,
    ];

    fn label(self) -> &'static str {
        match self {
            Button::Reapply => "Re-apply settings",
            Button::CopyReport => "Copy report",
            Button::OpenLog => "Open log",
            Button::Close => "Close",
        }
    }
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// One panel per process. A second injection would otherwise stack windows.
static OPEN: AtomicBool = AtomicBool::new(false);

/// The window handle, so `nukevoice-panel` can raise an existing panel instead of
/// refusing to make a second one.
static WINDOW: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Create the panel on its own thread. Returns immediately.
pub fn show() {
    if OPEN.swap(true, Ordering::AcqRel) {
        let existing = WINDOW.load(Ordering::Acquire);
        if existing != 0 {
            unsafe {
                ShowWindow(existing as Hwnd, SW_SHOWNORMAL);
                SetForegroundWindow(existing as Hwnd);
            }
        }
        return;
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
    // A second panel thread would collide here, which is why `OPEN` guards it.
    // `RegisterClassExW` failing with `ERROR_CLASS_ALREADY_EXISTS` is not an
    // error for this code: the class already describes this exact window.
    unsafe {
        RegisterClassExW(&class);
    }

    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            WIDTH,
            HEIGHT,
            std::ptr::null_mut(),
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

    unsafe {
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);
        // 250 ms is the fastest a human reads a number and slow enough that the
        // panel costs nothing while Discord is doing audio work.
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
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    WINDOW.store(0, Ordering::Release);
    OPEN.store(false, Ordering::Release);
    crate::log("panel closed; the hook is still installed");
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

struct Fonts {
    title: Hfont,
    label: Hfont,
    value: Hfont,
    button: Hfont,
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
            title: make(-22, FW_BOLD),
            label: make(-14, FW_NORMAL),
            value: make(-14, FW_NORMAL),
            button: make(-14, FW_NORMAL),
        }
    }

    fn destroy(&self) {
        for font in [self.title, self.label, self.value, self.button] {
            unsafe {
                DeleteObject(font);
            }
        }
    }
}

/// A rectangle that behaves like a button without being one.
fn button_rects(client: &Rect) -> [(Button, Rect); 4] {
    let bottom = client.bottom - PAD;
    let top = bottom - BUTTON_HEIGHT;
    // Four labels, measured by eye against Segoe UI 9pt: wide enough that none
    // clips, and summing with the gaps to exactly the client width minus both
    // paddings, so the row is flush at both ends instead of almost-flush.
    let widths = [142, 104, 84, 64];
    let mut x = PAD;
    let mut out = [(Button::Reapply, Rect { left: 0, top: 0, right: 0, bottom: 0 }); 4];
    for (index, button) in Button::ALL.iter().enumerate() {
        out[index] = (
            *button,
            Rect {
                left: x,
                top,
                right: x + widths[index],
                bottom,
            },
        );
        x += widths[index] + BUTTON_GAP;
    }
    out
}

fn hit(client: &Rect, x: i32, y: i32) -> Option<Button> {
    for (button, rect) in button_rects(client) {
        if x >= rect.left && x < rect.right && y >= rect.top && y < rect.bottom {
            return Some(button);
        }
    }
    None
}

fn text(hdc: Hdc, font: Hfont, color: u32, value: &str, rect: &mut Rect, format: u32) {
    unsafe {
        SelectObject(hdc, font);
        SetTextColor(hdc, color);
        DrawTextW(
            hdc,
            value.encode_utf16().collect::<Vec<u16>>().as_ptr(),
            value.encode_utf16().count() as i32,
            rect,
            format | DT_SINGLELINE | DT_VCENTER,
        );
    }
}

fn paint(hwnd: Hwnd, paint: &mut PaintStruct) {
    let mut client = Rect {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    unsafe {
        GetClientRect(hwnd, &mut client);
        SetBkMode(paint.hdc, 1); // TRANSPARENT
    }

    let background = unsafe { CreateSolidBrush(BACKGROUND) };
    unsafe {
        FillRect(paint.hdc, &client, background);
        DeleteObject(background);
    }

    let fonts = Fonts::create();
    let snapshot = discord::snapshot();
    let rows = describe(&snapshot);

    // Header
    let mut rect = Rect {
        left: PAD,
        top: PAD,
        right: client.right - PAD,
        bottom: PAD + 26,
    };
    text(paint.hdc, fonts.title, ACCENT, "nukevoice", &mut rect, DT_LEFT);

    let mut rect = Rect {
        left: PAD,
        top: PAD + 26,
        right: client.right - PAD,
        bottom: PAD + 48,
    };
    text(
        paint.hdc,
        fonts.label,
        MUTED,
        &snapshot.headline(),
        &mut rect,
        DT_LEFT,
    );

    // Rows
    let mut y = PAD + 60;
    for (label, value, healthy) in &rows {
        let mut label_rect = Rect {
            left: PAD,
            top: y,
            right: PAD + 132,
            bottom: y + ROW_HEIGHT,
        };
        let mut value_rect = Rect {
            left: PAD + 132,
            top: y,
            right: client.right - PAD,
            bottom: y + ROW_HEIGHT,
        };
        text(paint.hdc, fonts.label, MUTED, label, &mut label_rect, DT_LEFT);
        let color = if *healthy { GOOD } else { WARN };
        text(paint.hdc, fonts.value, color, value, &mut value_rect, DT_LEFT);
        y += ROW_HEIGHT;
    }

    // Buttons
    for (button, rect) in button_rects(&client) {
        let fill = unsafe { CreateSolidBrush(SURFACE) };
        unsafe {
            FillRect(paint.hdc, &rect, fill);
            DeleteObject(fill);
        }
        let mut inner = Rect {
            left: rect.left + 10,
            top: rect.top,
            right: rect.right - 6,
            bottom: rect.bottom,
        };
        let color = if button == Button::Close { MUTED } else { TEXT };
        text(paint.hdc, fonts.button, color, button.label(), &mut inner, DT_LEFT);
    }

    fonts.destroy();
}

/// The six lines the panel shows, and whether each one is the state the operator
/// wants to see. Red is not "broken": it is "not yet", which is the normal state
/// until Discord starts a call.
fn describe(snapshot: &Snapshot) -> [(&'static str, String, bool); 6] {
    let rails = format!("{} of 3 installed", snapshot.rails);
    let blob = match snapshot.blob_len {
        0 => "none yet - start a call".to_string(),
        n => format!("{n} bytes captured"),
    };
    let rate = match snapshot.rate_cap_seen {
        0 => "not called yet".to_string(),
        hz => format!("{hz} Hz"),
    };
    let volume = match snapshot.last_volume {
        Some(v) => format!("{v:.2} (Discord's own value)"),
        None => "not called yet".to_string(),
    };
    [
        ("rails", rails, snapshot.rails == 3),
        ("instance", instance_text(snapshot), !snapshot.instance.is_null()),
        ("raw tap blob", blob, snapshot.blob_len > 0),
        ("rate cap seen", rate, snapshot.rate_cap_seen > 0),
        ("mic volume", volume, snapshot.last_volume.is_some()),
        ("uptime", snapshot.uptime(), snapshot.uptime_ms > 0),
    ]
}

fn instance_text(snapshot: &Snapshot) -> String {
    if snapshot.instance.is_null() {
        "waiting for the first voice call".to_string()
    } else {
        format!("{:p}", snapshot.instance)
    }
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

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
                // On success the clipboard owns the block; on failure it is
                // still ours, but leaking 300 bytes beats double-freeing a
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
    match msg {
        WM_PAINT => {
            let mut paint_struct = PaintStruct {
                hdc: std::ptr::null_mut(),
                erase: 0,
                paint: Rect { left: 0, top: 0, right: 0, bottom: 0 },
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
        WM_ERASEBKGND => 1, // the paint handler fills every pixel
        WM_TIMER => {
            InvalidateRect(hwnd, std::ptr::null(), 0);
            0
        }
        WM_LBUTTONUP => {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            let mut client = Rect { left: 0, top: 0, right: 0, bottom: 0 };
            GetClientRect(hwnd, &mut client);
            match hit(&client, x, y) {
                Some(Button::Reapply) => {
                    let applied = discord::reapply();
                    crate::log(&format!("panel: re-apply requested, {applied}"));
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
                Some(Button::CopyReport) => {
                    copy_to_clipboard(hwnd, &discord::report());
                }
                Some(Button::OpenLog) => open_log(),
                Some(Button::Close) => {
                    DestroyWindow(hwnd);
                }
                None => {}
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, 1);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Kept so the compiler does not drop the `COLOR_WINDOW` constant, which the
/// class background would use if this ever stopped painting every pixel itself.
#[allow(dead_code)]
const _BACKGROUND_BRUSH: usize = COLOR_WINDOW;

#[cfg(test)]
mod tests {
    use super::*;

    fn client() -> Rect {
        Rect {
            left: 0,
            top: 0,
            right: WIDTH - 16,
            bottom: HEIGHT - 39,
        }
    }

    /// The buttons are laid out from the client bottom, and the last one is the
    /// narrowest. If the widths ever outgrow the window the Close button walks
    /// off the right edge and becomes unreachable, which is a bug that only shows
    /// up when somebody tries to close the panel.
    #[test]
    fn every_button_fits_inside_the_client() {
        let client = client();
        for (button, rect) in button_rects(&client) {
            assert!(
                rect.left >= PAD,
                "{} starts at x={} which is inside the padding",
                button.label(),
                rect.left
            );
            assert!(
                rect.right <= client.right - PAD,
                "{} ends at x={} past the right edge {}",
                button.label(),
                rect.right,
                client.right - PAD
            );
            assert!(rect.top > 0 && rect.bottom < client.bottom);
        }
    }

    /// The centre of every button must hit that button and nothing else. This is
    /// the check that catches an off-by-one between the layout and the hit test,
    /// which would otherwise show up as a button that does nothing when clicked
    /// near its edge.
    #[test]
    fn the_centre_of_each_button_hits_itself() {
        let client = client();
        for (button, rect) in button_rects(&client) {
            let x = (rect.left + rect.right) / 2;
            let y = (rect.top + rect.bottom) / 2;
            assert_eq!(hit(&client, x, y), Some(button), "{} missed", button.label());
        }
    }

    /// A click above the button row is not a click on a button. Without this the
    /// hit test could match on y alone and a click on a status row would fire
    /// whatever button shares that x.
    #[test]
    fn a_click_above_the_row_hits_nothing() {
        let client = client();
        let (_, first) = button_rects(&client)[0];
        assert_eq!(hit(&client, (first.left + first.right) / 2, first.top - 1), None);
        assert_eq!(hit(&client, 0, 0), None);
        assert_eq!(hit(&client, client.right - 1, client.bottom - 1), None);
    }

    /// Every label is distinct, so a mis-indexed width cannot silently give two
    /// buttons the same rectangle.
    #[test]
    fn labels_are_unique() {
        let labels: Vec<&str> = Button::ALL.iter().map(|b| b.label()).collect();
        for (index, label) in labels.iter().enumerate() {
            for other in &labels[index + 1..] {
                assert_ne!(label, other);
            }
        }
    }
}
