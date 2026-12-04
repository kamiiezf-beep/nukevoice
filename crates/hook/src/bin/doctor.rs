//! Answer the only question worth asking before injecting: will the hook
//! resolve its symbols in the build that is actually installed?
//!
//! ```
//! nukevoice-doctor
//! nukevoice-doctor --all
//! nukevoice-doctor --node C:\path\to\discord_voice.node
//! ```
//!
//! # Why this is a separate binary and not a paragraph
//!
//! The hook resolves every symbol by name at runtime and refuses to install any
//! rail it cannot resolve. That is the right behaviour, but it means a Discord
//! update produces a hook that silently does less than the user asked for unless
//! they read a log. This reads the installed module on disk, with the same parser
//! the hook uses, and says in one table whether all six names are present and
//! whether each lands on a real function start.
//!
//! It reads a file. It does not open a process, does not write anything, and has
//! no opinion about whether Discord is running.
//!
//! # What "real code" means
//!
//! The x64 exception directory lists every function's beginning and length. A
//! symbol whose RVA equals the start of one of those entries is a function the
//! detour engine can decode and patch. A symbol that lands *inside* a larger
//! function, or in a section with no unwind data, is not necessarily broken —
//! but it is not what the hook expects, and saying so here is cheaper than
//! finding out from a refused detour.

use std::path::PathBuf;

use nukevoice_scan::names;
use nukevoice_scan::{Exports, Functions, Pe};

/// The six symbols, in the order they matter: rails first (they find the
/// instance), then the settings applied once it is found.
struct Wanted {
    role: &'static str,
    label: &'static str,
    decorated: &'static [u8],
}

const WANTED: &[Wanted] = &[
    Wanted {
        role: "rail",
        label: "SetVoiceSampleRateCap",
        decorated: names::SAMPLE_RATE_CAP,
    },
    Wanted {
        role: "rail",
        label: "SetMicVolume",
        decorated: names::MIC_VOLUME,
    },
    Wanted {
        role: "rail",
        label: "StartRecordingRawSamples",
        decorated: names::RAW_TAP,
    },
    Wanted {
        role: "action",
        label: "SetAutomaticGainControl",
        decorated: names::AGC_OFF,
    },
    Wanted {
        role: "action",
        label: "SetNoiseSuppression",
        decorated: names::NOISE_SUPPRESSION,
    },
    Wanted {
        role: "action",
        label: "SetAudioInputBypassSystemProcessing",
        decorated: names::BYPASS_SYSTEM_PROCESSING,
    },
];

fn main() {
    let mut args = std::env::args().skip(1);
    let mut explicit: Option<PathBuf> = None;
    let mut all = false;

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--node" => match args.next() {
                Some(path) => explicit = Some(PathBuf::from(path)),
                None => fail("--node needs a path"),
            },
            "--all" => all = true,
            "--help" | "-h" => {
                usage();
                std::process::exit(0);
            }
            other => fail(&format!("unexpected argument {other}")),
        }
    }

    let explicit_path = explicit.clone();
    let installs = match explicit.take() {
        Some(path) => {
            if !path.is_file() {
                fail(&format!("{} is not a file", path.display()));
            }
            vec![Install {
                client: "explicit".to_string(),
                version: String::new(),
                node: path,
            }]
        }
        None => discover(),
    };

    if installs.is_empty() {
        println!("no discord_voice.node found under %LOCALAPPDATA%");
        println!("looked in: {}", roots().iter().map(|r| r.display().to_string()).collect::<Vec<_>>().join(", "));
        println!();
        println!("pass one with --node <path> if Discord lives somewhere else.");
        std::process::exit(2);
    }

    println!("nukevoice-doctor");
    println!();
    if explicit_path.is_none() {
        println!("found {} install{}", installs.len(), plural(installs.len()));
        for install in &installs {
            println!("  {:<18} {:<10} {}", install.client, install.version, install.node.display());
        }
        println!();
    }

    let mut worst = 0;
    // Newest first, and every install is checked: Discord keeps old app
    // directories around, and the one that answers is the one that launched.
    for install in if all { &installs[..] } else { &installs[..1] } {
        worst = worst.max(examine(install));
    }
    std::process::exit(worst);
}

fn examine(install: &Install) -> i32 {
    println!("{}", install.node.display());
    let bytes = match std::fs::read(&install.node) {
        Ok(bytes) => bytes,
        Err(e) => {
            println!("  cannot read: {e}");
            return 1;
        }
    };
    let pe = match Pe::parse(&bytes) {
        Ok(pe) => pe,
        Err(e) => {
            println!("  not a readable module: {e}");
            return 1;
        }
    };
    let exports = match Exports::parse(&pe) {
        Ok(exports) => exports,
        Err(e) => {
            println!("  export directory unreadable: {e}");
            return 1;
        }
    };
    let functions = match Functions::parse(&pe) {
        Ok(functions) => functions,
        Err(e) => {
            println!("  exception directory unreadable: {e}");
            return 1;
        }
    };

    println!(
        "  {} x64, image base 0x{:X}, {} B, {} exports, {} functions",
        if pe.is_64() { "PE32+" } else { "PE32" },
        pe.image_base(),
        bytes.len(),
        exports.len(),
        functions.len()
    );
    println!();
    println!(
        "  {:<7}{:<38}{:>10}{:>8}  {}",
        "role", "symbol", "rva", "size", "verdict"
    );

    let mut missing = 0;
    for wanted in WANTED {
        // The names are C strings in the hook; the export table wants a &str.
        let name = String::from_utf8_lossy(wanted.decorated);
        let name = name.trim_end_matches('\0');
        let Some(export) = exports.by_name(name) else {
            println!(
                "  {:<7}{:<38}{:>10}{:>8}  MISSING",
                wanted.role, wanted.label, "-", "-"
            );
            missing += 1;
            continue;
        };
        let rva = export.rva;
        match functions.containing(rva) {
            Some(function) if function.begin == rva => {
                println!(
                    "  {:<7}{:<38}{:>10}{:>8}  real code",
                    wanted.role,
                    wanted.label,
                    format!("0x{rva:08X}"),
                    function.len()
                );
            }
            Some(function) => {
                println!(
                    "  {:<7}{:<38}{:>10}{:>8}  inside a function starting at 0x{:08X}, not at its start",
                    wanted.role,
                    wanted.label,
                    format!("0x{rva:08X}"),
                    function.len(),
                    function.begin
                );
                missing += 1;
            }
            None => {
                println!(
                    "  {:<7}{:<38}{:>10}{:>8}  exported but not a function (thunk or data)",
                    wanted.role,
                    wanted.label,
                    format!("0x{rva:08X}"),
                    "-"
                );
                missing += 1;
            }
        }
    }
    println!();

    if missing == 0 {
        println!("  ready. the hook resolves all six names in this build.");
        println!(
            "  inject with:  nukevoice-inject --name Discord.exe --wait 120 nukevoice_hook.dll"
        );
        println!("  the voice module only loads on the first voice-channel join.");
        0
    } else {
        println!("  NOT ready: {missing} of {} symbols are unusable in this build.", WANTED.len());
        println!("  the hook will log which rail it skipped and install the rest.");
        println!("  nukevoice-scan is what finds these by name, so the fix is a parser or");
        println!("  a name update, never a new hardcoded offset.");
        1
    }
}

/// One Discord install's voice module.
struct Install {
    client: String,
    version: String,
    node: PathBuf,
}

/// Where the four Windows clients keep their app directories.
fn roots() -> Vec<PathBuf> {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return Vec::new();
    };
    let local = PathBuf::from(local);
    ["Discord", "DiscordPTB", "DiscordCanary", "DiscordDevelopment"]
        .iter()
        .map(|name| local.join(name))
        .filter(|path| path.is_dir())
        .collect()
}

/// Every `discord_voice.node` under every root, newest version first.
fn discover() -> Vec<Install> {
    let mut out = Vec::new();
    for root in roots() {
        let client = root
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let app = entry.path();
            let Some(name) = app.file_name().map(|n| n.to_string_lossy().to_string()) else {
                continue;
            };
            let Some(version) = name.strip_prefix("app-") else {
                continue;
            };
            let modules = app.join("modules");
            let Ok(modules) = std::fs::read_dir(&modules) else {
                continue;
            };
            for module in modules.flatten() {
                let node = module
                    .path()
                    .join("discord_voice")
                    .join("discord_voice.node");
                if node.is_file() {
                    out.push(Install {
                        client: client.clone(),
                        version: version.to_string(),
                        node,
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| version_key(&b.version).cmp(&version_key(&a.version)));
    out
}

/// `1.0.9270` compared as numbers, not as text, so 1.0.10000 outranks 1.0.9270.
fn version_key(version: &str) -> Vec<u64> {
    version
        .split('.')
        .map(|part| part.parse::<u64>().unwrap_or(0))
        .collect()
}

fn plural(count: usize) -> &'static str {
    if count == 1 {
        ""
    } else {
        "s"
    }
}

fn usage() {
    eprintln!(
        "usage: nukevoice-doctor [--all] [--node <path>]\n\
         \n\
         Reads the installed discord_voice.node and reports whether the hook's six\n\
         symbols resolve to real function starts. Read-only, no process touched.\n\
         \n\
           --all               check every app directory, not just the newest\n\
           --node <path>       check a specific module (a dump, another client)\n\
           --help              this\n\
         \n\
         exit 0 ready, 1 a symbol is unusable, 2 nothing found"
    );
}

fn fail(message: &str) -> ! {
    eprintln!("nukevoice-doctor: {message}");
    std::process::exit(2);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_numerically_not_lexically() {
        assert!(version_key("1.0.10000") > version_key("1.0.9270"));
        assert_eq!(version_key("1.0.9270"), vec![1, 0, 9270]);
        assert_eq!(version_key("garbage"), vec![0]);
    }

    #[test]
    fn every_wanted_symbol_is_a_c_string() {
        for wanted in WANTED {
            assert_eq!(
                *wanted.decorated.last().unwrap(),
                0,
                "{} is not NUL terminated",
                wanted.label
            );
            assert!(wanted.decorated.len() > 8, "{} is too short", wanted.label);
        }
    }
}
