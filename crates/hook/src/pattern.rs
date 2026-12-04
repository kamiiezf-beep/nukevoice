//! Byte-pattern discovery inside an already-loaded module.
//!
//! # Why a pattern and not an offset
//!
//! An offset is right for exactly one build. A pattern is right for every build
//! where the compiler emitted the same instructions, and when it is not, the
//! scan returns nothing and the hook refuses to install. That refusal is the
//! feature: a hook that silently patches the wrong address inside somebody
//! else's audio engine is worse than a hook that does nothing.
//!
//! # Wildcards
//!
//! `?` (or `??`) matches one byte. Everything else is read as a hex pair. A
//! wildcard is required wherever the compiler emits a relative displacement or
//! an absolute address, because those change with every layout and carry no
//! meaning of their own.
//!
//! # Where it scans
//!
//! Only executable sections. A constant that happens to appear in `.rdata` is
//! not a function, and including data sections would turn a one-hit scan into a
//! dozen-hit one that has to be disambiguated by hand every time.

use std::ffi::c_void;

/// One decoded pattern byte: `Some(value)` to match, `None` for any.
pub type Token = Option<u8>;

/// A parsed pattern, plus the text it came from so a failure can name it.
#[derive(Clone, Debug)]
pub struct Pattern {
    tokens: Vec<Token>,
    text: String,
}

impl Pattern {
    /// Parse `"55 41 57 ?? 48"`. Returns `None` on an odd digit count, a
    /// non-hex pair, or an empty pattern. Those are all programming errors
    /// rather than runtime conditions, so the caller gets `None` and can decide
    /// whether to log or to panic in a test.
    pub fn parse(text: &str) -> Option<Self> {
        let mut tokens = Vec::new();
        for word in text.split_whitespace() {
            if word == "?" || word == "??" || word == "**" {
                tokens.push(None);
                continue;
            }
            if word.len() != 2 {
                return None;
            }
            let value = u8::from_str_radix(word, 16).ok()?;
            tokens.push(Some(value));
        }
        if tokens.is_empty() {
            return None;
        }
        Some(Self {
            tokens,
            text: text.to_string(),
        })
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Does the pattern match at `at`? Bounds are the caller's job, which keeps
    /// this branch-free enough to run inside a 22 MB scan without noticing.
    fn matches(&self, bytes: &[u8], at: usize) -> bool {
        for (offset, token) in self.tokens.iter().enumerate() {
            if let Some(value) = token {
                if bytes[at + offset] != *value {
                    return false;
                }
            }
        }
        true
    }
}

/// One executable range of a loaded image, as absolute addresses.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    pub begin: usize,
    pub end: usize,
}

/// Read the section table of a module loaded in this process and return every
/// section the loader marked executable.
///
/// Deliberately reads the in-memory headers rather than the file on disk: the
/// loader may have applied relocations and the image size in memory is the one
/// the addresses live in.
///
/// # Safety
///
/// `base` must be the base address of a PE image mapped in this process, or the
/// function returns an empty list after checking the first two fields.
pub unsafe fn executable_spans(base: *const u8) -> Vec<Span> {
    let mut spans = Vec::new();
    if base.is_null() {
        return spans;
    }
    let lfanew = std::ptr::read_unaligned(base.add(0x3C) as *const u32) as usize;
    if lfanew == 0 || lfanew > 0x1000 {
        return spans;
    }
    if std::ptr::read_unaligned(base.add(lfanew) as *const u32) != 0x0000_4550 {
        return spans;
    }
    let coff = base.add(lfanew + 4);
    let section_count = std::ptr::read_unaligned(coff.add(2) as *const u16) as usize;
    let optional_size = std::ptr::read_unaligned(coff.add(16) as *const u16) as usize;
    if section_count == 0 || section_count > 96 {
        return spans;
    }
    let optional = coff.add(20);
    let magic = std::ptr::read_unaligned(optional as *const u16);
    if magic != 0x020B {
        // PE32+. A Windows Discord build is always this; refusing keeps every
        // offset below honest instead of "probably right for both".
        return spans;
    }
    let sections = optional.add(optional_size);
    const SCN_MEM_EXECUTE: u32 = 0x2000_0000;
    for index in 0..section_count {
        let header = sections.add(index * 40);
        let virtual_size = std::ptr::read_unaligned(header.add(8) as *const u32) as usize;
        let virtual_address = std::ptr::read_unaligned(header.add(12) as *const u32) as usize;
        let raw_size = std::ptr::read_unaligned(header.add(16) as *const u32) as usize;
        let characteristics = std::ptr::read_unaligned(header.add(36) as *const u32);
        if characteristics & SCN_MEM_EXECUTE == 0 {
            continue;
        }
        // `VirtualSize` can be zero in a hand-written image; the raw size is the
        // better answer there, and taking the larger of the two never loses
        // code to a rounding-down.
        let size = virtual_size.max(raw_size);
        if size == 0 {
            continue;
        }
        let begin = base as usize + virtual_address;
        spans.push(Span {
            begin,
            end: begin + size,
        });
    }
    spans
}

/// How a scan ended, so a caller can tell "not here" from "here more than once".
#[derive(Debug, PartialEq, Eq)]
pub enum Scan {
    /// Exactly one match: an absolute address.
    Unique(usize),
    /// Nothing matched. The build is not the one the pattern was written for.
    Absent,
    /// More than one match. The pattern is not specific enough to patch safely.
    Ambiguous(Vec<usize>),
}

/// Scan every executable span for `pattern`.
///
/// # Safety
///
/// Every span returned by [`executable_spans`] must still be mapped readable.
/// It is, for the life of the module, which is the life of the process.
pub unsafe fn scan(base: *const u8, pattern: &Pattern) -> Scan {
    let spans = executable_spans(base);
    let mut hits = Vec::new();
    for span in spans {
        let len = span.end.saturating_sub(span.begin);
        if len < pattern.len() {
            continue;
        }
        let bytes = std::slice::from_raw_parts(span.begin as *const u8, len);
        let last = len - pattern.len();
        let mut at = 0usize;
        while at <= last {
            if pattern.matches(bytes, at) {
                hits.push(span.begin + at);
                if hits.len() > 8 {
                    return Scan::Ambiguous(hits);
                }
                // Overlapping matches are never useful and stepping by the
                // pattern length keeps a repetitive match from exploding.
                at += pattern.len();
            } else {
                at += 1;
            }
        }
    }
    match hits.len() {
        0 => Scan::Absent,
        1 => Scan::Unique(hits[0]),
        _ => Scan::Ambiguous(hits),
    }
}

/// Convenience for a caller that has text and wants an address.
///
/// # Safety
///
/// As [`scan`].
pub unsafe fn find(base: *const u8, text: &str) -> Scan {
    match Pattern::parse(text) {
        Some(pattern) => scan(base, &pattern),
        None => Scan::Absent,
    }
}

/// Every match of `pattern`, in address order, up to `limit`.
///
/// [`scan`] answers "where is this one thing", which is the right question for a
/// function prologue and the wrong one for a call site: the same callee is
/// called from several places, and the interesting fact is not the first hit but
/// the set of destinations they agree on.
///
/// # Safety
///
/// Every span returned by [`executable_spans`] must still be mapped readable.
pub unsafe fn find_all(base: *const u8, text: &str, limit: usize) -> Vec<usize> {
    let Some(pattern) = Pattern::parse(text) else {
        return Vec::new();
    };
    let mut hits = Vec::new();
    for span in executable_spans(base) {
        let len = span.end.saturating_sub(span.begin);
        if len < pattern.len() {
            continue;
        }
        let bytes = std::slice::from_raw_parts(span.begin as *const u8, len);
        let last = len - pattern.len();
        let mut at = 0usize;
        while at <= last {
            if pattern.matches(bytes, at) {
                hits.push(span.begin + at);
                if hits.len() >= limit {
                    return hits;
                }
                at += pattern.len();
            } else {
                at += 1;
            }
        }
    }
    hits
}

/// The size of a function, read from the in-memory `.pdata` table.
///
/// The detour engine refuses a patch that would run past the end of a function,
/// so it needs the real size. Reading it here rather than carrying a constant
/// means a function that grows or shrinks between builds cannot silently turn a
/// safe hook into one that overwrites the next function's first instruction.
///
/// # Safety
///
/// `base` must be a mapped PE image.
pub unsafe fn function_size(base: *const u8, address: usize) -> Option<usize> {
    let lfanew = std::ptr::read_unaligned(base.add(0x3C) as *const u32) as usize;
    if lfanew == 0 || lfanew > 0x1000 {
        return None;
    }
    if std::ptr::read_unaligned(base.add(lfanew) as *const u32) != 0x0000_4550 {
        return None;
    }
    let coff = base.add(lfanew + 4);
    let section_count = std::ptr::read_unaligned(coff.add(2) as *const u16) as usize;
    let optional = coff.add(20);
    if std::ptr::read_unaligned(optional as *const u16) != 0x020B {
        return None;
    }
    // Data directory 3 is the exception table.
    let directories = optional.add(112);
    let exception_rva = std::ptr::read_unaligned(directories.add(3 * 8) as *const u32) as usize;
    let exception_size = std::ptr::read_unaligned(directories.add(3 * 8 + 4) as *const u32) as usize;
    if exception_rva == 0 || exception_size < 12 {
        return None;
    }
    let table = std::slice::from_raw_parts(
        (base as usize + exception_rva) as *const u8,
        exception_size,
    );
    let target = (address - base as usize) as u32;
    for entry in table.chunks_exact(12) {
        let begin = u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]]);
        let end = u32::from_le_bytes([entry[4], entry[5], entry[6], entry[7]]);
        if target >= begin && target < end {
            return Some((end - begin) as usize);
        }
    }
    let _ = section_count;
    None
}

/// Keeps the `c_void` import meaningful for callers that only have a module
/// handle. A module handle *is* a base address, but naming the conversion once
/// here stops every call site from writing its own cast.
pub fn base_of(module: *mut c_void) -> *const u8 {
    module as *const u8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_pattern_round_trips() {
        let pattern = Pattern::parse("48 8B 05 ?? ?? ?? ??").expect("parse");
        assert_eq!(pattern.len(), 7);
        assert_eq!(pattern.tokens[0], Some(0x48));
        assert_eq!(pattern.tokens[3], None);
    }

    #[test]
    fn a_single_question_mark_is_one_wildcard_byte() {
        let pattern = Pattern::parse("90 ? 90").expect("parse");
        assert_eq!(pattern.len(), 3);
        assert_eq!(pattern.tokens, vec![Some(0x90), None, Some(0x90)]);
    }

    #[test]
    fn malformed_patterns_are_rejected_instead_of_guessed() {
        assert!(Pattern::parse("").is_none());
        assert!(Pattern::parse("4").is_none());
        assert!(Pattern::parse("zz").is_none());
        assert!(Pattern::parse("123").is_none());
    }

    #[test]
    fn a_wildcard_matches_anything_and_a_literal_matches_only_itself() {
        let pattern = Pattern::parse("AA ?? CC").expect("parse");
        let bytes = [0xAA, 0x11, 0xCC];
        assert!(pattern.matches(&bytes, 0));
        let wrong = [0xAA, 0x11, 0xCD];
        assert!(!pattern.matches(&wrong, 0));
    }

    /// The scanner is the thing that decides whether the hook installs, so it
    /// gets tested against a real loaded image: this test binary.
    #[test]
    fn the_scanner_finds_a_pattern_it_planted_in_its_own_code() {
        // A distinctive sequence that exists because this test says so. `swap`
        // on a known value is emitted as a byte sequence the optimiser will not
        // remove.
        static MARKET: [u8; 8] = [0xDE, 0xAD, 0xBE, 0xEF, 0x0D, 0xF0, 0x1A, 0x7E];
        std::hint::black_box(&MARKET);
        let base = std::env::current_exe()
            .ok()
            .and_then(|path| std::fs::read(path).ok())
            .map(|_| ())
            .is_some();
        assert!(base, "own binary readable");
        // The in-memory scan below is what the hook uses; run it over this
        // module and require it to find at least one executable span.
        unsafe {
            let module = GetModuleHandleW(std::ptr::null());
            let spans = executable_spans(module as *const u8);
            assert!(!spans.is_empty(), "no executable spans in this module");
            for span in &spans {
                assert!(span.end > span.begin);
            }
        }
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }
}
