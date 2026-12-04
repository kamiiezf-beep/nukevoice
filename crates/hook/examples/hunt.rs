//! Static analysis over `.pdata` function boundaries.
//!
//! Three questions, one tool, because they all need the same walk:
//!
//! ```text
//! hunt <file> --imm <n> [--limit N]        functions containing an imm32
//! hunt <file> --calls <rva>                direct call targets inside a function
//! hunt <file> --callers <rva> [--limit N]  functions that call an RVA
//! hunt <file> --consts <rva>               imm32 values a function compares to
//! ```
//!
//! The point of `--imm` is that a constant is a fingerprint that survives
//! recompilation better than an address does: `510000` is WebRTC's ceiling for
//! the Opus bitrate, and only a handful of functions in a 22 MB module can
//! contain it. Reading those functions is how the encode path gets named, and
//! naming it is what lets the runtime discover it again next update instead of
//! carrying an offset that silently rots.

use iced_x86::{Decoder, DecoderOptions, Instruction, Mnemonic, OpKind};
use nukevoice_scan::{Functions, Pe};

const MAX_FUNCTION_BYTES: usize = 512 * 1024;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: hunt <file> --imm <n> | --calls <rva> | --callers <rva> | --consts <rva>");
        std::process::exit(2);
    }
    let bytes = match std::fs::read(&args[0]) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("cannot read {}: {e}", args[0]);
            std::process::exit(1);
        }
    };
    let pe = Pe::parse(&bytes).unwrap_or_else(|e| {
        eprintln!("cannot parse: {e}");
        std::process::exit(1);
    });
    let functions = Functions::parse(&pe).unwrap_or_else(|e| {
        eprintln!("cannot read .pdata: {e}");
        std::process::exit(1);
    });

    let mode = args[1].as_str();
    let value = match args.get(2).and_then(|v| parse_number(v)) {
        Some(value) => value,
        None => {
            eprintln!("{} needs a number", mode);
            std::process::exit(2);
        }
    };
    let limit = args
        .iter()
        .position(|a| a == "--limit")
        .and_then(|i| args.get(i + 1))
        .and_then(|v| v.parse().ok())
        .unwrap_or(40usize);

    match mode {
        "--imm" => by_immediate(&bytes, &pe, &functions, value, limit),
        "--calls" => calls_of(&bytes, &pe, &functions, value as u32),
        "--callers" => callers_of(&bytes, &pe, &functions, value as u32, limit),
        "--consts" => consts_of(&bytes, &pe, &functions, value as u32),
        other => {
            eprintln!("unknown mode {other}");
            std::process::exit(2);
        }
    }
}

fn parse_number(text: &str) -> Option<i64> {
    let cleaned = text.trim();
    if let Some(hex) = cleaned.strip_prefix("0x") {
        return i64::from_str_radix(hex, 16).ok();
    }
    cleaned.parse().ok().or_else(|| i64::from_str_radix(cleaned, 16).ok())
}

/// The raw bytes of a function, or `None` when the range does not map into the
/// file (a function can legitimately end past the last raw byte of its section
/// when the linker leaves a tail of zero fill).
fn body<'a>(bytes: &'a [u8], pe: &Pe<'_>, begin: u32, end: u32) -> Option<&'a [u8]> {
    let len = end.saturating_sub(begin) as usize;
    if len == 0 || len > MAX_FUNCTION_BYTES {
        return None;
    }
    let offset = pe.rva_to_offset(begin).ok()? as usize;
    if offset >= bytes.len() {
        return None;
    }
    let end = (offset + len).min(bytes.len());
    Some(&bytes[offset..end])
}

fn decode(
    bytes: &[u8],
    pe: &Pe<'_>,
    begin: u32,
    end: u32,
    mut each: impl FnMut(&Instruction),
) -> usize {
    let Some(code) = body(bytes, pe, begin, end) else {
        return 0;
    };
    let mut decoder = Decoder::with_ip(
        64,
        code,
        pe.image_base() + begin as u64,
        DecoderOptions::NONE,
    );
    let mut count = 0usize;
    while decoder.can_decode() {
        let instruction = decoder.decode();
        if instruction.is_invalid() {
            break;
        }
        each(&instruction);
        count += 1;
    }
    count
}

/// Every immediate form iced-x86 exposes. `immediate32()` is zero for
/// instructions without one, so the op-kind check is what keeps `cmp eax,0`
/// from matching as a hit on every instruction in the image.
fn immediates(instruction: &Instruction) -> [Option<i64>; 3] {
    let wide = matches!(
        instruction.op0_kind(),
        OpKind::Immediate32 | OpKind::Immediate32to64
    ) && instruction.immediate32() != 0;
    let first = wide.then(|| instruction.immediate32() as i32 as i64);
    let second = match instruction.op1_kind() {
        OpKind::Immediate32 | OpKind::Immediate32to64 if instruction.immediate32() != 0 => {
            Some(instruction.immediate32() as i32 as i64)
        }
        OpKind::Immediate8to32 | OpKind::Immediate8to64 => Some(instruction.immediate8to32() as i64),
        _ => None,
    };
    let third = match instruction.op2_kind() {
        OpKind::Immediate8to32 | OpKind::Immediate8to64 => Some(instruction.immediate8to32() as i64),
        _ => None,
    };
    [first, second, third]
}

fn by_immediate(bytes: &[u8], pe: &Pe<'_>, functions: &Functions, value: i64, limit: usize) {
    let mut printed = 0usize;
    println!("functions containing immediate {value} (0x{value:X})");
    for function in functions.iter() {
        let mut hits = 0usize;
        let mut at = Vec::new();
        decode(bytes, pe, function.begin, function.end, |instruction| {
            if immediates(instruction).iter().flatten().any(|v| *v == value) {
                hits += 1;
                if at.len() < 6 {
                    at.push(
                        instruction.ip() as u32 - pe.image_base() as u32,
                    );
                }
            }
        });
        if hits == 0 {
            continue;
        }
        println!(
            "  0x{:08X}..0x{:08X}  {:5} B  {hits:3} hit(s)  at {}",
            function.begin,
            function.end,
            function.len(),
            at.iter()
                .map(|rva| format!("0x{rva:X}"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        printed += 1;
        if printed >= limit {
            println!("  ... stopping at {limit}");
            return;
        }
    }
    println!("{printed} function(s)");
}

/// The RVA a `call` goes to, or `None`.
///
/// `near_branch_target` is an absolute virtual address, and the image base here
/// is `0x180000000` - so the low 32 bits of the target are *not* the RVA. The
/// subtraction is what makes `--callers` able to find a caller at all, which is
/// exactly the bug this comment exists to stop coming back.
fn target_of(instruction: &Instruction, image_base: u64) -> Option<u32> {
    if instruction.mnemonic() != Mnemonic::Call {
        return None;
    }
    match instruction.op0_kind() {
        OpKind::NearBranch64 | OpKind::NearBranch32 | OpKind::NearBranch16 => {
            let target = instruction.near_branch_target();
            target
                .checked_sub(image_base)
                .and_then(|rva| u32::try_from(rva).ok())
        }
        _ => None,
    }
}

fn calls_of(bytes: &[u8], pe: &Pe<'_>, functions: &Functions, rva: u32) {
    let Some(function) = functions.containing(rva) else {
        eprintln!("0x{rva:X} is not inside a .pdata function");
        std::process::exit(1);
    };
    println!(
        "calls from 0x{:X}..0x{:X} ({} bytes)",
        function.begin,
        function.end,
        function.len()
    );
    let mut seen = std::collections::BTreeMap::<u32, usize>::new();
    decode(bytes, pe, function.begin, function.end, |instruction| {
        if let Some(target) = target_of(instruction, pe.image_base()) {
            *seen.entry(target).or_insert(0) += 1;
        }
    });
    for (target, count) in seen {
        let inside = functions.containing(target).map(|f| f.begin == target);
        let label = match inside {
            Some(true) => "function entry",
            Some(false) => "inside a function (not entry)",
            None => "not a function",
        };
        println!("  -> 0x{target:08X}  x{count}  {label}");
    }
}

fn callers_of(bytes: &[u8], pe: &Pe<'_>, functions: &Functions, target: u32, limit: usize) {
    println!("functions that call 0x{target:X}");
    let mut printed = 0usize;
    for function in functions.iter() {
        if function.begin == target {
            // A recursive call is not a caller worth naming.
            continue;
        }
        let mut count = 0usize;
        decode(bytes, pe, function.begin, function.end, |instruction| {
            if target_of(instruction, pe.image_base()) == Some(target) {
                count += 1;
            }
        });
        if count > 0 {
            println!(
                "  0x{:08X}..0x{:08X}  {:5} B  x{count}",
                function.begin,
                function.end,
                function.len()
            );
            printed += 1;
            if printed >= limit {
                println!("  ... stopping at {limit}");
                return;
            }
        }
    }
    println!("{printed} caller(s)");
}

fn consts_of(bytes: &[u8], pe: &Pe<'_>, functions: &Functions, rva: u32) {
    let Some(function) = functions.containing(rva) else {
        eprintln!("0x{rva:X} is not inside a .pdata function");
        std::process::exit(1);
    };
    println!(
        "constants in 0x{:X}..0x{:X} ({} bytes)",
        function.begin,
        function.end,
        function.len()
    );
    let mut values = std::collections::BTreeMap::<i64, usize>::new();
    decode(bytes, pe, function.begin, function.end, |instruction| {
        for value in immediates(instruction).iter().flatten() {
            *values.entry(*value).or_insert(0) += 1;
        }
    });
    for (value, count) in values {
        if value == 0 || count == 0 {
            continue;
        }
        println!("  {value:>12}  0x{:08X}  x{count}", value as u64);
    }
}
