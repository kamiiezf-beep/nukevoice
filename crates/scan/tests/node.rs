//! Against the real module, when one is available.
//!
//! ```text
//! set NUKEVOICE_NODE=%LOCALAPPDATA%\Discord\app-1.0.9270\modules\discord_voice-1\discord_voice\discord_voice.node
//! cargo test -p nukevoice-scan --test node -- --nocapture
//! ```
//!
//! Without the variable these tests skip rather than fail, because a machine
//! with no Discord install still has to be able to build this crate. What they
//! assert is the contract the hook relies on: every symbol resolves by name, and
//! none of them is a thunk that would make a detour land in the wrong place.

use nukevoice_scan::{Exports, Functions, Pe};

const SYMBOLS: &[&str] = &[
    "?SetMicVolume@Discord@@QEAAXM@Z",
    "?SetVoiceSampleRateCap@Discord@@QEAAXI@Z",
    "?SetVoiceChannelCountCap@Discord@@QEAAXI@Z",
    "?StartRecordingRawSamples@Discord@@QEAAXV?$function@$$A6AXV?$vector@FV?$allocator@F@std@@@std@@_KH@Z@std@@@Z",
    "?SetAutomaticGainControl@Discord@@QEAAX_N@Z",
];

fn module() -> Option<Vec<u8>> {
    match std::env::var("NUKEVOICE_NODE") {
        Ok(path) => match std::fs::read(&path) {
            Ok(bytes) => Some(bytes),
            Err(e) => panic!("NUKEVOICE_NODE is set to {path} but unreadable: {e}"),
        },
        Err(_) => {
            eprintln!("skipped: NUKEVOICE_NODE is not set");
            None
        }
    }
}

#[test]
fn every_symbol_the_hook_needs_resolves_by_name() {
    let Some(bytes) = module() else {
        return;
    };
    let pe = Pe::parse(&bytes).expect("parse");
    let exports = Exports::parse(&pe).expect("exports");
    for symbol in SYMBOLS {
        let export = exports
            .by_name(symbol)
            .unwrap_or_else(|| panic!("{symbol} did not resolve"));
        assert!(export.rva != 0, "{symbol} resolved to zero");
        assert!(!export.is_forwarder(&pe), "{symbol} is a forwarded export");
    }
}

#[test]
fn no_symbol_the_hook_needs_is_a_thunk() {
    let Some(bytes) = module() else {
        return;
    };
    let pe = Pe::parse(&bytes).expect("parse");
    let exports = Exports::parse(&pe).expect("exports");
    let functions = Functions::parse(&pe).expect("pdata");
    for symbol in SYMBOLS {
        let export = exports.by_name(symbol).expect("resolved above");
        let head = pe.slice_at(export.rva, 2).expect("read head");
        let is_jump = head[0] == 0xE9 || head[0] == 0xEB || (head[0] == 0xFF && head[1] == 0x25);
        assert!(
            !is_jump,
            "{symbol} at 0x{:08X} is a jump; a detour there would patch a thunk",
            export.rva
        );
        let function = functions
            .containing(export.rva)
            .unwrap_or_else(|| panic!("{symbol} is not inside any .pdata function"));
        assert_eq!(
            function.begin, export.rva,
            "{symbol} starts {} bytes into a function",
            export.rva - function.begin
        );
    }
}

#[test]
fn the_function_table_covers_the_code_section() {
    let Some(bytes) = module() else {
        return;
    };
    let pe = Pe::parse(&bytes).expect("parse");
    let functions = Functions::parse(&pe).expect("pdata");
    let text = pe.section(".text").expect(".text");
    let covered = functions.total_bytes();
    // Every function the linker emitted is in the table, and functions do not
    // overlap, so the total has to land under the section size and land close
    // to it: padding and the odd hand-written stub account for the gap.
    let section = text.virtual_size() as u64;
    assert!(
        covered <= section,
        "{covered} bytes of functions in a {section} byte section"
    );
    assert!(
        covered * 10 > section * 8,
        "only {covered} of {section} bytes mapped - the table was read wrong"
    );
}
