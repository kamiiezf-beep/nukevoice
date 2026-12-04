//! Scan a real module and print what the hook will resolve.
//!
//! ```text
//! cargo run --release -p nukevoice-scan --example scan_node -- <path\to\discord_voice.node>
//! cargo run --release -p nukevoice-scan --example scan_node -- <path> --exports
//! ```
//!
//! Exit code is 0 only when every symbol the hook depends on resolved. That
//! makes it usable as a pre-flight check before loading the hook into Discord.

use nukevoice_scan::{pdata::Function, Exports, Functions, Pe};

/// The symbols the hook actually needs, in the decoration Discord ships.
///
/// Kept in one block and named in one place so a Discord update that renames
/// anything fails here, with a readable message, rather than inside the audio
/// thread at 3 a.m.
const REQUIRED: &[(&str, &str)] = &[
    (
        "?SetMicVolume@Discord@@QEAAXM@Z",
        "input gain; proves the object layout is the one we think",
    ),
    (
        "?SetVoiceSampleRateCap@Discord@@QEAAXI@Z",
        "the sample-rate ceiling the client accepts",
    ),
    (
        "?SetVoiceChannelCountCap@Discord@@QEAAXI@Z",
        "the channel-count ceiling",
    ),
    (
        "?StartRecordingRawSamples@Discord@@QEAAXV?$function@$$A6AXV?$vector@FV?$allocator@F@std@@@std@@_KH@Z@std@@@Z",
        "the raw int16 mic tap the chain runs on",
    ),
    (
        "?SetAutomaticGainControl@Discord@@QEAAX_N@Z",
        "turn Discord's own AGC off so it stops fighting the rider",
    ),
    (
        "?ApplyMediaFilterSettings@Discord@@QEAAXV?$map@V?$basic_string@DU?$char_traits@D@std@@V?$allocator@D@2@@std@@UFilterSettings@discord@@U?$less@V?$basic_string@DU?$char_traits@D@std@@V?$allocator@D@2@@std@@@2@V?$allocator@U?$pair@$$CBV?$basic_string@DU?$char_traits@D@std@@V?$allocator@D@2@@std@@UFilterSettings@discord@@@std@@@2@@std@@V?$function@$$A6AXXZ@3@@Z",
        "the filter-settings entry point; noisy suppression lives here",
    ),
];

/// A one-instruction look at what an address actually starts with. Optimised
/// builds are full of thunks, and patching a thunk instead of a body is the
/// single most common way a hook silently stops working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Head {
    /// `E9 rel32` - a five-byte relative jump. Target computed.
    JumpRel(i64),
    /// `FF 25 rip+rel32` - a six-byte indirect jump through an IAT slot.
    JumpIndirect(i64),
    /// `EB rel8` - a two-byte relative jump, usually a short thunk.
    JumpShort(i64),
    /// Anything else: this is real code, not a thunk.
    Code,
    /// Not enough bytes to say.
    Unknown,
}

fn peek(pe: &Pe<'_>, rva: u32) -> Head {
    let Ok(bytes) = pe.slice_at(rva, 8) else {
        return Head::Unknown;
    };
    match bytes {
        [0xE9, a, b, c, d, ..] => {
            let rel = i32::from_le_bytes([*a, *b, *c, *d]) as i64;
            Head::JumpRel(rva as i64 + 5 + rel)
        }
        [0xFF, 0x25, a, b, c, d, ..] => {
            let rel = i32::from_le_bytes([*a, *b, *c, *d]) as i64;
            Head::JumpIndirect(rva as i64 + 6 + rel)
        }
        [0xEB, a, ..] => {
            let rel = *a as i8 as i64;
            Head::JumpShort(rva as i64 + 2 + rel)
        }
        _ => Head::Code,
    }
}

/// Follow a chain of thunks to the real body, with a hard cap so a malicious or
/// corrupt file cannot make this loop forever.
fn follow(pe: &Pe<'_>, functions: &Functions, start: u32) -> (u32, usize) {
    let mut rva = start;
    let mut hops = 0;
    while hops < 16 {
        match peek(pe, rva) {
            Head::JumpRel(target) | Head::JumpShort(target) if target > 0 => {
                rva = target as u32;
                hops += 1;
            }
            Head::JumpIndirect(_) => break, // through memory: stop and report
            _ => break,
        }
    }
    let _ = functions;
    (rva, hops)
}

fn describe(pe: &Pe<'_>, functions: &Functions, rva: u32) -> String {
    let (body, hops) = follow(pe, functions, rva);
    let mut out = format!("RVA 0x{rva:08X}");
    if let Some(function) = functions.containing(rva) {
        out.push_str(&format!(
            "  func 0x{:08X}+{:<5} ({} B)",
            function.begin,
            rva - function.begin,
            function.len()
        ));
    } else {
        out.push_str("  no .pdata entry");
    }
    match peek(pe, rva) {
        Head::JumpRel(t) => out.push_str(&format!("  -> thunk to 0x{t:08X}")),
        Head::JumpShort(t) => out.push_str(&format!("  -> short thunk to 0x{t:08X}")),
        Head::JumpIndirect(t) => out.push_str(&format!("  -> indirect through 0x{t:08X}")),
        Head::Code => out.push_str("  -> real code"),
        Head::Unknown => out.push_str("  -> unreadable"),
    }
    if hops > 0 {
        out.push_str(&format!("  ({hops} hops, body 0x{body:08X})"));
    }
    out
}

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: scan_node <path to a PE> [--exports]");
        std::process::exit(2);
    };
    let show_all = args.any(|a| a == "--exports");

    let bytes = match std::fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("cannot read {path}: {e}");
            std::process::exit(2);
        }
    };

    let pe = match Pe::parse(&bytes) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{path} is not usable: {e}");
            std::process::exit(1);
        }
    };

    println!();
    println!("{path}");
    println!("{}", "=".repeat(78));
    println!(
        "size {} bytes, machine 0x{:04X}, {}, image base 0x{:X}",
        bytes.len(),
        pe.machine(),
        if pe.is_64() { "PE32+" } else { "PE32" },
        pe.image_base()
    );
    println!();

    println!("sections");
    println!("{}", "-".repeat(78));
    for section in pe.sections() {
        println!(
            "  {:<10} rva 0x{:08X}  mem {:>9}  raw {:>9} @ 0x{:08X}",
            section.name(),
            section.virtual_address(),
            section.virtual_size(),
            section.raw_size(),
            section.raw_pointer()
        );
    }
    println!();

    let exports = match Exports::parse(&pe) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("export table unreadable: {e}");
            std::process::exit(1);
        }
    };
    let functions = match Functions::parse(&pe) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("exception table unreadable: {e}");
            std::process::exit(1);
        }
    };

    println!(
        "exports: {}   .pdata functions: {}   covered: {} bytes",
        exports.len(),
        functions.len(),
        functions.total_bytes()
    );
    println!();

    println!("required symbols");
    println!("{}", "-".repeat(78));
    let mut missing = 0;
    for (name, why) in REQUIRED {
        match exports.by_name(name) {
            Some(export) => {
                println!("  OK   {}", describe(&pe, &functions, export.rva));
                println!("       {why}");
                println!("       {name}");
            }
            None => {
                missing += 1;
                println!("  MISS none of the exports is {name}");
                // Show the nearest family so the operator can see what the
                // symbol got renamed to instead of only that it is gone.
                let method = name.trim_start_matches('?').split('@').next().unwrap_or("");
                for candidate in exports.methods_named(method) {
                    println!("       see {}", candidate.name);
                }
            }
        }
        println!();
    }

    // The tap is a member function, so it takes a `Discord*`. Nothing in the
    // export table says which member offset holds the tap; a same-family scan
    // would. Instead, prove the family exists and that the object has at least
    // one method the hook can use to identify an instance.
    let discord_methods = exports.containing("@Discord@@");
    println!(
        "Discord member methods exported: {} (the instance is found through these)",
        discord_methods.len()
    );

    if show_all {
        println!();
        println!("all exports");
        println!("{}", "-".repeat(78));
        let mut all: Vec<_> = exports.iter().collect();
        all.sort_by_key(|e| e.rva);
        for export in all {
            let function = functions
                .containing(export.rva)
                .map(|f: &Function| format!("0x{:08X}+{}", f.begin, export.rva - f.begin))
                .unwrap_or_else(|| "-".to_string());
            println!("  0x{:08X}  {:<18} {}", export.rva, function, export.name);
        }
    }

    println!();
    if missing == 0 {
        println!("every required symbol resolved by name - no offsets in this build");
        std::process::exit(0);
    }
    println!("{missing} required symbols did not resolve");
    std::process::exit(1);
}
