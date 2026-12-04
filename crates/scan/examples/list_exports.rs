//! List every export in a PE, with the function it starts.
//!
//! ```text
//! cargo run --release -p nukevoice-scan --example list_exports -- <path to a PE>
//! cargo run --release -p nukevoice-scan --example list_exports -- <path> nukevoice
//! ```
//!
//! The optional second argument filters by substring, which is how you answer
//! "did my DLL actually export the entry point" without a dependency on
//! `dumpbin`, which a machine with only mingw does not have.
//!
//! Exit code is 0 when at least one export matched, and 1 when the filter found
//! nothing - so a build script can assert an export exists.

use nukevoice_scan::{Exports, Functions, Pe};

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: list_exports <path to a PE> [name filter]");
        std::process::exit(2);
    };
    let filter = args.next();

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
            eprintln!("{path} is not a usable PE: {e}");
            std::process::exit(1);
        }
    };
    let exports = match Exports::parse(&pe) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("export table unreadable: {e}");
            std::process::exit(1);
        }
    };
    let functions = Functions::parse(&pe).unwrap_or_else(|e| {
        eprintln!("exception table unreadable: {e}");
        std::process::exit(1);
    });

    println!();
    println!("{path}");
    println!(
        "  {} exports, {} functions, image base 0x{:X}",
        exports.len(),
        functions.len(),
        pe.image_base()
    );
    println!();

    let mut listed: Vec<_> = exports
        .iter()
        .filter(|e| match &filter {
            Some(needle) => e.name.contains(needle.as_str()),
            None => true,
        })
        .collect();
    listed.sort_by_key(|e| e.rva);

    for export in &listed {
        let where_ = match functions.containing(export.rva) {
            Some(function) => format!(
                "0x{:08X}+{:<5} ({} B)",
                function.begin,
                export.rva - function.begin,
                function.len()
            ),
            None => "-".to_string(),
        };
        let forward = if export.is_forwarder(&pe) {
            "  [forwarded]"
        } else {
            ""
        };
        println!("  0x{:08X}  {:<24} {}{}", export.rva, where_, export.name, forward);
    }

    println!();
    if listed.is_empty() {
        match &filter {
            Some(needle) => println!("no export contains {needle:?}"),
            None => println!("this module exports nothing"),
        }
        std::process::exit(1);
    }
    println!("{} shown", listed.len());
}
