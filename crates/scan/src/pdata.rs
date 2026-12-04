//! The exception directory - `.pdata` on x64.
//!
//! Every function the linker emits gets one `RUNTIME_FUNCTION` entry here,
//! because that is the table the operating system walks to unwind a stack. It is
//! therefore a complete, authoritative map of every function boundary in the
//! image, written by the toolchain rather than by anyone guessing.
//!
//! For this crate that map answers one question: given an RVA, which function is
//! it inside? That matters because a large fraction of an optimised x64 image is
//! thunks - a three-byte jump to the real body. A hook that resolves an exported
//! name and patches the address it got is patching the thunk, which works until
//! the compiler decides to inline the thunk away. Knowing the containing function
//! is what lets the hook check whether it landed on a jump and follow it.

use crate::pe::Pe;
use crate::Result;

/// One `RUNTIME_FUNCTION`: a half-open RVA range and where its unwind data is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Function {
    pub begin: u32,
    /// One past the last byte. Half-open, so `end - begin` is the size.
    pub end: u32,
    pub unwind_info: u32,
}

impl Function {
    pub fn len(&self) -> u32 {
        self.end.saturating_sub(self.begin)
    }

    pub fn is_empty(&self) -> bool {
        self.end <= self.begin
    }

    pub fn contains(&self, rva: u32) -> bool {
        rva >= self.begin && rva < self.end
    }
}

/// The whole `.pdata` table. Sorted by start address, which is how the linker
/// writes it and what makes binary search valid.
#[derive(Debug)]
pub struct Functions {
    entries: Vec<Function>,
}

impl Functions {
    /// Read the exception directory. A PE32 file has no `.pdata` in this sense,
    /// so a 32-bit image produces an empty table rather than a fabricated one.
    pub fn parse(pe: &Pe<'_>) -> Result<Self> {
        if !pe.is_64() {
            return Ok(Self {
                entries: Vec::new(),
            });
        }
        let Some((dir_rva, dir_size)) = pe.exception_directory() else {
            return Ok(Self {
                entries: Vec::new(),
            });
        };

        // Trim to whole entries. A linker is not supposed to write a partial
        // one, but a truncated download will, and 12 bytes is the stride.
        let count = (dir_size as usize) / 12;
        let bytes = pe.slice_at(dir_rva, count * 12)?;

        let mut entries = Vec::with_capacity(count);
        for i in 0..count {
            let at = i * 12;
            let begin = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
            let end = u32::from_le_bytes([
                bytes[at + 4],
                bytes[at + 5],
                bytes[at + 6],
                bytes[at + 7],
            ]);
            let unwind_info = u32::from_le_bytes([
                bytes[at + 8],
                bytes[at + 9],
                bytes[at + 10],
                bytes[at + 11],
            ]);
            // A zero-length entry carries no information and would break the
            // "half open" contract for the address it starts at.
            if end > begin {
                entries.push(Function {
                    begin,
                    end,
                    unwind_info,
                });
            }
        }

        // Binary search below requires this, and the linker does not strictly
        // promise it across fused sections.
        entries.sort_by_key(|f| f.begin);
        Ok(Self { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Function> {
        self.entries.iter()
    }

    /// The function containing `rva`, if any. Binary search over the sorted
    /// table: one lookup per hook install, not per sample.
    pub fn containing(&self, rva: u32) -> Option<&Function> {
        let index = match self.entries.binary_search_by(|f| {
            if f.contains(rva) {
                std::cmp::Ordering::Equal
            } else if f.begin > rva {
                std::cmp::Ordering::Greater
            } else {
                std::cmp::Ordering::Less
            }
        }) {
            Ok(i) => i,
            Err(_) => return None,
        };
        self.entries.get(index)
    }

    /// Total bytes covered by functions. Compared against the size of `.text`
    /// this is a decent sanity check that the table was read at the right offset.
    pub fn total_bytes(&self) -> u64 {
        self.entries.iter().map(|f| f.len() as u64).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own_image() -> Vec<u8> {
        std::fs::read(std::env::current_exe().expect("current_exe")).expect("read")
    }

    #[test]
    fn reads_a_sorted_function_table_from_its_own_binary() {
        let bytes = own_image();
        let pe = Pe::parse(&bytes).expect("parse");
        let functions = Functions::parse(&pe).expect("pdata");
        if !cfg!(target_arch = "x86_64") {
            return;
        }
        assert!(functions.len() > 100, "only {} functions", functions.len());
        let mut previous = 0;
        for function in functions.iter() {
            assert!(function.begin >= previous, "table not sorted");
            assert!(function.end > function.begin);
            previous = function.begin;
        }
    }

    #[test]
    fn every_function_finds_itself() {
        let bytes = own_image();
        let pe = Pe::parse(&bytes).expect("parse");
        let functions = Functions::parse(&pe).expect("pdata");
        if functions.is_empty() {
            return;
        }
        for function in functions.iter().take(200) {
            let found = functions.containing(function.begin).expect("begin not found");
            assert!(found.contains(function.begin));
            // The last byte is inside; one past is not.
            let last = function.end - 1;
            assert!(functions.containing(last).is_some(), "last byte of {function:?}");
            assert!(
                functions.containing(function.end).map(|f| f.begin) != Some(function.begin),
                "end is exclusive"
            );
        }
    }

    #[test]
    fn an_address_outside_text_is_not_inside_anything() {
        let bytes = own_image();
        let pe = Pe::parse(&bytes).expect("parse");
        let functions = Functions::parse(&pe).expect("pdata");
        assert!(functions.containing(0xFFFF_F000).is_none());
    }
}
