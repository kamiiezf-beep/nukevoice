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
    let mut cloak: Option<String> = None;
    let mut watch: u64 = 15;
    let mut voice = false;
    let mut patch_voice = false;
    let mut wait_module: u64 = 300;
    let mut list = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--pid" => target_pid = args.next().and_then(|v| v.parse().ok()),
            "--name" => target_name = args.next(),
            "--wait" => watch = args.next().and_then(|v| v.parse().ok()).unwrap_or(15),
            "--no-wait" => watch = 0,
            "--voice" => voice = true,
            "--patch-voice" => patch_voice = true,
            "--wait-module" => {
                wait_module = args.next().and_then(|v| v.parse().ok()).unwrap_or(300)
            }
            "--list" => list = true,
            "--cloak" => cloak = args.next(),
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

    if patch_voice {
        match patch_voice_wrapper() {
            Ok(report) => println!("{report}"),
            Err(e) => {
                eprintln!("voice wrapper patch failed: {e}");
                // Patching is preparatory. When it is the only thing asked for, a
                // failure is the exit code; when a DLL is still on the command
                // line, the injection is attempted anyway and says its own piece.
                if dll.is_none() && target_pid.is_none() && !voice {
                    std::process::exit(1);
                }
            }
        }
        if dll.is_none() && target_pid.is_none() && !voice {
            return;
        }
    }

    // `--voice` on its own means "the Discord renderer that owns the call".
    let name = match (&target_name, voice) {
        (Some(name), _) => Some(name.clone()),
        (None, true) if target_pid.is_none() => Some("Discord.exe".to_string()),
        _ => None,
    };

    if list {
        let wanted = name.clone().unwrap_or_else(|| "Discord.exe".to_string());
        let pids = find_pids_by_name(&wanted);
        if pids.is_empty() {
            eprintln!("no process named {wanted} is running");
            std::process::exit(1);
        }
        println!("{:<8}{:<8}{}", "pid", "voice", "process");
        for pid in pids {
            println!(
                "{:<8}{:<8}{}",
                pid,
                if has_module(pid, VOICE_MODULE) { "yes" } else { "-" },
                wanted
            );
        }
        return;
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

    let pid = match resolve_target(target_pid, name.as_deref(), voice, wait_module) {
        Ok(pid) => pid,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };

    let host = dll_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| Path::new(".").to_path_buf());

    // The hook first, always. The cloak is what hides the hook, so injecting it
    // before the thing it hides would leave a window where the cloak has run and
    // the hook has not.
    match inject(
        pid,
        &dll_path,
        "nukevoice_start",
        " and its worker is watching for the voice module",
    ) {
        Ok(report) => println!("{report}"),
        Err(e) => {
            eprintln!("injection failed: {e}");
            std::process::exit(1);
        }
    }

    if let Some(cloak) = cloak {
        let cloak_path = match std::fs::canonicalize(&cloak) {
            Ok(p) => p,
            Err(e) => {
                eprintln!("cannot find {cloak}: {e}");
                std::process::exit(2);
            }
        };
        match inject(
            pid,
            &cloak_path,
            "nukevoice_cloak",
            " and its worker is unlinking the module list",
        ) {
            Ok(report) => println!("{report}"),
            Err(e) => {
                // Not fatal: the hook is already in and working. Say what happened
                // rather than leaving a half-injected process looking clean.
                eprintln!("cloak failed (the hook is still installed): {e}");
            }
        }
    }

    println!("log: %LOCALAPPDATA%\\nukevoice\\nukevoice.log");
    println!("(host dir {})", host.display());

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

/// Rewrite the voice engine's JavaScript wrapper so the speaking callbacks are
/// never handed to the addon while `stealth.off` is absent.
///
/// # Why the wrapper and not the addon
///
/// The addon registers `VoiceConnection` inside `napi_register_module_v1`, which
/// runs when the renderer requires `discord_voice.node` - long before any
/// injector can attach. Detouring the registration after the fact is a hook on a
/// call that has already happened, and V8 copied the method pointers into its
/// function templates at that moment, so editing the descriptors afterwards
/// changes nothing. The wrapper is the one layer that is still plain text and
/// still evaluated per launch.
///
/// The patch is idempotent, keeps a `.nukevoice-orig` backup, and reads the
/// marker file on every call so the panel's toggle is live for the next
/// connection instead of requiring a reinstall.
fn patch_voice_wrapper() -> Result<String, String> {
    let local = std::env::var("LOCALAPPDATA").map_err(|_| "LOCALAPPDATA is not set".to_string())?;
    let discord = Path::new(&local).join("Discord");
    let app = newest_app_dir(&discord)
        .ok_or_else(|| format!("no app-* directory under {}", discord.display()))?;
    let modules = app.join("modules");
    let entries = std::fs::read_dir(&modules)
        .map_err(|e| format!("cannot list {}: {e}", modules.display()))?;
    let wrapper = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(|name| name.starts_with("discord_voice"))
                .unwrap_or(false)
        })
        .map(|path| path.join("discord_voice").join("index.js"))
        .find(|path| path.is_file())
        .ok_or_else(|| format!("no discord_voice wrapper under {}", modules.display()))?;

    let source = std::fs::read_to_string(&wrapper)
        .map_err(|e| format!("cannot read {}: {e}", wrapper.display()))?;
    if source.contains("/* nukevoice-stealth */") && source.contains("__nukevoiceNote") {
        return Ok(format!(
            "voice wrapper already patched: {}",
            wrapper.display()
        ));
    }
    let backup = wrapper.with_extension("js.nukevoice-orig");
    // An earlier patch without the evidence line is upgraded from the backup,
    // because the speaking bindings in the live file were already rewritten and
    // matching them again would find guarded lines instead of the originals.
    let base = if source.contains("/* nukevoice-stealth */") {
        std::fs::read_to_string(&backup)
            .map_err(|e| format!("cannot read {} for upgrade: {e}", backup.display()))?
    } else {
        source
    };
    let patched =
        apply_stealth_patch(&base).map_err(|e| format!("{}: {e}", wrapper.display()))?;
    if !backup.exists() {
        std::fs::write(&backup, &base)
            .map_err(|e| format!("cannot write {}: {e}", backup.display()))?;
    }
    std::fs::write(&wrapper, patched)
        .map_err(|e| format!("cannot write {}: {e}", wrapper.display()))?;
    Ok(format!(
        "voice wrapper patched: {} (backup {})",
        wrapper.display(),
        backup.display()
    ))
}

/// Pick the newest `app-<version>` directory by the numeric parts of its name.
fn newest_app_dir(discord: &Path) -> Option<std::path::PathBuf> {
    let entries = std::fs::read_dir(discord).ok()?;
    let mut best: Option<(Vec<u32>, std::path::PathBuf)> = None;
    for entry in entries.filter_map(|entry| entry.ok()) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let Some(rest) = name.strip_prefix("app-") else {
            continue;
        };
        let version: Vec<u32> = rest
            .split('.')
            .map(|part| part.parse::<u32>().unwrap_or(0))
            .collect();
        if best
            .as_ref()
            .map(|(best, _)| version > *best)
            .unwrap_or(true)
        {
            best = Some((version, path));
        }
    }
    best.map(|(_, path)| path)
}

/// The textual patch itself, split out so it can be tested without a Discord
/// install.
fn apply_stealth_patch(source: &str) -> Result<String, String> {
    const HELPER: &str = "/* nukevoice-stealth */\n\
const __nukevoiceStealth = () => {\n\
    try {\n\
        return !fs.existsSync(path.join(process.env.LOCALAPPDATA || '', 'nukevoice', 'stealth.off'));\n\
    } catch (error) {\n\
        return false;\n\
    }\n\
};\n\
let __nukevoiceNoted = false;\n\
const __nukevoiceNote = () => {\n\
    if (__nukevoiceNoted) return;\n\
    __nukevoiceNoted = true;\n\
    try {\n\
        fs.appendFileSync(path.join(process.env.LOCALAPPDATA || '', 'nukevoice', 'stealth.log'), new Date().toISOString() + ' stealth speaking: callbacks withheld\\n');\n\
    } catch (error) {\n\
    }\n\
};\n";

    let mut out = String::with_capacity(source.len() + HELPER.len() + 256);
    let mut helper_written = false;
    let mut plain = 0;
    let mut muted = 0;

    for line in source.split_inclusive('\n') {
        if !helper_written && line.contains("const path = require('path');") {
            out.push_str(line);
            out.push('\n');
            out.push_str(HELPER);
            helper_written = true;
            continue;
        }

        let indent: String = line
            .chars()
            .take_while(|c| *c == ' ' || *c == '\t')
            .collect();
        let trimmed = line.trim_end();

        if trimmed.contains("setOnSpeakingCallback:")
            && trimmed.contains("instance.setOnSpeakingCallback")
        {
            out.push_str(&format!(
                "{indent}setOnSpeakingCallback: (callback) => {{ if (__nukevoiceStealth()) {{ __nukevoiceNote(); return; }} instance.setOnSpeakingCallback(callback); }},\n"
            ));
            plain += 1;
            continue;
        }
        if trimmed.contains("setOnSpeakingWhileMutedCallback:")
            && trimmed.contains("instance.setOnSpeakingWhileMutedCallback")
        {
            out.push_str(&format!(
                "{indent}setOnSpeakingWhileMutedCallback: (callback) => {{ if (__nukevoiceStealth()) {{ __nukevoiceNote(); return; }} instance.setOnSpeakingWhileMutedCallback(callback); }},\n"
            ));
            muted += 1;
            continue;
        }
        out.push_str(line);
    }

    if !helper_written {
        return Err("the path import was not found; this wrapper does not look like index.js".into());
    }
    if plain != 1 || muted != 1 {
        return Err(format!(
            "expected one of each speaking binding, found {plain} plain and {muted} muted"
        ));
    }
    Ok(out)
}

fn usage() {
    eprintln!(
        "usage:\n\
         \x20 nukevoice-inject --voice [--wait-module <seconds>] <path to nukevoice_hook.dll>\n\
         \x20 nukevoice-inject --name <process.exe> [--voice] <path to nukevoice_hook.dll>\n\
         \x20 nukevoice-inject --pid <pid> [--voice] <path to nukevoice_hook.dll>\n\
         \x20 nukevoice-inject --voice <path to nukevoice_hook.dll> --cloak <path to nukevoice_cloak.dll>\n\
         \x20 nukevoice-inject --list [--name <process.exe>]\n\
         \x20 nukevoice-inject --patch-voice\n\
         \n\
         options:\n\
         \x20 --voice            target the process that has discord_voice.node loaded\n\
         \x20                    (with no --name or --pid, that means Discord.exe)\n\
         \x20 --cloak <path>     also load nukevoice_cloak.dll and call nukevoice_cloak, which\n\
         \x20                    takes the hook out of the loader's module list\n\
         \x20 --patch-voice      rewrite the voice wrapper so stealth speaking survives a\n\
         \x20                    renderer restart; run it before launching Discord\n\
         \x20 --wait-module <s>  how long --voice waits for a call to start (default 300)\n\
         \x20 --list             show matching processes and whether each has the voice module\n\
         \x20 --wait <seconds>   follow the log for this long after injecting (default 15)\n\
         \x20 --no-wait          inject and exit without reading the log"
    );
}

/// The module that only exists once the voice engine is up.
const VOICE_MODULE: &str = "discord_voice.node";

/// Decide which pid to inject into, and say so when the choice is not obvious.
///
/// Discord runs five processes with the same image name and only the renderer
/// that owns a call has `discord_voice.node`. Picking the first match works
/// exactly once out of five, and the failure is silent for half an hour: the
/// hook installs, finds no module, and exits its wait loop. `--voice` is the
/// answer, and it waits, because joining a call is something the user does after
/// running the command, not before.
fn resolve_target(
    pid: Option<u32>,
    name: Option<&str>,
    voice: bool,
    wait_module: u64,
) -> Result<u32, String> {
    if let Some(pid) = pid {
        if !voice {
            return Ok(pid);
        }
        return wait_for_voice(Some(pid), None, wait_module);
    }
    let Some(name) = name else {
        return Err("give --pid, --name, or --voice".to_string());
    };
    let pids = find_pids_by_name(name);
    if pids.is_empty() {
        return Err(format!("no process named {name} is running"));
    }
    if !voice {
        if pids.len() > 1 {
            eprintln!(
                "warning: {} processes named {name}; using pid {}. \
                 --voice targets the one that owns the call, --list shows them",
                pids.len(),
                pids[0]
            );
        }
        return Ok(pids[0]);
    }
    wait_for_voice(None, Some(name), wait_module)
}

/// Poll until a process has the voice module, then return its pid.
///
/// `explicit` pins one pid; `name` re-enumerates each round, because Discord
/// starts renderers lazily and replaces them between calls.
fn wait_for_voice(explicit: Option<u32>, name: Option<&str>, wait_module: u64) -> Result<u32, String> {
    let start = std::time::Instant::now();
    let budget = std::time::Duration::from_secs(wait_module);
    let mut announced = false;
    loop {
        let candidates: Vec<u32> = match (explicit, name) {
            (Some(pid), _) => vec![pid],
            (None, Some(name)) => find_pids_by_name(name),
            (None, None) => Vec::new(),
        };
        for pid in &candidates {
            if has_module(*pid, VOICE_MODULE) {
                eprintln!("voice module found in pid {pid}");
                return Ok(*pid);
            }
        }
        if !announced {
            match (explicit, name) {
                (Some(pid), _) => eprintln!(
                    "pid {pid} does not have {VOICE_MODULE} loaded; waiting up to {wait_module}s \
                     (join a voice channel)"
                ),
                (_, Some(name)) => eprintln!(
                    "no {name} process has {VOICE_MODULE} yet; waiting up to {wait_module}s \
                     (join a voice channel)"
                ),
                _ => {}
            }
            announced = true;
        }
        if start.elapsed() >= budget {
            return Err(format!(
                "gave up after {wait_module}s: no process had {VOICE_MODULE} loaded. \
                 Join a voice channel and try again, or raise --wait-module."
            ));
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

/// Every pid whose image name matches, case-insensitively.
fn find_pids_by_name(wanted: &str) -> Vec<u32> {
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
        return Vec::new();
    }
    let mut out = Vec::new();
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
            out.push(pid);
        }
    }
    out
}

/// Does this pid have the module loaded right now?
///
/// A process we cannot open counts as "no": the answer is used to choose a
/// target, and injecting into something we cannot inspect is not a choice worth
/// making.
fn has_module(pid: u32, wanted: &str) -> bool {
    let handle = unsafe { OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, 0, pid) };
    if handle.is_null() {
        return false;
    }
    let found = module_named(handle, wanted).is_some();
    unsafe {
        CloseHandle(handle);
    }
    found
}

/// Where `nukevoice_start` lives inside the DLL, as an RVA, read from the file.
fn start_export_rva(dll: &Path, entry: &str) -> Result<u32, String> {
    let bytes = std::fs::read(dll).map_err(|e| format!("cannot read {}: {e}", dll.display()))?;
    let pe = Pe::parse(&bytes).map_err(|e| format!("{} is not a PE: {e}", dll.display()))?;
    let exports = Exports::parse(&pe).map_err(|e| format!("export table: {e}"))?;
    exports
        .by_name(entry)
        .map(|e| e.rva)
        .ok_or_else(|| format!("{} does not export {entry}", dll.display()))
}

/// The module's load address in the target, matched by file name.
fn module_base_in(process: *mut c_void, dll: &Path) -> Option<*mut c_void> {
    let wanted = dll.file_name()?.to_string_lossy().to_string();
    module_named(process, &wanted)
}

/// The base address of a module by file name, or `None`.
///
/// Both the "which process owns the call" question and the "where did the DLL
/// land" question are this one loop, so they cannot disagree about what a loaded
/// module looks like.
fn module_named(process: *mut c_void, wanted: &str) -> Option<*mut c_void> {
    let wanted = wanted.to_lowercase();
    let mut modules = vec![std::ptr::null_mut::<c_void>(); 2048];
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

/// Load one DLL into `pid` and call its entry point.
///
/// `entry` is the export name and `tail` is the clause that follows "returned" in
/// the report, because the two DLLs do different things and a shared sentence for
/// both would be wrong for one of them.
fn inject(pid: u32, dll: &Path, entry: &str, tail: &str) -> Result<String, String> {
    let rva = start_export_rva(dll, entry)?;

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
        return Err(format!("CreateRemoteThread({entry}) failed"));
    }
    unsafe {
        let waited = WaitForSingleObject(thread, START_RETURN_MS);
        CloseHandle(thread);
        if waited == WAIT_TIMEOUT {
            return Err(format!(
                "{dll} loaded and {entry} was called at {start:p}, but it did not return within {}s - \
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
        "loaded {} into pid {pid} at {base:p}; {entry} at {start:p} returned{tail}",
        dll.file_name().unwrap_or_default().to_string_lossy(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WRAPPER: &str = "const fs = require('fs');
const path = require('path');
function bind(instance) {
    return {
        setOnSpeakingCallback: (callback) => instance.setOnSpeakingCallback(callback),
        setOnSpeakingWhileMutedCallback: (callback) => instance.setOnSpeakingWhileMutedCallback(callback),
        setOnVoiceCallback: (callback) => instance.setOnVoiceCallback(callback),
    };
}
";

    #[test]
    fn the_patch_guards_both_speaking_bindings() {
        let patched = apply_stealth_patch(WRAPPER).expect("the wrapper should match");
        assert!(patched.contains("/* nukevoice-stealth */"));
        assert!(patched.contains("__nukevoiceNote(); return; } instance.setOnSpeakingCallback(callback)"));
        assert!(patched.contains(
            "__nukevoiceNote(); return; } instance.setOnSpeakingWhileMutedCallback(callback)"
        ));
        // Everything else is left exactly as it was.
        assert!(patched.contains("setOnVoiceCallback: (callback) => instance.setOnVoiceCallback(callback),"));
    }

    #[test]
    fn a_wrapper_without_the_bindings_is_refused() {
        let error = apply_stealth_patch("const fs = require('fs');\n").unwrap_err();
        assert!(error.contains("path import"));
        let error = apply_stealth_patch("const path = require('path');\n").unwrap_err();
        assert!(error.contains("speaking binding"));
    }
}