//! Inline x64 detours that fail closed.
//!
//! # The shape
//!
//! A detour is fourteen bytes: `FF 25 00 00 00 00` (jump indirect, no
//! displacement) followed by the 64-bit absolute address. That is the smallest
//! absolute jump x64 has, and it needs no relocation because the address is
//! right there in the instruction. It overwrites fourteen bytes at the target,
//! so those fourteen bytes have to be preserved somewhere - that is the
//! trampoline.
//!
//! # Why the trampoline is not "copy fourteen bytes"
//!
//! x64 instructions are variable length and most of them are shorter than
//! fourteen bytes, so the displacement boundary lands in the middle of an
//! instruction about as often as not. The engine therefore decodes real
//! instructions until it has at least fourteen bytes, which is what `iced-x86`
//! is here for.
//!
//! Then there is a second problem the naive version never notices: an
//! instruction like `mov rax, [rip+0x1F4]` carries a displacement relative to
//! *its own address*. Copied to a different address unchanged, it reads the
//! wrong memory. `BlockEncoder` re-encodes the block at the trampoline's address
//! and fixes every relative operand it can. Instructions that cannot be
//! relocated are an error, not a warning - a detour that silently changes
//! behaviour is worse than no detour.
//!
//! # Fail closed
//!
//! Every failure path returns an error and leaves the target untouched. There is
//! no partially-installed state, because a half-written jump in the middle of a
//! live function is a crash with extra steps.

use iced_x86::{
    BlockEncoder, BlockEncoderOptions, Code, Decoder, DecoderOptions, Instruction, InstructionBlock,
};

use std::ffi::c_void;
use std::ptr;

/// How many bytes the absolute jump occupies:
/// `FF 25 00 00 00 00` (jmp qword ptr [rip+0]) + 8-byte target.
pub const PATCH_LEN: usize = 14;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const PAGE_READWRITE: u32 = 0x04;

#[link(name = "kernel32")]
extern "system" {
    fn VirtualAlloc(address: *mut c_void, size: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(address: *mut c_void, size: usize, kind: u32) -> i32;
    fn VirtualProtect(address: *mut c_void, size: usize, protect: u32, old: *mut u32) -> i32;
    fn FlushInstructionCache(process: *mut c_void, address: *const c_void, size: usize) -> i32;
    fn GetCurrentProcess() -> *mut c_void;
}

/// Everything that can stop a detour from being installed.
#[derive(Debug)]
pub enum DetourError {
    /// The decoder reported a bad instruction before reaching `PATCH_LEN` bytes.
    Undecodable { offset: usize },
    /// The block encoder could not place the copied instructions at the
    /// trampoline address. Almost always a branch out of rel32 range.
    Unrelocatable,
    /// No executable memory could be allocated within ±2 GB of the target.
    NoTrampolineMemory,
    /// `VirtualProtect` refused, so the patch could not be written.
    Unwritable,
    /// The displaced instructions would run past the end of the function.
    FunctionTooSmall { needed: usize, size: usize },
}

impl std::fmt::Display for DetourError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Undecodable { offset } => {
                write!(f, "could not decode an instruction at offset {offset}")
            }
            Self::Unrelocatable => write!(f, "the copied instructions cannot be relocated"),
            Self::NoTrampolineMemory => {
                write!(f, "no executable memory within 2 GB of the target")
            }
            Self::Unwritable => write!(f, "the target page could not be made writable"),
            Self::FunctionTooSmall { needed, size } => write!(
                f,
                "the patch needs {needed} bytes but the function is only {size} bytes"
            ),
        }
    }
}

impl std::error::Error for DetourError {}

struct Trampoline {
    base: *mut u8,
    size: usize,
    /// Executable entry point, after the relocated instructions.
    code: *const u8,
}

/// One installed detour. Dropping it restores the original bytes.
pub struct Detour {
    target: *mut u8,
    /// The bytes that were overwritten, kept for restoration.
    saved: [u8; PATCH_LEN],
    trampoline: Trampoline,
}

// The pointers are only ever dereferenced on the thread that installed the
// detour or by code the detour itself installed. Sending the handle between
// threads is safe because the underlying pages outlive it.
unsafe impl Send for Detour {}
unsafe impl Sync for Detour {}

/// Round a pointer down to a 64 KB boundary, which is what `VirtualAlloc`
/// expects for an address hint.
fn align_down(value: usize, alignment: usize) -> usize {
    value & !(alignment - 1)
}

impl Detour {
    /// Install a detour at `target`, sending every call to `replacement`.
    ///
    /// # Safety
    ///
    /// `target` must point at the first byte of a real function, and
    /// `replacement` must have a signature compatible with it. The engine
    /// guarantees it will not write a partial patch, but it cannot know whether
    /// the two signatures match - that is on the caller.
    pub unsafe fn install(target: *mut u8, replacement: *const u8) -> Result<Self, DetourError> {
        Self::install_within(target, replacement, usize::MAX)
    }

    /// As `install`, but refuses when the displaced instructions would run past
    /// `function_size` bytes.
    ///
    /// This matters: a function shorter than `PATCH_LEN` cannot be detoured at
    /// all, because the jump would overwrite the first instructions of whatever
    /// the linker put next. When the caller knows the real size - from `.pdata`,
    /// for instance - passing it turns that from a crash into an error.
    pub unsafe fn install_within(
        target: *mut u8,
        replacement: *const u8,
        function_size: usize,
    ) -> Result<Self, DetourError> {
        // Measure whole instructions until the patch would fit.
        let mut decoder = Decoder::with_ip(
            64,
            std::slice::from_raw_parts(target, 64),
            target as u64,
            DecoderOptions::NONE,
        );
        let mut instructions: Vec<Instruction> = Vec::new();
        let mut total = 0usize;
        while total < PATCH_LEN {
            if !decoder.can_decode() {
                return Err(DetourError::Undecodable { offset: total });
            }
            let instruction = decoder.decode();
            if instruction.is_invalid() {
                return Err(DetourError::Undecodable { offset: total });
            }
            total += instruction.len();
            instructions.push(instruction);
        }
        if total > function_size {
            return Err(DetourError::FunctionTooSmall {
                needed: total,
                size: function_size,
            });
        }

        // A branch inside the displaced bytes would have to be retargeted; the
        // block encoder does that, but if the function's first instruction is a
        // jump we would be patching a thunk, which the caller should know about.
        let trampoline = allocate_near(target)?;

        // Relocated copies, then a jump back to the first instruction after the
        // patch. The jump is expressed as an instruction so the encoder places
        // it and picks the encoding that fits.
        let back = target.add(total) as u64;
        instructions.push(Instruction::with_branch(Code::Jmp_rel32_64, back).map_err(|_| DetourError::Unrelocatable)?);

        let block = InstructionBlock::new(&instructions, trampoline.base as u64);
        let encoded = BlockEncoder::encode(64, block, BlockEncoderOptions::NONE)
            .map_err(|_| DetourError::Unrelocatable)?;

        if encoded.code_buffer.len() > trampoline.size {
            // allocate_near always asks for a page; a prologue longer than 4 KB
            // is not a prologue.
            VirtualFree(trampoline.base as *mut c_void, 0, MEM_RELEASE);
            return Err(DetourError::Unrelocatable);
        }

        ptr::copy_nonoverlapping(
            encoded.code_buffer.as_ptr(),
            trampoline.base,
            encoded.code_buffer.len(),
        );
        FlushInstructionCache(
            GetCurrentProcess(),
            trampoline.base as *const c_void,
            encoded.code_buffer.len(),
        );
        let trampoline = Trampoline {
            code: trampoline.base as *const u8,
            ..trampoline
        };

        // Save and patch.
        let mut saved = [0u8; PATCH_LEN];
        ptr::copy_nonoverlapping(target, saved.as_mut_ptr(), PATCH_LEN);

        let mut old = 0u32;
        if VirtualProtect(target as *mut c_void, PATCH_LEN, PAGE_EXECUTE_READWRITE, &mut old) == 0 {
            VirtualFree(trampoline.base as *mut c_void, 0, MEM_RELEASE);
            return Err(DetourError::Unwritable);
        }

        // FF 25 00 00 00 00 = jmp qword ptr [rip+0], then the address.
        let mut patch = [0u8; PATCH_LEN];
        patch[0] = 0xFF;
        patch[1] = 0x25;
        patch[6..].copy_from_slice(&(replacement as u64).to_le_bytes());
        ptr::copy_nonoverlapping(patch.as_ptr(), target, PATCH_LEN);

        let mut ignored = 0u32;
        VirtualProtect(target as *mut c_void, PATCH_LEN, old, &mut ignored);
        FlushInstructionCache(GetCurrentProcess(), target as *const c_void, PATCH_LEN);

        Ok(Self {
            target,
            saved,
            trampoline,
        })
    }

    /// The address to call to run the original function.
    ///
    /// Valid until this `Detour` is dropped.
    pub fn original(&self) -> *const u8 {
        self.trampoline.code
    }

    /// Put the original bytes back and release the trampoline.
    pub fn remove(mut self) {
        self.restore();
    }

    fn restore(&mut self) {
        if self.target.is_null() {
            return;
        }
        unsafe {
            let mut old = 0u32;
            if VirtualProtect(self.target as *mut c_void, PATCH_LEN, PAGE_EXECUTE_READWRITE, &mut old) != 0
            {
                ptr::copy_nonoverlapping(self.saved.as_ptr(), self.target, PATCH_LEN);
                let mut ignored = 0u32;
                VirtualProtect(self.target as *mut c_void, PATCH_LEN, old, &mut ignored);
                FlushInstructionCache(GetCurrentProcess(), self.target as *const c_void, PATCH_LEN);
            }
            VirtualFree(self.trampoline.base as *mut c_void, 0, MEM_RELEASE);
            self.target = ptr::null_mut();
            self.trampoline.base = ptr::null_mut();
        }
    }
}

impl Drop for Detour {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Allocate one page within ±2 GB of `near`, so every rel32 branch inside the
/// displaced instructions can still reach its target.
fn allocate_near(near: *mut u8) -> Result<Trampoline, DetourError> {
    const SIZE: usize = 4096;
    const STEP: usize = 0x10_0000; // 1 MB
    const RANGE: usize = 0x7C00_0000; // a shade under 2 GB

    let base = near as usize;
    let mut offset = STEP;
    while offset < RANGE {
        for candidate in [base.checked_sub(offset), base.checked_add(offset)] {
            let Some(candidate) = candidate else { continue };
            let hint = align_down(candidate, 0x10_000) as *mut c_void;
            let memory = unsafe {
                VirtualAlloc(hint, SIZE, MEM_RESERVE | MEM_COMMIT, PAGE_EXECUTE_READWRITE)
            };
            if !memory.is_null() {
                return Ok(Trampoline {
                    base: memory as *mut u8,
                    size: SIZE,
                    code: memory as *const u8,
                });
            }
        }
        offset += STEP;
    }
    Err(DetourError::NoTrampolineMemory)
}

/// Make a page read/write. Used by callers that need to flip a vtable slot or a
/// data pointer; the detour engine itself does this internally.
pub unsafe fn make_writable(address: *mut u8, len: usize) -> bool {
    let mut old = 0u32;
    VirtualProtect(address as *mut c_void, len, PAGE_READWRITE, &mut old) != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    /// Detours are process-global, so the tests that install one have to run one
    /// at a time. Without this they patch each other and the fault is in the
    /// test harness, not the engine.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// A target with a real prologue and more than fourteen bytes of body. A
    /// one-instruction function would be a useless fixture: the patch would run
    /// off the end of it and the test would be measuring the linker's padding.
    #[inline(never)]
    extern "C" fn sum(values: *const i32, len: usize) -> i32 {
        let mut total = 0i32;
        for i in 0..len {
            total = total.wrapping_add(unsafe { *values.add(i) });
            std::hint::black_box(total);
        }
        total
    }

    /// Same body, different constant, so a detour installed on one cannot be
    /// confused with a detour installed on the other.
    #[inline(never)]
    extern "C" fn sum_plus(values: *const i32, len: usize) -> i32 {
        let mut total = 10i32;
        for i in 0..len {
            total = total.wrapping_add(unsafe { *values.add(i) });
            std::hint::black_box(total);
        }
        total
    }

    static CALLS: AtomicUsize = AtomicUsize::new(0);
    static ORIGINAL: AtomicUsize = AtomicUsize::new(0);

    extern "C" fn intercepted(values: *const i32, len: usize) -> i32 {
        CALLS.fetch_add(1, Ordering::SeqCst);
        let target = ORIGINAL.load(Ordering::SeqCst);
        if target == 0 {
            return -1;
        }
        // Call the trampoline: it runs the displaced prologue and jumps back
        // into the middle of the original function.
        let original: extern "C" fn(*const i32, usize) -> i32 =
            unsafe { std::mem::transmute(target) };
        original(values, len)
    }

    fn input() -> [i32; 5] {
        [1, 2, 3, 4, 5]
    }

    #[test]
    fn a_detour_fires_and_the_trampoline_still_computes() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let values = input();
        let want = sum(values.as_ptr(), values.len());
        assert_eq!(want, 15);

        CALLS.store(0, Ordering::SeqCst);
        let detour = unsafe { Detour::install(sum as *mut u8, intercepted as *const u8) }
            .expect("install");
        ORIGINAL.store(detour.original() as usize, Ordering::SeqCst);

        let through = sum(values.as_ptr(), values.len());
        assert_eq!(CALLS.load(Ordering::SeqCst), 1, "replacement did not run");
        assert_eq!(through, want, "trampoline did not reproduce the original");

        assert_eq!(sum(values.as_ptr(), 2), 3);
        assert_eq!(CALLS.load(Ordering::SeqCst), 2);

        detour.remove();
    }

    #[test]
    fn removing_a_detour_restores_the_original() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let values = input();
        let want = sum_plus(values.as_ptr(), values.len());
        assert_eq!(want, 25);

        let detour = unsafe { Detour::install(sum_plus as *mut u8, intercepted as *const u8) }
            .expect("install");
        ORIGINAL.store(detour.original() as usize, Ordering::SeqCst);
        CALLS.store(0, Ordering::SeqCst);

        assert_eq!(sum_plus(values.as_ptr(), values.len()), want);
        assert_eq!(CALLS.load(Ordering::SeqCst), 1);
        drop(detour);

        // After removal the replacement must not run again.
        let calls_after = CALLS.load(Ordering::SeqCst);
        assert_eq!(sum_plus(values.as_ptr(), values.len()), want);
        assert_eq!(
            CALLS.load(Ordering::SeqCst),
            calls_after,
            "the hook was still installed after removal"
        );
    }

    #[test]
    fn the_patch_is_exactly_the_absolute_jump() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let target = sum as *mut u8;
        let detour =
            unsafe { Detour::install(target, intercepted as *const u8) }.expect("install");
        let patched = unsafe { std::slice::from_raw_parts(target, PATCH_LEN) };
        assert_eq!(patched[0], 0xFF);
        assert_eq!(patched[1], 0x25);
        assert_eq!(&patched[2..6], &[0, 0, 0, 0]);
        let ptr = u64::from_le_bytes(patched[6..].try_into().unwrap());
        assert_eq!(ptr, intercepted as *const () as u64);
        detour.remove();
    }

    /// The whole reason the engine refuses to guess: a target that is not the
    /// start of a function must produce an error, never a patch.
    #[test]
    fn an_undecodable_target_is_refused_before_anything_is_written() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        // `0x06` is invalid in x64, so the decoder cannot produce a first
        // instruction.
        let junk = [0x06u8, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06, 0x06];
        let mut buffer = junk;
        let result = unsafe { Detour::install(buffer.as_mut_ptr(), intercepted as *const u8) };
        assert!(result.is_err());
        assert_eq!(buffer, junk, "the target was written to anyway");
    }

    /// A function too short to hold the jump is refused, because the bytes past
    /// its end belong to whatever the linker emitted next.
    #[test]
    fn a_function_shorter_than_the_patch_is_refused() {
        let _guard = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let result = unsafe { Detour::install_within(sum as *mut u8, intercepted as *const u8, 2) };
        assert!(
            matches!(result, Err(DetourError::FunctionTooSmall { .. })),
            "{:?}",
            result.err()
        );
    }
}
