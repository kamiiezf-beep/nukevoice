//! The cloak: take this DLL out of the loader's module list.
//!
//! # Why this is not a hook
//!
//! The usual way to make a module invisible is to hook every API that walks
//! the module list. That works, but it installs detours into another process'
//! search paths and every one of those detours has to be re-entrancy-safe, or
//! the hook starts calling itself.
//!
//! Every one of those enumerators - `K32EnumProcessModules`, `EnumProcessModulesEx`,
//! `CreateToolhelp32Snapshot`, `GetModuleHandleW`, `GetProcAddress` by module -
//! reads the same three linked lists hanging off `PEB_LDR_DATA`. Unlink this
//! module's entry from those lists and all of them stop seeing it at once, with
//! nothing installed and nothing to recurse into.
//!
//! # What it costs
//!
//! After the unlink this DLL can no longer find itself: `GetModuleHandleW` on its
//! own name returns null and `GetModuleFileNameW` on its base fails. So the base
//! is cached in `DllMain` before anything else runs, and nothing in here ever
//! needs to look itself up again.
//!
//! The PE headers are zeroed afterwards for the same reason - a scan looking for
//! an `MZ` signature in a committed image region finds four kilobytes of zeros -
//! which also means this DLL's export table is gone from memory once the cloak has
//! run. That is deliberate: the export was called before the wipe.
//!
//! # The loader lock
//!
//! Writing to the PEB lists while the loader is loading something else is a data
//! race on a doubly-linked list, and the failure mode is a corrupted list in
//! somebody else's process. So the unlink happens under `LdrLockLoaderLock`, on
//! `ntdll`'s own terms, the way the loader itself does it. That is the one piece
//! of this file that is not optional.
//!
//! # The boundary, stated plainly
//!
//! This defeats every enumerator that walks the PEB, which is every documented
//! Windows API and every JS-side check Discord can reach. It does not defeat a
//! driver walking the VAD, because the image is still genuinely mapped - that
//! fight needs `NtQueryVirtualMemory` hooked, and nothing in Discord ships that.
//! Pretending otherwise would be the kind of claim this project does not make.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// `PEB.Ldr`, x64.
const PEB_LDR: usize = 0x18;
/// `PEB_LDR_DATA.InLoadOrderModuleList`, x64.
const LDR_IN_LOAD_ORDER: usize = 0x10;
/// `LDR_DATA_TABLE_ENTRY.DllBase`, measured from the start of the entry, which is
/// also where `InLoadOrderLinks` sits.
const ENTRY_DLL_BASE: usize = 0x30;
/// `LDR_DATA_TABLE_ENTRY.InMemoryOrderLinks`.
const ENTRY_IN_MEMORY_ORDER: usize = 0x10;
/// `LDR_DATA_TABLE_ENTRY.InInitializationOrderLinks`.
const ENTRY_IN_INIT_ORDER: usize = 0x20;
/// `LDR_DATA_TABLE_ENTRY.BaseDllName.Length`, in bytes.
const ENTRY_NAME_LENGTH: usize = 0x58;
/// `LDR_DATA_TABLE_ENTRY.BaseDllName.Buffer`, a `*const u16`.
const ENTRY_NAME_BUFFER: usize = 0x60;

/// A ring that is corrupt can loop forever. Real processes have a few hundred
/// modules; four thousand is not a limit anybody reaches, it is a way for a
/// broken walk to stop instead of hanging Discord.
const MAX_MODULES: usize = 4096;

/// `PAGE_READONLY`. The header page is left readable and boring rather than
/// unreadable: a guard page inside Discord's own process turns a scanner's read
/// into an access violation, and crashing the client is a worse outcome than
/// being seen.
const PAGE_READONLY: u32 = 0x02;
const PAGE_READWRITE: u32 = 0x04;

#[repr(C)]
#[derive(Clone, Copy)]
struct ListEntry {
    flink: *mut ListEntry,
    blink: *mut ListEntry,
}

impl ListEntry {
    /// Test-only: the real entries come from the loader, which fills these in.
    #[cfg(test)]
    fn empty() -> Self {
        Self {
            flink: std::ptr::null_mut(),
            blink: std::ptr::null_mut(),
        }
    }
}

// ---------------------------------------------------------------------------
// Win32
// ---------------------------------------------------------------------------

#[link(name = "kernel32")]
extern "system" {
    fn GetTickCount64() -> u64;
    fn VirtualProtect(address: *mut c_void, size: usize, new: u32, old: *mut u32) -> i32;
}

#[link(name = "ntdll")]
extern "system" {
    fn LdrLockLoaderLock(flags: u32, disposition: *mut u32, cookie: *mut usize) -> i32;
    fn LdrUnlockLoaderLock(flags: u32, cookie: usize) -> i32;
}

/// The process environment block.
///
/// `gs:[0x60]` is the x64 constant. There is a documented route through
/// `NtQueryInformationProcess(ProcessBasicInformation)`, but that returns the same
/// pointer after a syscall and a struct unpack, and a syscall inside a DLL that is
/// about to unlink itself from the loader is a needless opportunity for the loader
/// to be doing something else when we arrive.
#[cfg(target_arch = "x86_64")]
unsafe fn peb() -> *const u8 {
    let value: *const u8;
    std::arch::asm!("mov {}, gs:[0x60]", out(reg) value, options(nostack, preserves_flags));
    value
}

// ---------------------------------------------------------------------------
// The list operations
// ---------------------------------------------------------------------------

/// Take `node` out of the ring it is in.
///
/// `next.blink = prev; prev.flink = next` is the whole operation. The extra step
/// is making the removed node point at itself, for two reasons: a second call
/// becomes a no-op instead of splicing a hole, and anything still holding the raw
/// pointer walks a one-node ring rather than into freed neighbours.
unsafe fn unlink(node: *mut ListEntry) {
    if node.is_null() {
        return;
    }
    let next = (*node).flink;
    let prev = (*node).blink;
    if next.is_null() || prev.is_null() {
        return;
    }
    // Already unlinked. The PEB list always contains at least the executable, so
    // a real module entry is never a one-node ring - if this node points at
    // itself, it is because this function put it there.
    if next == node {
        return;
    }
    (*next).blink = prev;
    (*prev).flink = next;
    (*node).flink = node;
    (*node).blink = node;
}

/// Walk the in-load-order list, handing each entry to `visit`.
///
/// `flink` is read *before* the visit so a callback that unlinks the current entry
/// cannot point the walk into a self-loop. The walk stops at the head rather than
/// at null, because the list is circular and a walk that waited for null would
/// never end.
unsafe fn each_entry(ldr: *const u8, mut visit: impl FnMut(*mut u8, usize, String)) {
    if ldr.is_null() {
        return;
    }
    let head = ldr.add(LDR_IN_LOAD_ORDER) as *mut ListEntry;
    let mut node = (*head).flink;
    let mut walked = 0;
    while node != head && !node.is_null() && walked < MAX_MODULES {
        let next = (*node).flink;
        let entry = node as *mut u8;
        let base = *(entry.add(ENTRY_DLL_BASE) as *const usize);
        visit(entry, base, entry_name(entry).unwrap_or_default());
        node = next;
        walked += 1;
    }
}

/// `BaseDllName` as a `String`, or `None` if the length is implausible.
///
/// The bound matters: a corrupt length here would read megabytes of whatever
/// follows the string, so a `UNICODE_STRING` longer than 260 characters - `MAX_PATH`
/// - is treated as damage and skipped rather than trusted.
unsafe fn entry_name(entry: *const u8) -> Option<String> {
    let length = *(entry.add(ENTRY_NAME_LENGTH) as *const u16) as usize;
    if length == 0 || length > 520 || length % 2 != 0 {
        return None;
    }
    let buffer = *(entry.add(ENTRY_NAME_BUFFER) as *const *const u16);
    if buffer.is_null() {
        return None;
    }
    let units = std::slice::from_raw_parts(buffer, length / 2);
    Some(String::from_utf16_lossy(units))
}

/// Take an entry out of all three lists.
///
/// The loader keeps the same module in three rings; removing it from one and not
/// the others leaves it visible through whichever enumerator uses the list that
/// was missed.
unsafe fn unlink_entry(entry: *mut u8) {
    unlink(entry as *mut ListEntry);
    unlink(entry.add(ENTRY_IN_MEMORY_ORDER) as *mut ListEntry);
    unlink(entry.add(ENTRY_IN_INIT_ORDER) as *mut ListEntry);
}

/// Which module names to take out of the list, besides this DLL itself.
///
/// Hiding only the cloak is pointless: the module a scanner notices is the hook.
/// `NUKEVOICE_CLOAK_HIDE` replaces the list, semicolon-separated, for a build with
/// a different DLL name.
fn hides() -> Vec<String> {
    match std::env::var("NUKEVOICE_CLOAK_HIDE") {
        Ok(value) if !value.trim().is_empty() => value
            .split(';')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect(),
        _ => vec!["nukevoice_hook.dll".to_string()],
    }
}

/// Zero the PE headers, so a signature scan over committed memory finds nothing.
///
/// `SizeOfHeaders` is read from the header itself before the wipe and rounded up
/// to a page. If it exceeds one page - which mingw never does, but MSVC can when
/// the section table is large - the whole span is wiped rather than the first
/// page and half a section table.
unsafe fn wipe_headers(base: *mut u8) -> Option<usize> {
    let e_lfanew = *(base.add(0x3C) as *const i32);
    if e_lfanew <= 0 || e_lfanew > 0x1000 {
        return None;
    }
    let nt = base.add(e_lfanew as usize);
    // OptionalHeader.SizeOfHeaders: PE32+ header is 0x18 bytes after the signature,
    // then 0x3C into the optional header.
    let size_of_headers = *(nt.add(0x18 + 0x3C) as *const u32) as usize;
    if size_of_headers == 0 || size_of_headers > 0x10_000 {
        return None;
    }
    let span = (size_of_headers + 0xFFF) & !0xFFF;

    let mut old = 0u32;
    if VirtualProtect(base as *mut c_void, span, PAGE_READWRITE, &mut old) == 0 {
        return None;
    }
    std::ptr::write_bytes(base, 0, span);
    // Readable rather than inaccessible: a guard page here faults inside Discord.
    let _ = VirtualProtect(base as *mut c_void, span, PAGE_READONLY, &mut old);
    Some(span)
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

/// This DLL's load address, captured in `DllMain` and never asked for again.
static BASE: AtomicUsize = AtomicUsize::new(0);
/// One cloak per process. A second injection unlinks a self-loop, which the guard
/// in `unlink` already makes safe, but this stops the worker from spawning twice.
static STARTED: AtomicBool = AtomicBool::new(false);
/// Milliseconds since the process started, low 32 bits, set in `DllMain`.
static ATTACHED_AT: AtomicUsize = AtomicUsize::new(0);

fn log_path() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("nukevoice").join("nukevoice.log")
}

/// The same file the hook and the injector write to, tagged so `--wait` shows
/// both halves of an injection in the order they happened.
fn log(message: &str) {
    use std::io::Write;
    let path = log_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        // One write, for the same reason the hook's log does one write: two
        // threads and two DLLs append to this file, and a split line interleaves.
        let line = format!("[{}] cloak: {message}\n", std::process::id());
        let _ = file.write_all(line.as_bytes());
    }
}

fn run() {
    let base = BASE.load(Ordering::Acquire);
    if base == 0 {
        log("no base address - DllMain did not run, nothing unlinked");
        STARTED.store(false, Ordering::Release);
        return;
    }
    log(&format!("attached at {base:#x}"));

    let wanted = hides();
    log(&format!("hiding: {} plus this DLL", wanted.join(", ")));

    let mut removed: Vec<(String, usize)> = Vec::new();
    let mut own_found = false;

    unsafe {
        let peb = peb();
        if peb.is_null() {
            log("PEB unreadable, nothing unlinked");
            STARTED.store(false, Ordering::Release);
            return;
        }
        let ldr = *(peb.add(PEB_LDR) as *const *const u8);
        if ldr.is_null() {
            log("PEB_LDR_DATA unreadable, nothing unlinked");
            STARTED.store(false, Ordering::Release);
            return;
        }

        // The loader is the only writer to these lists, so the same lock it takes
        // is the only correct way to be a writer too.
        let mut cookie = 0usize;
        let mut disposition = 0u32;
        let locked = LdrLockLoaderLock(0, &mut disposition, &mut cookie) >= 0;
        if !locked {
            log("could not take the loader lock, nothing unlinked");
            STARTED.store(false, Ordering::Release);
            return;
        }

        // Collected inside the lock and logged outside it: writing a file while
        // holding the loader lock is how a DLL deadlocks a process that is trying
        // to load the thing the log write touches.
        each_entry(ldr, |entry, dll_base, name| {
            let ours = dll_base == base;
            let named = wanted.iter().any(|want| name.eq_ignore_ascii_case(want));
            if ours || named {
                unlink_entry(entry);
                own_found |= ours;
                removed.push((name, dll_base));
            }
        });

        LdrUnlockLoaderLock(0, cookie);

        if !own_found {
            log(&format!("own base {base:#x} was not in the load list - already unlinked?"));
        }
        for (name, dll_base) in &removed {
            log(&format!("unlinked {name} at {dll_base:#x}"));
        }

        match wipe_headers(base as *mut u8) {
            Some(bytes) => log(&format!("own headers zeroed ({bytes} bytes)")),
            None => log("own headers left in place - SizeOfHeaders unreadable"),
        }
    }

    log(if removed.is_empty() {
        "done - nothing was unlinked"
    } else {
        "done"
    });
}

/// Unlink this DLL from the loader. Safe to call more than once.
///
/// Runs on a worker thread and returns immediately, the same contract as
/// `nukevoice_start`, so the injector's fixed wait covers both DLLs without
/// knowing which is which.
#[no_mangle]
pub extern "system" fn nukevoice_cloak() -> i32 {
    if STARTED.swap(true, Ordering::AcqRel) {
        log("already started");
        return 0;
    }
    log("nukevoice_cloak");
    match std::thread::Builder::new()
        .name("nukevoice-cloak".to_string())
        .spawn(run)
    {
        Ok(_) => 0,
        Err(e) => {
            log(&format!("worker did not start: {e}"));
            STARTED.store(false, Ordering::Release);
            1
        }
    }
}

// ---------------------------------------------------------------------------
// Entry
// ---------------------------------------------------------------------------

/// `DllMain` does exactly two things: remember the base and the tick count.
///
/// Both are atomic stores. No allocation, no file, no lock - `std::fs` and
/// `std::thread` under the loader lock is how a DLL deadlocks a process on load.
/// The real work waits for `nukevoice_cloak` to be called from a thread that is
/// not the loader's.
#[no_mangle]
pub extern "system" fn DllMain(module: *mut c_void, reason: u32, _reserved: *mut c_void) -> i32 {
    const DLL_PROCESS_ATTACH: u32 = 1;
    if reason == DLL_PROCESS_ATTACH {
        BASE.store(module as usize, Ordering::Release);
        ATTACHED_AT.store((unsafe { GetTickCount64() } & 0xFFFF_FFFF) as usize, Ordering::Release);
    }
    1
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// A ring of `count` nodes on the heap, returned as raw pointers.
    ///
    /// Boxed because the test needs stable addresses: a `Vec` that reallocates
    /// after the links are built would leave every `flink` dangling, and the test
    /// would be measuring the allocator rather than `unlink`.
    fn ring(count: usize) -> Vec<*mut ListEntry> {
        let nodes: Vec<ListEntry> = (0..count).map(|_| ListEntry::empty()).collect();
        let boxed = nodes.into_boxed_slice();
        let raw = Box::into_raw(boxed) as *mut ListEntry;
        for index in 0..count {
            unsafe {
                let node = raw.add(index);
                let next = raw.add((index + 1) % count);
                let prev = raw.add((index + count - 1) % count);
                (*node).flink = next;
                (*node).blink = prev;
            }
        }
        (0..count).map(|index| unsafe { raw.add(index) }).collect()
    }

    unsafe fn free_ring(nodes: &[*mut ListEntry]) {
        if nodes.is_empty() {
            return;
        }
        // The nodes were one allocation; freeing the first pointer frees all of
        // them, and the slice length is the count the box was built with.
        let slice = std::ptr::slice_from_raw_parts_mut(nodes[0], nodes.len());
        drop(Box::from_raw(slice));
    }

    #[test]
    fn unlinking_the_middle_leaves_the_others_joined() {
        let nodes = ring(3);
        unsafe {
            unlink(nodes[1]);
            assert_eq!((*nodes[0]).flink, nodes[2], "first must now point at third");
            assert_eq!((*nodes[2]).blink, nodes[0], "third must now point at first");
            assert_eq!((*nodes[1]).flink, nodes[1], "the removed node points at itself");
            assert_eq!((*nodes[1]).blink, nodes[1]);
            free_ring(&nodes);
        }
    }

    /// The second unlink is the one that corrupts a naive implementation: it would
    /// write `next.blink = prev` through a self-loop and splice the ring apart.
    #[test]
    fn unlinking_twice_is_a_no_op() {
        let nodes = ring(3);
        unsafe {
            unlink(nodes[1]);
            unlink(nodes[1]);
            unlink(nodes[1]);
            assert_eq!((*nodes[0]).flink, nodes[2]);
            assert_eq!((*nodes[2]).blink, nodes[0]);
            assert_eq!((*nodes[2]).flink, nodes[0], "the two-node ring must stay closed");
            assert_eq!((*nodes[0]).blink, nodes[2]);
            free_ring(&nodes);
        }
    }

    #[test]
    fn a_null_node_is_ignored() {
        unsafe {
            unlink(std::ptr::null_mut());
        }
    }

    /// Mirrors `LDR_DATA_TABLE_ENTRY` as far as `BaseDllName`, which is as far as
    /// the cloak reads.
    #[repr(C)]
    struct MirrorEntry {
        in_load_order: ListEntry,
        in_memory_order: ListEntry,
        in_init_order: ListEntry,
        dll_base: usize,
        entry_point: usize,
        size_of_image: usize,
        full_name_length: u16,
        full_name_maximum: u16,
        full_name_buffer: *const u16,
        base_name_length: u16,
        base_name_maximum: u16,
        base_name_buffer: *const u16,
    }

    /// The layout constants are the whole risk in this file: a field offset that
    /// drifted would unlink a random pointer in somebody else's process. This
    /// asserts them against the compiler's own offsets for the real shape.
    #[test]
    fn the_hardcoded_offsets_match_the_real_layout() {
        assert_eq!(std::mem::offset_of!(MirrorEntry, in_load_order), 0);
        assert_eq!(std::mem::offset_of!(MirrorEntry, in_memory_order), ENTRY_IN_MEMORY_ORDER);
        assert_eq!(std::mem::offset_of!(MirrorEntry, in_init_order), ENTRY_IN_INIT_ORDER);
        assert_eq!(std::mem::offset_of!(MirrorEntry, dll_base), ENTRY_DLL_BASE);
        assert_eq!(std::mem::offset_of!(MirrorEntry, base_name_length), ENTRY_NAME_LENGTH);
        assert_eq!(std::mem::offset_of!(MirrorEntry, base_name_buffer), ENTRY_NAME_BUFFER);
    }

    #[test]
    fn peb_offsets_match_the_documented_x64_layout() {
        // PEB_LDR_DATA starts with Length(4) + Initialized(4) + SsHandle(8) = 0x10,
        // so the first of the three module lists is at 0x10.
        assert_eq!(LDR_IN_LOAD_ORDER, 0x10);
        // The entry's three links are consecutive `LIST_ENTRY`s starting at zero,
        // which is why the walk returns the entry start and the other two are
        // reached by adding 0x10 and 0x20 to *that*, not to the ldr head.
        assert_eq!(ENTRY_IN_MEMORY_ORDER, 0x10);
        assert_eq!(ENTRY_IN_INIT_ORDER, 0x20);
        // DllBase sits immediately after the three links: 3 x 16 = 0x30.
        assert_eq!(ENTRY_DLL_BASE, 0x30);
        assert_eq!(
            ENTRY_DLL_BASE,
            ENTRY_IN_INIT_ORDER + std::mem::size_of::<ListEntry>()
        );
    }

    /// A ring of entries with names, wired the way the loader wires them, plus a
    /// head that is not one of the entries.
    struct Fake {
        ldr: Vec<u8>,
        names: Vec<Vec<u16>>,
        entries: *mut MirrorEntry,
        count: usize,
    }

    impl Fake {
        fn new(names: &[&str]) -> Self {
            let names: Vec<Vec<u16>> = names.iter().map(|n| n.encode_utf16().collect()).collect();
            let entries: Vec<MirrorEntry> = (0..names.len())
                .map(|index| MirrorEntry {
                    in_load_order: ListEntry::empty(),
                    in_memory_order: ListEntry::empty(),
                    in_init_order: ListEntry::empty(),
                    dll_base: 0x1000 * (index + 1),
                    entry_point: 0,
                    size_of_image: 0,
                    full_name_length: 0,
                    full_name_maximum: 0,
                    full_name_buffer: std::ptr::null(),
                    base_name_length: (names[index].len() * 2) as u16,
                    base_name_maximum: (names[index].len() * 2) as u16,
                    base_name_buffer: names[index].as_ptr(),
                })
                .collect();
            let count = entries.len();
            let raw: *mut MirrorEntry = Box::into_raw(entries.into_boxed_slice()) as *mut MirrorEntry;

            let mut ldr = vec![0u8; 0x30];
            let head = unsafe { ldr.as_mut_ptr().add(LDR_IN_LOAD_ORDER) as *mut ListEntry };
            unsafe {
                for index in 0..count {
                    let node = &mut (*raw.add(index)).in_load_order as *mut ListEntry;
                    (*node).flink = if index + 1 == count {
                        head
                    } else {
                        &mut (*raw.add(index + 1)).in_load_order as *mut ListEntry
                    };
                    (*node).blink = if index == 0 {
                        head
                    } else {
                        &mut (*raw.add(index - 1)).in_load_order as *mut ListEntry
                    };
                }
                (*head).flink = &mut (*raw).in_load_order as *mut ListEntry;
                (*head).blink = &mut (*raw.add(count - 1)).in_load_order as *mut ListEntry;
            }

            Self {
                ldr,
                names,
                entries: raw,
                count,
            }
        }

        fn walk(&self) -> Vec<(usize, String)> {
            let mut seen = Vec::new();
            unsafe {
                each_entry(self.ldr.as_ptr(), |_, base, name| seen.push((base, name)));
            }
            seen
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            unsafe {
                drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
                    self.entries,
                    self.count,
                )));
            }
            // `names` outlives `entries` because both are fields of this struct and
            // drop runs after the box is freed; the buffers are only read while the
            // entries are alive.
            let _ = &self.names;
        }
    }

    #[test]
    fn the_walk_visits_every_entry_once_and_stops_at_the_head() {
        let fake = Fake::new(&["a.dll", "nukevoice_hook.dll", "c.dll"]);
        assert_eq!(
            fake.walk(),
            vec![
                (0x1000, "a.dll".to_string()),
                (0x2000, "nukevoice_hook.dll".to_string()),
                (0x3000, "c.dll".to_string()),
            ]
        );
    }

    #[test]
    fn unlinking_mid_walk_does_not_break_the_walk() {
        let fake = Fake::new(&["a.dll", "nukevoice_hook.dll", "c.dll"]);
        let mut seen = Vec::new();
        unsafe {
            each_entry(fake.ldr.as_ptr(), |entry, base, name| {
                if name == "nukevoice_hook.dll" {
                    unlink_entry(entry);
                }
                seen.push((base, name));
            });
        }
        // The callback unlinked its own entry; the walk still reaches the third.
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[2].1, "c.dll");
        // And a fresh walk no longer sees it.
        assert_eq!(fake.walk().len(), 2);
        assert!(fake.walk().iter().all(|(_, n)| n != "nukevoice_hook.dll"));
    }

    #[test]
    fn a_walk_with_a_null_ldr_finds_nothing() {
        unsafe {
            let mut called = false;
            each_entry(std::ptr::null(), |_, _, _| called = true);
            assert!(!called);
        }
    }

    #[test]
    fn an_implausible_name_length_is_refused_rather_than_trusted() {
        let fake = Fake::new(&["a.dll"]);
        unsafe {
            // 0xFFFF bytes of UTF-16 is not a module name; reading it would walk
            // off the end of the loader's own allocation.
            (*fake.entries).base_name_length = 0xFFFF;
            assert_eq!(entry_name(fake.entries as *const u8), None);
            (*fake.entries).base_name_length = 3; // odd
            assert_eq!(entry_name(fake.entries as *const u8), None);
            (*fake.entries).base_name_length = 10;
            assert_eq!(entry_name(fake.entries as *const u8), Some("a.dll".to_string()));
        }
    }
}
