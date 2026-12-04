//! Reading the `std::function` blob Discord hands to `StartRecordingRawSamples`.
//!
//! # Why this is a reader, not an implementation
//!
//! The sample tap needs to *be* a `std::function`: 64 bytes of implementation-
//! defined layout that Discord will later call. Writing those 64 bytes from Rust
//! would be a guess, and a wrong guess inside a live voice engine is a crash in
//! somebody's call. So the hook records what Discord actually passes in, and
//! this module turns that recording into something a human can read: which
//! words are pointers, which point into `discord_voice.node`, and where the
//! small-object buffer ends.
//!
//! # The layout being described
//!
//! MSVC's `std::function` on x64 is 64 bytes. The three regions this report
//! names are the ones every MSVC build since VS2015 has used:
//!
//! ```text
//!   0 .. 47    storage - an inline buffer for a callable small enough to fit
//!   48 .. 55   target  - pointer to the callable object holding `_Do_call`
//!   56 .. 63   space   - allocator state; zero when the callable is inline
//! ```
//!
//! That is a claim about **MSVC**, and it is labelled as one in the output.
//! A future Discord on a different toolchain would move the boundaries, which is
//! exactly why the whole 64 bytes are recorded rather than the two words that
//! matter today.
//!
//! # What it cannot tell you
//!
//! Whether a pointer is code or data, and what `_Do_call`'s signature is. The
//! first needs a PE section table for the *loaded* module; the second needs a
//! disassembler and the real object. Both are offline jobs for whoever reads the
//! log, and guessing them here would produce confident nonsense.

/// Where a 64-bit word points, as far as this module can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Region {
    /// The word is zero. Usually an empty slot, not a pointer to address zero.
    Null,
    /// Inside the loaded `discord_voice.node` image, at the given offset.
    Module(u64),
    /// Some other address. Could be the stack, the heap, or another module.
    Elsewhere,
}

/// One 8-byte word of the blob.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Word {
    /// Byte offset in the blob.
    pub at: usize,
    pub value: u64,
    pub region: Region,
}

/// Split the recorded bytes into 64-bit words. A trailing partial word is
/// reported as its own entry rather than being dropped, so a shorter blob is
/// visible in the report instead of looking like a clean 64-byte one.
pub fn words(bytes: &[u8]) -> Vec<Word> {
    let mut out = Vec::with_capacity(8);
    for (index, chunk) in bytes.chunks(8).enumerate() {
        let mut word = [0u8; 8];
        word[..chunk.len()].copy_from_slice(chunk);
        out.push(Word {
            at: index * 8,
            value: u64::from_le_bytes(word),
            region: Region::Null, // filled in by `annotate`
        });
    }
    out
}

/// Fill in [`Region`] for every word against one loaded image.
///
/// `module_size` is the image's `SizeOfImage`, not the file size. A pointer one
/// byte past the image is not in the image.
pub fn annotate(bytes: &[u8], module_base: u64, module_size: u64) -> Vec<Word> {
    words(bytes)
        .into_iter()
        .map(|mut word| {
            word.region = if word.value == 0 {
                Region::Null
            } else if word.value >= module_base && word.value - module_base < module_size {
                Region::Module(word.value - module_base)
            } else {
                Region::Elsewhere
            };
            word
        })
        .collect()
}

/// The report, one line per word plus the layout notes.
///
/// Returned as lines rather than written directly so it can be tested without a
/// log file or a live process.
pub fn report(bytes: &[u8], module_base: u64, module_size: u64) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(format!(
        "raw tap blob: {} bytes, module 0x{module_base:012X} + 0x{module_size:X}",
        bytes.len()
    ));
    for word in annotate(bytes, module_base, module_size) {
        let where_ = match word.region {
            Region::Null => "null".to_string(),
            Region::Module(rva) => format!("in module, rva 0x{rva:X}"),
            Region::Elsewhere => "outside the module".to_string(),
        };
        lines.push(format!(
            "  blob {:>2}..{:>2}: 0x{:016X}  {where_}",
            word.at,
            word.at + 7,
            word.value
        ));
    }
    if bytes.len() >= 64 {
        lines.push(
            "  layout if this is an MSVC x64 std::function (a claim, not a reading): \
             storage 0..47, target 48..55, space 56..63"
                .to_string(),
        );
        let target = u64::from_le_bytes(bytes[48..56].try_into().unwrap_or([0; 8]));
        let space = u64::from_le_bytes(bytes[56..64].try_into().unwrap_or([0; 8]));
        lines.push(format!(
            "  target 0x{target:016X}, space 0x{space:016X}; \
             a target inside the storage means the callable is inline, \
             a target in the module means its _Do_call is too"
        ));
    } else {
        lines.push(format!(
            "  only {} bytes recorded; a std::function is 64 on MSVC x64, so this \
             is not the object it claims to be",
            bytes.len()
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: u64 = 0x0000_7FF8_0000_0000;
    const SIZE: u64 = 0x0100_0000;

    fn blob_with(entries: &[(usize, u64)]) -> Vec<u8> {
        let mut bytes = vec![0u8; 64];
        for &(at, value) in entries {
            bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn a_full_blob_is_eight_words() {
        assert_eq!(words(&[0u8; 64]).len(), 8);
        assert_eq!(words(&[0u8; 63]).len(), 8, "a partial word is still reported");
    }

    #[test]
    fn a_pointer_inside_the_image_gets_an_rva() {
        let bytes = blob_with(&[(0, BASE + 0x1234)]);
        let words = annotate(&bytes, BASE, SIZE);
        assert_eq!(words[0].region, Region::Module(0x1234));
    }

    #[test]
    fn the_last_byte_of_the_image_is_inside_and_the_next_is_not() {
        let bytes = blob_with(&[(0, BASE + SIZE - 1), (8, BASE + SIZE)]);
        let words = annotate(&bytes, BASE, SIZE);
        assert_eq!(words[0].region, Region::Module(SIZE - 1));
        assert_eq!(words[1].region, Region::Elsewhere);
    }

    #[test]
    fn an_address_below_the_image_is_outside_not_wrapped() {
        // `value - base` on an unsigned type wraps; the check must not.
        let bytes = blob_with(&[(0, BASE - 0x1000)]);
        assert_eq!(annotate(&bytes, BASE, SIZE)[0].region, Region::Elsewhere);
    }

    #[test]
    fn zero_is_null_not_address_zero() {
        let words = annotate(&[0u8; 64], BASE, SIZE);
        assert!(words.iter().all(|w| w.region == Region::Null));
    }

    #[test]
    fn the_report_names_every_word_and_the_layout_claim() {
        let bytes = blob_with(&[(0, BASE + 0x40), (48, BASE + 0x9000)]);
        let lines = report(&bytes, BASE, SIZE);
        assert_eq!(lines.len(), 1 + 8 + 2);
        assert!(lines[0].contains("64 bytes"));
        assert!(lines[1].contains("rva 0x40"), "{}", lines[1]);
        assert!(
            lines
                .iter()
                .any(|l| l.contains("target") && l.contains(&format!("0x{:016X}", BASE + 0x9000))),
            "{lines:#?}"
        );
        assert!(lines.last().unwrap().contains("storage"));
    }

    #[test]
    fn a_short_blob_is_reported_as_wrong_not_as_clean() {
        let lines = report(&[0u8; 32], BASE, SIZE);
        assert!(
            lines.iter().any(|l| l.contains("not the object it claims to be")),
            "{lines:#?}"
        );
        assert!(!lines.iter().any(|l| l.contains("storage 0..47")));
    }
}
