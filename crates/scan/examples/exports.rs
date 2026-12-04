//! Dump export names matching a needle from a PE file.
//!
//! Usage: `cargo run -p nukevoice-scan --example exports -- <file> [needle]`

use nukevoice_scan::exports::Exports;
use nukevoice_scan::pe::Pe;

fn main() {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: exports <file> [needle]");
        std::process::exit(2);
    };
    let needle = args.next().unwrap_or_default();

    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) => {
            eprintln!("read {path}: {error}");
            std::process::exit(1);
        }
    };
    let pe = match Pe::parse(&bytes) {
        Ok(pe) => pe,
        Err(error) => {
            eprintln!("parse {path}: {error}");
            std::process::exit(1);
        }
    };
    let exports = match Exports::parse(&pe) {
        Ok(exports) => exports,
        Err(error) => {
            eprintln!("exports {path}: {error}");
            std::process::exit(1);
        }
    };
    println!("{} exports in {path}", exports.len());
    let mut shown = 0usize;
    for export in exports.iter() {
        if needle.is_empty() || export.name.contains(&needle) {
            println!("  {:#010x}  {}", export.rva, export.name);
            shown += 1;
        }
    }
    println!("{shown} matching {needle:?}");
}
