//! `nukevoice-inject` - load the hook into a running Discord.
//!
//! ```text
//! nukevoice-inject --name Discord.exe target\release\nukevoice_hook.dll
//! nukevoice-inject --pid 1234             target\release\nukevoice_hook.dll
//! ```
//!
//! # Two remote threads, on purpose
//!
//! The first calls `LoadLibraryW`. The second calls `nukevoice_start`, which is
//! the hook's own entry point. Doing the work inside `DllMain` would run it under
//! the loader lock, and that is how an injector turns a clean attach into a
//! deadlock that only shows up on somebody else's machine.
//!
//! The address of `nukevoice_start` is not guessed. The DLL is parsed on disk to
//! find its export RVA, the module's real base is read out of the target process
//! with `K32EnumProcessModules`, and the two are added. That is the same
//! by-name-not-by-offset discipline the hook itself uses.

use nukevoice_scan::{Exports, Pe};

use std::ffi::{c_void, OsStr};
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

/// Wide-string literal with a terminator, so `w!("x")` reads like the API call
/// it feeds.
macro_rules! w {
    ($s:literal) => {{
        let mut out: Vec<u16> = $s.encode_utf16().collect();
        out.push(0);
        out
    }};
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn VirtualAllocEx(process: *mut c_void, address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualFreeEx(process: *mut c_void, address: *mut c_void, size: usize, kind: u32) -> i32;
    fn WriteProcessMemory(process: *mut c_void, address: *mut c_void, buffer: *const c_void, size: usize, written: *mut usize) -> i32;
    fn CreateRemoteThread(
        process: *mut c_void,
        attributes: *mut c_void,
        stack: usize,
        start: *const c_void,
        parameter: *mut c_void,
        flags: u32,
        id: *mut u32,
    ) -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, ms: u32) -> u32;
    fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    fn GetProcAddress(module: *mut c_void, name: *const u8) -> *const u8;
    /// The plain kernel32 export. The `K32`-prefixed alias is what the SDK
    /// headers reach for, but mingw's import library carries only the original
    /// name and kernel32 exports both, so this resolves either way.
    fn QueryFullProcessImageNameW(process: *mut c_void, flags: u32, buffer: *mut u16, size: *mut u32) -> i32;
}

// The process-enumeration trio lives in psapi.dll as its own exports. kernel32
// re-exports them under the `K32` prefix for the SDK's benefit, but linking the
// original library keeps this working on every mingw toolchain without a
// hand-written import stub.
#[link(name = "psapi")]
extern "system" {
    fn EnumProcessModules(process: *mut c_void, modules: *mut *mut c_void, size: u32, needed: *mut u32) -> i32;
    fn GetModuleBaseNameW(process: *mut c_void, module: *mut c_void, buffer: *mut u16, size: u32) -> u32;
    fn EnumProcesses(ids: *mut u32, size: u32, needed: *mut u32) -> i32;
}

const PROCESS_CREATE_THREAD: u32 = 0x0002;
const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
const PROCESS_VM_OPERATION: u32 = 0x0008;
const PROCESS_VM_WRITE: u32 = 0x0020;
const PROCESS_VM_READ: u32 = 0x0010;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;

const INFINITE: u32 = 0xFFFF_FFFF;
/// How long to wait for `nukevoice_start` to return.
///
/// It spawns its own worker and returns, so anything longer than a moment means
/// the entry point is not the build the user thinks it is. Waiting forever here
/// would turn a wrong DLL into a hung injector with no output.
const START_RETURN_MS: u32 = 10_000;
const WAIT_TIMEOUT: u32 = 258;

fn main() {
    let mut args = std::env::args().skip(1);
    let mut target_pid: Option<u32> = None;
    let mut target_name: Option<String> = None;
    let mut dll: Option<String> = None;
    let mut watch: u64 = 15;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pid" => target_pid = args.next().and_then(|v| v.parse().ok()),
            "--name" => target_name = args.next(),
            "--wait" => watch = args.next().and_then(|v| v.parse().ok()).unwrap_or(15),
            "--no-wait" => watch = 0,
            "--help" | "-h" => {
                usage();
                std::process::exit(0);
            }
            other if dll.is_none() => dll = Some(other.to_string()),
            other => {
                eprintln!("unexpected argument {other}");
                usage();
                std::process::exit(2);
            }
        }
    }

    let Some(dll) = dll else {
        usage();
        std::process::exit(2);
    };
    let dll_path = match std::fs::canonicalize(&dll) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("cannot find {dll}: {e}");
            std::process::exit(2);
        }
    };

    let pid = match (target_pid, &target_name) {
        (Some(pid), _) => pid,
        (None, Some(name)) => match find_pid_by_name(name) {
            Some(pid) => pid,
            None => {
                eprintln!("no process named {name} is running");
                std::process::exit(1);
            }
        },
        (None, None) => {
            eprintln!("give --pid or --name");
            usage();
            std::process::exit(2);
        }
    };

    match inject(pid, &dll_path) {
        Ok(report) => println!("{report}"),
        Err(e) => {
            eprintln!("injection failed: {e}");
            std::process::exit(1);
        }
    }

    // The report the DLL printed is written inside the target process, so the
    // only way to see it from here is the log file it writes to, which is on
    // this machine either way. Printing what the hook said after the inject is
    // the difference between "the call returned" and "the hook came up".
    if watch > 0 {
        watch_log(watch);
    }
}

/// Where the hook writes, mirrored from `nukevoice_hook::log_path` because a
/// binary crate cannot import the cdylib's internals.
fn log_path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("nukevoice").join("nukevoice.log")
}

/// Follow the log for up to `seconds`, printing whatever appears, and stop early
/// once the hook has written its report line.
///
/// This is a convenience, not a proof: it reads a file. What it does prove is
/// that the injected code reached the point where it logs, which is exactly the
/// question a user has after a silent inject.
fn watch_log(seconds: u64) {
    let path = log_path();
    println!("\nwatching {} for up to {seconds}s", path.display());
    let mut offset = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        if let Ok(bytes) = std::fs::read(&path) {
            if bytes.len() as u64 > offset {
                let fresh = String::from_utf8_lossy(&bytes[offset as usize..]).to_string();
                offset = bytes.len() as u64;
                for line in fresh.lines() {
                    println!("  {line}");
                    if line.contains("nukevoice-hook:") {
                        return;
                    }
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            println!("  (no report line yet - the voice module may not be loaded; join a call and run with --wait 120)");
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
}

fn usage() {
    eprintln!(
        "usage:\n  nukevoice-inject --name Discord.exe <path to nukevoice_hook.dll>\n  nukevoice-inject --pid <pid> <path to nukevoice_hook.dll>\n\noptions:\n  --wait <seconds>  follow the log for this long after injecting (default 15)\n  --no-wait         inject and exit without reading the log"
    );
}

/// Process image name, e.g. `Discord.exe`, compared case-insensitively.
fn find_pid_by_name(wanted: &str) -> Option<u32> {
    let mut ids = vec![0u32; 8192];
    let mut needed = 0u32;
    let ok = unsafe {
        EnumProcesses(
            ids.as_mut_ptr(),
            (ids.len() * 4) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let count = (needed as usize / 4).min(ids.len());
    for &pid in &ids[..count] {
        if pid == 0 {
            continue;
        }
        let handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
        if handle.is_null() {
            continue;
        }
        let mut buffer = [0u16; 512];
        let mut size = buffer.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut size) };
        unsafe {
            CloseHandle(handle);
        }
        if ok == 0 {
            continue;
        }
        let path = String::from_utf16_lossy(&buffer[..size as usize]);
        let file = Path::new(&path)
            .file_name()
            .and_then(OsStr::to_str)
            .unwrap_or("");
        if file.eq_ignore_ascii_case(wanted) {
            return Some(pid);
        }
    }
    None
}

/// Where `nukevoice_start` lives inside the DLL, as an RVA, read from the file.
fn start_export_rva(dll: &Path) -> Result<u32, String> {
    let bytes = std::fs::read(dll).map_err(|e| format!("cannot read {}: {e}", dll.display()))?;
    let pe = Pe::parse(&bytes).map_err(|e| format!("{} is not a PE: {e}", dll.display()))?;
    let exports = Exports::parse(&pe).map_err(|e| format!("export table: {e}"))?;
    exports
        .by_name("nukevoice_start")
        .map(|e| e.rva)
        .ok_or_else(|| "the DLL does not export nukevoice_start".to_string())
}

/// The module's load address in the target, matched by file name.
fn module_base_in(process: *mut c_void, dll: &Path) -> Option<*mut c_void> {
    let wanted = dll.file_name()?.to_string_lossy().to_lowercase();
    let mut modules = vec![std::ptr::null_mut::<c_void>(); 1024];
    let mut needed = 0u32;
    let ok = unsafe {
        EnumProcessModules(
            process,
            modules.as_mut_ptr(),
            (modules.len() * std::mem::size_of::<*mut c_void>()) as u32,
            &mut needed,
        )
    };
    if ok == 0 {
        return None;
    }
    let count = (needed as usize / std::mem::size_of::<*mut c_void>()).min(modules.len());
    for &module in &modules[..count] {
        let mut buffer = [0u16; 260];
        let len = unsafe { GetModuleBaseNameW(process, module, buffer.as_mut_ptr(), buffer.len() as u32) };
        if len == 0 {
            continue;
        }
        let name = String::from_utf16_lossy(&buffer[..len as usize]).to_lowercase();
        if name == wanted {
            return Some(module);
        }
    }
    None
}

fn inject(pid: u32, dll: &Path) -> Result<String, String> {
    let rva = start_export_rva(dll)?;

    let host = dll
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| Path::new(".").to_path_buf());
    // An absolute path so the target's working directory is irrelevant.
    let dll_wide: Vec<u16> = dll.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let dll_bytes = dll_wide.len() * 2;

    let process = unsafe {
        OpenProcess(
            PROCESS_CREATE_THREAD
                | PROCESS_QUERY_INFORMATION
                | PROCESS_VM_OPERATION
                | PROCESS_VM_WRITE
                | PROCESS_VM_READ,
            0,
            pid,
        )
    };
    if process.is_null() {
        return Err(format!(
            "OpenProcess({pid}) failed - run elevated if Discord is elevated"
        ));
    }

    let remote = unsafe {
        VirtualAllocEx(
            process,
            std::ptr::null_mut(),
            dll_bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        )
    };
    if remote.is_null() {
        unsafe { CloseHandle(process) };
        return Err("VirtualAllocEx failed".to_string());
    }

    let mut written = 0usize;
    let ok = unsafe {
        WriteProcessMemory(
            process,
            remote,
            dll_wide.as_ptr() as *const c_void,
            dll_bytes,
            &mut written,
        )
    };
    if ok == 0 || written != dll_bytes {
        unsafe {
            VirtualFreeEx(process, remote, 0, MEM_RELEASE);
            CloseHandle(process);
        }
        return Err("WriteProcessMemory failed".to_string());
    }

    let load_library = unsafe { GetProcAddress(GetModuleHandleW(w!("kernel32.dll").as_ptr()), b"LoadLibraryW\0".as_ptr()) };
    if load_library.is_null() {
        return Err("could not resolve LoadLibraryW".to_string());
    }

    let thread = unsafe {
        CreateRemoteThread(process, std::ptr::null_mut(), 0, load_library as *const c_void, remote, 0, std::ptr::null_mut())
    };
    if thread.is_null() {
        return Err("CreateRemoteThread(LoadLibraryW) failed".to_string());
    }
    unsafe {
        WaitForSingleObject(thread, INFINITE);
        CloseHandle(thread);
    }

    // The DLL is loaded; find where.
    let base = module_base_in(process, dll)
        .ok_or_else(|| format!("{} is not loaded in {pid} - LoadLibrary may have failed", dll.display()))?;
    let start = (base as usize).wrapping_add(rva as usize) as *const c_void;

    let thread = unsafe {
        CreateRemoteThread(process, std::ptr::null_mut(), 0, start, std::ptr::null_mut(), 0, std::ptr::null_mut())
    };
    if thread.is_null() {
        return Err("CreateRemoteThread(nukevoice_start) failed".to_string());
    }
    unsafe {
        let waited = WaitForSingleObject(thread, START_RETURN_MS);
        CloseHandle(thread);
        if waited == WAIT_TIMEOUT {
            return Err(format!(
                "{dll} loaded and nukevoice_start was called at {start:p}, but it did not return within {}s - \
                 an older DLL blocks its remote thread, so close {pid} and use the current build",
                START_RETURN_MS / 1000,
                dll = dll.display()
            ));
        }
    }

    unsafe {
        VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        CloseHandle(process);
    }

    Ok(format!(
        "loaded {} into pid {pid} at {base:p}; nukevoice_start at {start:p} returned and its worker is watching for the voice module\nlog: %LOCALAPPDATA%\\nukevoice\\nukevoice.log\n(host dir {})",
        dll.file_name().unwrap_or_default().to_string_lossy(),
        host.display()
    ))
}
