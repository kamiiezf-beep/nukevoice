//! Hardware breakpoint interception: the path that leaves `.text` untouched.
//!
//! # Why
//!
//! An inline detour writes fourteen bytes into the target function. That is the
//! only thing nukevoice does that a byte-for-byte comparison against the file on
//! disk can see, and the comparison is simple enough that any scanner can do it.
//!
//! x64 has four debug address registers per thread. `DR0` plus the local-enable
//! bit in `DR7` raises `EXCEPTION_SINGLE_STEP` before the instruction at that
//! address executes. The image is never written; the redirection lives in the
//! thread's own register state, which no file comparison reaches.
//!
//! # The shape of one interception
//!
//! 1. A thread with `DR0 = opus_encode` and `DR7.L0 = 1` executes a call into
//!    the encoder. Before the first instruction runs, the CPU raises a debug
//!    exception. `RIP` is the encoder's first byte, and the return address the
//!    caller pushed is already on the stack.
//! 2. The vectored handler checks that the fault is ours (`DR6.B0` set, `RIP`
//!    equal to the target), clears `DR6`, clears `DR7.L0` **for this thread**,
//!    and rewrites `RIP` to the replacement.
//! 3. The kernel resumes the thread at the replacement with the caller's stack
//!    and the caller's registers intact. The replacement is entered exactly as
//!    an inline detour's replacement is: same arguments, same stack, and its
//!    `ret` returns to the original caller.
//! 4. The replacement calls the real encoder — the breakpoint is off for this
//!    thread, so it runs normally — and re-arms `DR7.L0` before returning.
//!
//! Step 4 is why the re-arm lives in the replacement and not in the handler: a
//! thread that re-armed too early would fault again on the call it is about to
//! make, forever.
//!
//! # New threads
//!
//! Debug registers are per-thread. A thread created after the install has none,
//! so a sweeper walks the process' thread list and arms anything whose `DR0` is
//! not the target. It skips threads whose `DR0` *is* the target even when
//! `DR7.L0` is clear — that state means the thread is inside an interception
//! right now, and re-arming it from outside would nest the hook.
//!
//! # Cost
//!
//! A fault is roughly a microsecond; at fifty frames a second that is 0.005% of
//! one core. The sweep is the expensive part: suspend, read, write, resume, per
//! thread. It runs every 500 ms for the first minute and every 5 s after that,
//! which is a few milliseconds per sweep against a renderer holding fifty-odd
//! threads.

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

const EXCEPTION_SINGLE_STEP: u32 = 0x8000_0004;
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
const EXCEPTION_CONTINUE_EXECUTION: i32 = -1;

/// `CONTEXT_AMD64 | CONTEXT_CONTROL | CONTEXT_INTEGER | CONTEXT_DEBUG_REGISTERS`
/// — `0x00100013`.
///
/// The debug bit is the one that matters: the kernel only applies `DR0`..`DR7`
/// from a `SetThreadContext` whose flags include `CONTEXT_DEBUG_REGISTERS`. A set
/// without it succeeds and silently drops the registers, which is the exact
/// failure this constant was written wrong the first time.
const CONTEXT_DEBUG_REGISTERS: u32 = 0x0010_0013;

/// `DR7` bit 10 is reserved and must be set; bit 0 is `L0`.
const DR7_RESERVED: u64 = 0x400;
const DR7_LOCAL_0: u64 = 0x1;

const TH32CS_SNAPTHREAD: u32 = 0x0000_0004;
const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;

const THREAD_SUSPEND_RESUME: u32 = 0x0002;
const THREAD_GET_CONTEXT: u32 = 0x0008;
const THREAD_SET_CONTEXT: u32 = 0x0010;
const THREAD_ACCESS: u32 = THREAD_SUSPEND_RESUME | THREAD_GET_CONTEXT | THREAD_SET_CONTEXT;

/// `CONTEXT` for x64, field for field through `RIP`, then padding to the size
/// Windows actually writes.
///
/// The offsets are asserted in a test rather than trusted: a struct that is one
/// field out writes `DR7` over `RSP`, and the failure mode is a silent crash in
/// somebody's audio thread.
#[repr(C, align(16))]
#[derive(Clone, Copy)]
pub struct Context {
    p_home: [u64; 6],
    pub context_flags: u32,
    mx_csr: u32,
    segments: [u16; 6],
    pub eflags: u32,
    pub dr0: u64,
    pub dr1: u64,
    pub dr2: u64,
    pub dr3: u64,
    pub dr6: u64,
    pub dr7: u64,
    rax: u64,
    rcx: u64,
    rdx: u64,
    rbx: u64,
    rsp: u64,
    rbp: u64,
    rsi: u64,
    rdi: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
    pub rip: u64,
    tail: [u8; 0x4D0 - 0x100],
}

impl Context {
    fn debug_only() -> Self {
        let mut context: Self = unsafe { std::mem::zeroed() };
        context.context_flags = CONTEXT_DEBUG_REGISTERS;
        context
    }
}

#[repr(C)]
pub struct ExceptionRecord {
    pub code: u32,
    pub flags: u32,
    pub record: *mut ExceptionRecord,
    pub address: *mut c_void,
    pub parameter_count: u32,
    _padding: u32,
    pub information: [usize; 15],
}

#[repr(C)]
pub struct ExceptionPointers {
    pub record: *mut ExceptionRecord,
    pub context: *mut Context,
}

#[repr(C)]
struct ThreadEntry {
    size: u32,
    usage: u32,
    thread_id: u32,
    owner_pid: u32,
    base_priority: i32,
    delta_priority: i32,
    flags: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn AddVectoredExceptionHandler(first: u32, handler: extern "system" fn(*mut ExceptionPointers) -> i32) -> *mut c_void;
    fn GetCurrentThread() -> *mut c_void;
    fn GetCurrentThreadId() -> u32;
    fn GetCurrentProcessId() -> u32;
    fn GetThreadContext(thread: *mut c_void, context: *mut Context) -> i32;
    fn SetThreadContext(thread: *mut c_void, context: *const Context) -> i32;
    fn SuspendThread(thread: *mut c_void) -> u32;
    fn ResumeThread(thread: *mut c_void) -> u32;
    fn OpenThread(access: u32, inherit: i32, id: u32) -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> *mut c_void;
    fn Thread32First(snapshot: *mut c_void, entry: *mut ThreadEntry) -> i32;
    fn Thread32Next(snapshot: *mut c_void, entry: *mut ThreadEntry) -> i32;
}

/// Address of the function that raises the breakpoint.
static TARGET: AtomicUsize = AtomicUsize::new(0);
/// Address the handler rewrites `RIP` to.
static REPLACEMENT: AtomicUsize = AtomicUsize::new(0);
/// How many times the handler has redirected a call.
static INTERCEPTS: AtomicU64 = AtomicU64::new(0);
/// Whether the vectored handler is registered (it is never removed).
static HANDLER: AtomicBool = AtomicBool::new(false);
/// Whether the sweeper thread has been started.
static SWEEPER: AtomicBool = AtomicBool::new(false);

/// What can stop a hardware breakpoint from being installed.
#[derive(Debug, PartialEq, Eq)]
pub enum HwbpError {
    /// Nothing to break on.
    NoTarget,
    /// The handler could not be registered, which means exceptions would reach
    /// the default handler and the process would die on the first frame.
    NoHandler,
    /// This process has no other threads to arm, which is not fatal: the sweeper
    /// keeps looking. Reported so the log says what happened.
    NothingArmed,
}

impl std::fmt::Display for HwbpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoTarget => write!(f, "no target address"),
            Self::NoHandler => write!(f, "the vectored exception handler was refused"),
            Self::NothingArmed => write!(f, "no thread could be armed yet"),
        }
    }
}

impl std::error::Error for HwbpError {}

/// The handler the kernel calls before the default one.
///
/// Everything here runs on the faulting thread with the faulting context, so it
/// must not allocate, lock, or log. It writes four fields and returns.
extern "system" fn handler(pointers: *mut ExceptionPointers) -> i32 {
    if pointers.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let pointers = unsafe { &*pointers };
    if pointers.record.is_null() || pointers.context.is_null() {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let record = unsafe { &*pointers.record };
    if record.code != EXCEPTION_SINGLE_STEP {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let target = TARGET.load(Ordering::Acquire);
    if target == 0 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let context = unsafe { &mut *pointers.context };
    // `DR6.B0` says breakpoint 0 fired; `RIP` says it fired where we put it. A
    // thread can have a debug register from a debugger or a profiler, and that
    // fault is not ours to swallow.
    if context.dr6 & DR7_LOCAL_0 == 0 || context.rip != target as u64 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    let replacement = REPLACEMENT.load(Ordering::Acquire);
    if replacement == 0 {
        return EXCEPTION_CONTINUE_SEARCH;
    }
    context.dr6 = 0;
    context.dr7 &= !DR7_LOCAL_0;
    context.rip = replacement as u64;
    INTERCEPTS.fetch_add(1, Ordering::Relaxed);
    EXCEPTION_CONTINUE_EXECUTION
}

/// One armed target. Dropping it disarms every thread it can reach.
pub struct Breakpoint {
    target: usize,
}

unsafe impl Send for Breakpoint {}
unsafe impl Sync for Breakpoint {}

impl Breakpoint {
    /// Arm `target` so that executing it redirects to `replacement`.
    ///
    /// # Safety
    ///
    /// `replacement` must have the same signature as `target` and must call
    /// [`rearm_current_thread`] before it returns. Without that call the thread
    /// that was intercepted loses the hook for the life of the process.
    pub unsafe fn install(target: *mut u8, replacement: *const u8) -> Result<Self, HwbpError> {
        if target.is_null() || replacement.is_null() {
            return Err(HwbpError::NoTarget);
        }
        if !HANDLER.load(Ordering::Acquire) {
            let registered = AddVectoredExceptionHandler(1, handler);
            if registered.is_null() {
                return Err(HwbpError::NoHandler);
            }
            HANDLER.store(true, Ordering::Release);
        }
        // The handler reads these, so they are set before any thread can fault.
        REPLACEMENT.store(replacement as usize, Ordering::Release);
        TARGET.store(target as usize, Ordering::Release);
        let armed = sweep(target as usize);
        start_sweeper();
        if armed == 0 {
            // Not fatal: the sweeper is running and will arm the audio thread
            // the moment it exists. The caller logs the number either way.
            return Ok(Self {
                target: target as usize,
            });
        }
        Ok(Self {
            target: target as usize,
        })
    }

    /// How many calls the handler has redirected.
    pub fn intercepts() -> u64 {
        INTERCEPTS.load(Ordering::Relaxed)
    }

    /// The address being intercepted, or zero.
    pub fn target() -> usize {
        TARGET.load(Ordering::Acquire)
    }

    /// Disarm every thread and clear the target.
    pub fn remove(self) {
        TARGET.store(0, Ordering::Release);
        REPLACEMENT.store(0, Ordering::Release);
        sweep(0);
    }
}

impl Drop for Breakpoint {
    fn drop(&mut self) {
        TARGET.store(0, Ordering::Release);
        REPLACEMENT.store(0, Ordering::Release);
        sweep(0);
        let _ = self.target;
    }
}

/// Put `DR7.L0` back on the calling thread.
///
/// Called at the end of every replacement. Cheap when no breakpoint is armed:
/// one atomic load and a return.
pub fn rearm_current_thread() {
    if TARGET.load(Ordering::Acquire) == 0 {
        return;
    }
    unsafe {
        let thread = GetCurrentThread();
        let mut context = Context::debug_only();
        if GetThreadContext(thread, &mut context) == 0 {
            return;
        }
        let armed = context.dr7 | DR7_LOCAL_0;
        if armed == context.dr7 {
            return;
        }
        context.dr7 = armed;
        context.context_flags = CONTEXT_DEBUG_REGISTERS;
        let _ = SetThreadContext(thread, &context);
    }
}

/// Whether the calling thread currently has the breakpoint armed.
pub fn current_thread_armed() -> Option<bool> {
    let target = TARGET.load(Ordering::Acquire);
    if target == 0 {
        return None;
    }
    unsafe {
        let mut context = Context::debug_only();
        if GetThreadContext(GetCurrentThread(), &mut context) == 0 {
            return None;
        }
        Some(context.dr0 == target as u64 && context.dr7 & DR7_LOCAL_0 != 0)
    }
}

/// Arm every other thread in this process whose `DR0` is not already the target.
/// Returns how many were armed by this pass.
fn sweep(target: usize) -> usize {
    let me = unsafe { GetCurrentThreadId() };
    let pid = unsafe { GetCurrentProcessId() };
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return 0;
    }

    let mut armed = 0usize;
    let mut entry: ThreadEntry = unsafe { std::mem::zeroed() };
    entry.size = std::mem::size_of::<ThreadEntry>() as u32;

    let mut next = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while next {
        if entry.owner_pid == pid && entry.thread_id != me {
            armed += arm_thread(entry.thread_id, target);
        }
        next = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    armed
}

/// Read `DR0` from a suspended thread. Test-only: the production paths read a
/// context they are about to write anyway.
#[cfg(test)]
pub fn debug_dr0_of(thread_id: u32) -> Option<u64> {
    let thread = unsafe { OpenThread(THREAD_GET_CONTEXT | THREAD_SUSPEND_RESUME, 0, thread_id) };
    if thread.is_null() {
        return None;
    }
    let mut value = None;
    unsafe {
        if SuspendThread(thread) != u32::MAX {
            let mut context = Context::debug_only();
            if GetThreadContext(thread, &mut context) != 0 {
                value = Some(context.dr0);
            }
            ResumeThread(thread);
        }
        CloseHandle(thread);
    }
    value
}

/// Arm one thread. Returns 1 when this call changed anything.
fn arm_thread(thread_id: u32, target: usize) -> usize {
    let thread = unsafe { OpenThread(THREAD_ACCESS, 0, thread_id) };
    if thread.is_null() {
        return 0;
    }
    let mut changed = 0;
    unsafe {
        if SuspendThread(thread) != u32::MAX {
            let mut context = Context::debug_only();
            if GetThreadContext(thread, &mut context) != 0 {
                // `DR0 == target` with `L0` clear is a thread inside an
                // interception. Arming it from here would re-enter the hook on
                // the call it is about to make, so it is left alone and its own
                // replacement re-arms it.
                let already_mine = context.dr0 == target as u64;
                if !already_mine && (target != 0 || context.dr0 != 0) {
                    context.dr0 = target as u64;
                    context.dr7 = (context.dr7 & !(DR7_LOCAL_0 | 0x2)) | DR7_RESERVED;
                    if target != 0 {
                        context.dr7 |= DR7_LOCAL_0;
                    }
                    context.dr6 = 0;
                    context.context_flags = CONTEXT_DEBUG_REGISTERS;
                    if SetThreadContext(thread, &context) != 0 {
                        changed = 1;
                    }
                }
            }
            ResumeThread(thread);
        }
        CloseHandle(thread);
    }
    changed
}

/// Keep looking for threads that did not exist when the breakpoint went in.
fn start_sweeper() {
    if SWEEPER.swap(true, Ordering::AcqRel) {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("nukevoice-hwbp".to_string())
        .spawn(|| {
            // Fast for the first minute: the voice engine creates its audio
            // thread when the call starts, which is usually within seconds of the
            // module loading. Slow after that, because a new thread then means
            // Discord did something unusual.
            let start = std::time::Instant::now();
            loop {
                let target = TARGET.load(Ordering::Acquire);
                if target != 0 {
                    sweep(target);
                }
                let elapsed = start.elapsed();
                let pause = if elapsed < std::time::Duration::from_secs(60) {
                    std::time::Duration::from_millis(500)
                } else {
                    std::time::Duration::from_secs(5)
                };
                std::thread::sleep(pause);
            }
        });
    if spawned.is_err() {
        SWEEPER.store(false, Ordering::Release);
    }
}

/// One line for the log: what is armed, on how many threads, and how often it
/// has fired.
pub fn describe() -> String {
    let target = TARGET.load(Ordering::Acquire);
    if target == 0 {
        return "hardware breakpoint: not armed".to_string();
    }
    format!(
        "hardware breakpoint: dr0=0x{target:X} intercepts={} threads={}",
        INTERCEPTS.load(Ordering::Relaxed),
        count_armed(target)
    )
}

/// How many threads currently carry the breakpoint, for the report line.
fn count_armed(target: usize) -> usize {
    let me = unsafe { GetCurrentThreadId() };
    let pid = unsafe { GetCurrentProcessId() };
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return 0;
    }
    let mut armed = 0usize;
    let mut entry: ThreadEntry = unsafe { std::mem::zeroed() };
    entry.size = std::mem::size_of::<ThreadEntry>() as u32;
    let mut next = unsafe { Thread32First(snapshot, &mut entry) } != 0;
    while next {
        if entry.owner_pid == pid && entry.thread_id != me {
            let thread = unsafe { OpenThread(THREAD_GET_CONTEXT | THREAD_SUSPEND_RESUME, 0, entry.thread_id) };
            if !thread.is_null() {
                unsafe {
                    if SuspendThread(thread) != u32::MAX {
                        let mut context = Context::debug_only();
                        if GetThreadContext(thread, &mut context) != 0 && context.dr0 == target as u64 {
                            armed += 1;
                        }
                        ResumeThread(thread);
                    }
                    CloseHandle(thread);
                }
            }
        }
        next = unsafe { Thread32Next(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    armed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    /// The globals are process-wide, so the tests that arm them run one at a
    /// time. Without this the sweeper from one test arms threads in another.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        // Poisoning is what a failed test leaves behind; the next test still has
        // to run, and the state it guards is re-armed from scratch anyway.
        SERIAL.lock().unwrap_or_else(|e| e.into_inner())
    }

    static INTERCEPTS_SEEN: AtomicUsize = AtomicUsize::new(0);

    #[inline(never)]
    extern "C" fn secret(value: i32) -> i32 {
        std::hint::black_box(value) + 1
    }

    /// Stands in for `hooked_opus_encode`: same signature as the target, calls
    /// the original, re-arms before returning.
    extern "C" fn intercept(value: i32) -> i32 {
        INTERCEPTS_SEEN.fetch_add(1, Ordering::SeqCst);
        let original: extern "C" fn(i32) -> i32 = secret;
        let result = original(value);
        rearm_current_thread();
        result
    }

    #[test]
    fn the_context_layout_matches_the_windows_headers() {
        // These five offsets are the whole contract with the kernel. A struct
        // that is one field out writes DR7 over RSP and the crash happens in
        // Discord, not here.
        assert_eq!(std::mem::offset_of!(Context, context_flags), 0x30);
        assert_eq!(std::mem::offset_of!(Context, eflags), 0x44);
        assert_eq!(std::mem::offset_of!(Context, dr0), 0x48);
        assert_eq!(std::mem::offset_of!(Context, dr7), 0x70);
        assert_eq!(std::mem::offset_of!(Context, rip), 0xf8);
        assert_eq!(std::mem::size_of::<Context>(), 0x4d0);
        assert_eq!(std::mem::size_of::<ExceptionRecord>(), 0x98);
        assert_eq!(std::mem::offset_of!(ExceptionRecord, information), 0x20);
    }

    #[test]
    fn a_debug_context_round_trips_through_the_current_thread() {
        // What this pins: the kernel accepts the struct as a context record, so
        // the field offsets are correct. It deliberately does not assert that
        // `DR0` sticks - debug registers are applied when the thread resumes, and
        // a thread cannot read its own resumed state. The real contract is the
        // next test, which arms a thread from the outside.
        let thread = unsafe { GetCurrentThread() };
        let mut context = Context::debug_only();
        assert_ne!(unsafe { GetThreadContext(thread, &mut context) }, 0, "get context");
        let original = context;
        assert_ne!(unsafe { SetThreadContext(thread, &original) }, 0, "set context");
    }

    #[test]
    fn a_suspended_thread_accepts_a_breakpoint_and_can_be_disarmed() {
        // The contract the sweeper depends on, exercised for real: a live second
        // thread, suspended, armed, read back, disarmed.
        static STOP: AtomicBool = AtomicBool::new(false);
        STOP.store(false, Ordering::Release);

        let (sender, receiver) = std::sync::mpsc::channel::<u32>();
        let worker = std::thread::Builder::new()
            .name("hwbp-test-worker".to_string())
            .spawn(move || {
                let _ = sender.send(unsafe { GetCurrentThreadId() });
                while !STOP.load(Ordering::Acquire) {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            })
            .expect("spawn");

        let worker_id = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker did not report its id");

        static NEVER: u8 = 0;
        let target = &NEVER as *const u8 as usize;

        assert_eq!(debug_dr0_of(worker_id), Some(0), "a fresh thread starts at dr0=0");
        assert_eq!(arm_thread(worker_id, target), 1, "the arm reported no change");
        assert_eq!(
            debug_dr0_of(worker_id),
            Some(target as u64),
            "dr0 did not stick on a suspended thread"
        );

        // Disarm, which is what `Breakpoint::remove` does with target zero.
        assert_eq!(arm_thread(worker_id, 0), 1, "the disarm reported no change");
        assert_eq!(debug_dr0_of(worker_id), Some(0), "dr0 was not cleared");

        STOP.store(true, Ordering::Release);
        let _ = worker.join();
    }

    #[test]
    fn rearming_without_a_target_costs_nothing() {
        // The replacement calls this on every frame. With no target set it must
        // return before touching a context.
        let _guard = serial();
        assert_eq!(TARGET.load(Ordering::Acquire), 0);
        rearm_current_thread();
        assert_eq!(current_thread_armed(), None);
    }

    #[test]
    fn the_handler_ignores_faults_that_are_not_ours() {
        // A single-step from a debugger, or a breakpoint at a different address,
        // must be passed on rather than swallowed.
        let mut record: ExceptionRecord = unsafe { std::mem::zeroed() };
        record.code = EXCEPTION_SINGLE_STEP;
        let mut context = Context::debug_only();
        context.dr6 = DR7_LOCAL_0;
        context.rip = 0x1000;
        let mut pointers = ExceptionPointers {
            record: &mut record,
            context: &mut context,
        };
        // No target set, so every fault is somebody else's.
        assert_eq!(handler(&mut pointers), EXCEPTION_CONTINUE_SEARCH);
        assert_eq!(context.rip, 0x1000);
    }

    #[test]
    fn describe_is_honest_when_nothing_is_armed() {
        let _guard = serial();
        let text = describe();
        assert!(text.contains("not armed"), "{text}");
    }

    /// The whole mechanism, end to end: a second thread calls the target and is
    /// redirected by a debug exception into the replacement, which calls the
    /// original and returns its value to the caller.
    ///
    /// If the redirect is wrong in any way the worker thread dies and the test
    /// binary goes with it, which is loud enough to be a useful signal.
    #[test]
    fn a_call_from_another_thread_is_redirected_and_returns_the_original_value() {
        let _guard = serial();

        let (id_sender, id_receiver) = std::sync::mpsc::channel::<u32>();
        let (go_sender, go_receiver) = std::sync::mpsc::channel::<()>();
        let (result_sender, result_receiver) = std::sync::mpsc::channel::<i32>();

        let worker = std::thread::Builder::new()
            .name("hwbp-redirect".to_string())
            .spawn(move || {
                let _ = id_sender.send(unsafe { GetCurrentThreadId() });
                if go_receiver.recv().is_err() {
                    return;
                }
                let _ = result_sender.send(secret(41));
            })
            .expect("spawn");

        let worker_id = id_receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("worker id");
        assert_eq!(debug_dr0_of(worker_id), Some(0), "worker started armed");

        // The worker is parked, so arming it from here cannot race.
        assert_eq!(arm_thread(worker_id, secret as *const u8 as usize), 1);

        INTERCEPTS_SEEN.store(0, Ordering::SeqCst);
        let breakpoint = unsafe { Breakpoint::install(secret as *mut u8, intercept as *const u8) }
            .expect("install");
        // `install` sweeps, and the worker is a different thread, so it is armed
        // again there. The explicit arm above is what covers the window between
        // the spawn and the install.

        go_sender.send(()).expect("go");
        let value = result_receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the worker never returned from the target");

        assert_eq!(value, 42, "the replacement did not return the original's value");
        assert_eq!(
            INTERCEPTS_SEEN.load(Ordering::SeqCst),
            1,
            "the handler never redirected the call"
        );
        assert_eq!(Breakpoint::intercepts(), 1);

        breakpoint.remove();
        let _ = worker.join();
        assert_eq!(debug_dr0_of(worker_id), None, "the worker is gone");
    }
}
