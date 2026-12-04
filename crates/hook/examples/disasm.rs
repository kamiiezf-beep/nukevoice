//! Read a PE, name the function an RVA lands in, and decode instructions there.
//!
//! This is the offline half of the hook's discovery work: the runtime never
//! hardcodes an address, so the address has to be found once, in a build, and
//! turned into something that survives an update. Three modes:
//!
//! ```text
//! disasm <file> <rva>            decode 64 instructions at an RVA
//! disasm <file> <rva> --bytes N  print N bytes at the RVA as hex
//! disasm <file> --find <hex>     every offset matching a byte pattern
//! disasm <file> --find <hex> --limit N
//! ```
//!
//! `--find` is exact, not fuzzy: it exists to check whether a prologue copied
//! out of one build still exists in another, and a near-match would answer that
//! question with a no.

use iced_x86::{Decoder, DecoderOptions, Formatter, NasmFormatter};
use nukevoice_scan::{Functions, Pe};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        eprintln!("usage: disasm <file> <rva|--find <hex>> [--bytes N] [--limit N]");
        std::process::exit(2);
    }

    let path = &args[0];
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("cannot read {path}: {e}");
            std::process::exit(1);
        }
    };
    let pe = match Pe::parse(&bytes) {
        Ok(pe) => pe,
        Err(e) => {
            eprintln!("cannot parse {path}: {e}");
            std::process::exit(1);
        }
    };
    let functions = Functions::parse(&pe).unwrap_or_else(|e| {
        eprintln!("cannot read .pdata: {e}");
        std::process::exit(1);
    });

    println!(
        "{}: image base 0x{:X}, {} sections, {} functions",
        path,
        pe.image_base(),
        pe.sections().len(),
        functions.len()
    );
    for section in pe.sections() {
        println!(
            "  {:<8} rva 0x{:08X}  vaddr 0x{:08X}  vsize 0x{:X}  raw 0x{:X}",
            format!("{}:", section.name()),
            section.raw_pointer(),
            section.virtual_address(),
            section.virtual_size(),
            section.raw_size()
        );
    }

    let mut index = 1;
    let mut byte_len = 64 * 16;
    let mut limit = 32usize;
    let mut mode = Mode::Decode(0);
    while index < args.len() {
        match args[index].as_str() {
            "--bytes" => {
                byte_len = args.get(index + 1).and_then(|v| v.parse().ok()).unwrap_or(64);
                index += 2;
            }
            "--limit" => {
                limit = args.get(index + 1).and_then(|v| v.parse().ok()).unwrap_or(32);
                index += 2;
            }
            "--find" => {
                let hex = match args.get(index + 1) {
                    Some(hex) => hex,
                    None => {
                        eprintln!("--find needs a hex string");
                        std::process::exit(2);
                    }
                };
                let pattern = match parse_hex(hex) {
                    Some(pattern) => pattern,
                    None => {
                        eprintln!("--find: {hex:?} is not an even-length hex string");
                        std::process::exit(2);
                    }
                };
                mode = Mode::Find(pattern);
                index += 2;
            }
            other => {
                let cleaned = other.trim_start_matches("0x");
                match u32::from_str_radix(cleaned, 16) {
                    Ok(rva) => {
                        mode = Mode::Decode(rva);
                        index += 1;
                    }
                    Err(_) => {
                        eprintln!("not an RVA: {other}");
                        std::process::exit(2);
                    }
                }
            }
        }
    }

    match mode {
        Mode::Find(pattern) => find(&bytes, &pe, &pattern, limit),
        Mode::Decode(rva) => decode(&bytes, &pe, &functions, rva, byte_len),
    }
}

enum Mode {
    Decode(u32),
    Find(Vec<u8>),
}

fn parse_hex(text: &str) -> Option<Vec<u8>> {
    let cleaned: String = text
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '_')
        .collect();
    let cleaned = cleaned.trim_start_matches("0x");
    if cleaned.len() % 2 != 0 || cleaned.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(cleaned.len() / 2);
    let bytes = cleaned.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16)?;
        let lo = (pair[1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

fn find(bytes: &[u8], pe: &Pe<'_>, pattern: &[u8], limit: usize) {
    println!("searching {} bytes for {} bytes", bytes.len(), pattern.len());
    let mut hits = 0usize;
    let mut at = 0usize;
    while at + pattern.len() <= bytes.len() {
        if &bytes[at..at + pattern.len()] == pattern {
            // Turn the file offset back into an RVA by finding the section that
            // contains it. Doing it this way instead of scanning RVA by RVA
            // means the search sees padding and headers too, which is what makes
            // it trustworthy as an "absent" answer.
            let rva = offset_to_rva(pe, at);
            match rva {
                Some(rva) => println!("  hit at file 0x{at:X}  rva 0x{rva:X}"),
                None => println!("  hit at file 0x{at:X}  (not in a section)"),
            }
            hits += 1;
            if hits >= limit {
                println!("  ... stopping at {limit} hits");
                return;
            }
            at += pattern.len();
        } else {
            at += 1;
        }
    }
    println!("{hits} hit(s)");
}

fn offset_to_rva(pe: &Pe<'_>, offset: usize) -> Option<u32> {
    for section in pe.sections() {
        let start = section.raw_pointer() as usize;
        let end = start + section.raw_size() as usize;
        if offset >= start && offset < end {
            return Some(section.virtual_address() + (offset - start) as u32);
        }
    }
    None
}

fn decode(bytes: &[u8], pe: &Pe<'_>, functions: &Functions, rva: u32, byte_len: usize) {
    match functions.containing(rva) {
        Some(function) => println!(
            "rva 0x{rva:X} is inside function 0x{:X}..0x{:X} ({} bytes)",
            function.begin,
            function.end,
            function.len()
        ),
        None => println!("rva 0x{rva:X} is not inside any .pdata function"),
    }

    let offset = match pe.rva_to_offset(rva) {
        Ok(offset) => offset,
        Err(e) => {
            eprintln!("cannot map rva 0x{rva:X}: {e}");
            std::process::exit(1);
        }
    };
    let end = (offset + byte_len).min(bytes.len());
    let code = &bytes[offset..end];

    let base_ip = pe.image_base() + rva as u64;
    let mut decoder = Decoder::with_ip(64, code, base_ip, DecoderOptions::NONE);
    let mut formatter = NasmFormatter::new();
    formatter.options_mut().set_uppercase_hex(false);
    formatter.options_mut().set_hex_prefix("0x");
    formatter.options_mut().set_hex_suffix("");
    let mut output = String::new();
    let mut shown = 0usize;
    while decoder.can_decode() && shown < 64 {
        let instruction = decoder.decode();
        if instruction.is_invalid() {
            println!("  {rva:08X}  <invalid>");
            break;
        }
        output.clear();
        formatter.format(&instruction, &mut output);
        let at = (instruction.ip() - base_ip) as usize;
        let hex: String = code[at..at + instruction.len()]
            .iter()
            .map(|b| format!("{b:02X}"))
            .collect();
        println!("  +{at:04X}  {hex:<40}  {output}");
        shown += 1;
    }
}
