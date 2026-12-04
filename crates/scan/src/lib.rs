//! `nukevoice-scan` - a read-only PE reader.
//!
//! # Why this exists instead of a table of offsets
//!
//! Every hook written against Discord's voice module that this author has read
//! carries a hardcoded offset. They work until the next update, and then they
//! are wrong in the worst possible way: the offset still points somewhere, it
//! just points at the wrong function, and the hook calls it.
//!
//! `discord_voice.node` exports 275 decorated C++ symbols with their actual
//! names - `?SetMicVolume@Discord@@QEAAXM@Z` and its friends. That is a stable
//! interface in the only sense that matters: Discord cannot rename it without
//! breaking their own build. So this crate reads the export table, and the hook
//! resolves what it needs by name at runtime.
//!
//! What it reads, and nothing else:
//!
//! * the DOS and NT headers, to find the section table and the data directories
//! * the section table, to turn an RVA into a file offset
//! * the export directory, to map a decorated name to an RVA
//! * the exception directory (`.pdata`) on x64, to say which function an RVA
//!   falls inside - useful when a symbol is a jump thunk and the body lives
//!   somewhere else
//!
//! Every read is bounds-checked against the slice it was given. A truncated or
//! malformed file produces `Err`, never a panic and never a wrong answer that
//! looks right, because a hook built on an unverified RVA is worse than a hook
//! that refused to load.

#![deny(unsafe_code)]
#![deny(clippy::all)]

pub mod exports;
pub mod names;
pub mod pdata;
pub mod pe;

pub use exports::{Export, Exports};
pub use pdata::{Function, Functions};
pub use pe::{Pe, Section};

/// Everything that can go wrong while reading a PE file.
///
/// Deliberately fine-grained: when a hook fails to resolve its symbols, the
/// difference between "this is not a PE" and "this is a PE but the export
/// directory is stripped" is the whole diagnosis.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScanError {
    /// The file is shorter than the headers it claims to have.
    Truncated { wanted: usize, have: usize },
    /// The MZ or PE signature is absent.
    NotPe,
    /// A machine type this crate does not read. Only x64 is supported.
    UnsupportedMachine(u16),
    /// The optional header magic is neither PE32 nor PE32+.
    UnsupportedOptionalHeader(u16),
    /// An RVA does not fall inside any section or inside the headers.
    UnmappedRva(u32),
    /// A structure ran past the end of the file.
    OutOfBounds { offset: usize, len: usize },
    /// An index into the export tables was outside its own table.
    BadIndex { index: usize, len: usize },
    /// A string in the export table was not terminated inside its section.
    UnterminatedString { rva: u32 },
}

impl std::fmt::Display for ScanError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { wanted, have } => {
                write!(f, "file truncated: wanted {wanted} bytes, have {have}")
            }
            Self::NotPe => write!(f, "not a PE file (missing MZ or PE signature)"),
            Self::UnsupportedMachine(m) => write!(f, "unsupported machine type 0x{m:04X}"),
            Self::UnsupportedOptionalHeader(m) => {
                write!(f, "unsupported optional header magic 0x{m:04X}")
            }
            Self::UnmappedRva(rva) => write!(f, "RVA 0x{rva:X} is not inside any section"),
            Self::OutOfBounds { offset, len } => {
                write!(f, "read of {len} bytes at 0x{offset:X} runs past the end")
            }
            Self::BadIndex { index, len } => {
                write!(f, "index {index} is outside a table of {len} entries")
            }
            Self::UnterminatedString { rva } => {
                write!(f, "string at RVA 0x{rva:X} has no terminator")
            }
        }
    }
}

impl std::error::Error for ScanError {}

pub type Result<T> = std::result::Result<T, ScanError>;
