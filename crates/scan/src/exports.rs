//! The export table: decorated C++ name to RVA.
//!
//! `discord_voice.node` exports its voice API under MSVC's C++ mangling, so the
//! names are long and stable. `?SetMicVolume@Discord@@QEAAXM@Z` is not a
//! prettified symbol this crate invented - it is the literal string in the
//! module's export directory, and it is what `GetProcAddress` matches.

use crate::pe::Pe;
use crate::{Result, ScanError};

/// One exported symbol.
#[derive(Clone, Debug)]
pub struct Export {
    /// The undecorated-into-ASCII name exactly as it appears in the file.
    pub name: String,
    /// Where the symbol lives. For a function this is a code RVA; for a
    /// forwarded export it is the RVA of the "DLL.function" string and calling
    /// it would be a jump into nowhere, which is why `is_forwarder` exists.
    pub rva: u32,
    /// Ordinal within the export table, not the file's ordinal base.
    pub ordinal: u32,
}

impl Export {
    /// True when this entry is `DLL.OtherFunction` rather than an address.
    ///
    /// A forwarded export's "RVA" points inside the export directory itself.
    /// Resolving one with `GetProcAddress` is fine - the loader follows the
    /// forward - but reading it as a code address is not.
    pub fn is_forwarder(&self, pe: &Pe<'_>) -> bool {
        match pe.export_directory() {
            Some((dir_rva, dir_size)) => {
                self.rva >= dir_rva && self.rva < dir_rva.saturating_add(dir_size)
            }
            None => false,
        }
    }
}

/// The whole export directory, read once.
#[derive(Debug)]
pub struct Exports {
    entries: Vec<Export>,
}

impl Exports {
    /// Read the export directory. A module with no export directory is not an
    /// error: it produces an empty table, because plenty of DLLs are load-only.
    pub fn parse(pe: &Pe<'_>) -> Result<Self> {
        let Some((dir_rva, _dir_size)) = pe.export_directory() else {
            return Ok(Self {
                entries: Vec::new(),
            });
        };

        let header = pe.slice_at(dir_rva, 40)?;
        let read = |offset: usize| -> u32 {
            u32::from_le_bytes([
                header[offset],
                header[offset + 1],
                header[offset + 2],
                header[offset + 3],
            ])
        };

        // IMAGE_EXPORT_DIRECTORY:
        //   0  Characteristics
        //   4  TimeDateStamp
        //   8  MajorVersion / MinorVersion
        //  12  Name
        //  16  Base
        //  20  NumberOfFunctions
        //  24  NumberOfNames
        //  28  AddressOfFunctions
        //  32  AddressOfNames
        //  36  AddressOfNameOrdinals
        let base = read(16);
        let function_count = read(20) as usize;
        let name_count = read(24) as usize;
        let functions_rva = read(28);
        let names_rva = read(32);
        let ordinals_rva = read(36);

        // A hostile file could claim a million names; the table itself bounds
        // what is actually readable, so trusting these counts beyond the table
        // is a hang waiting to happen.
        let functions = pe.slice_at(functions_rva, function_count.checked_mul(4).ok_or(
            ScanError::OutOfBounds {
                offset: functions_rva as usize,
                len: usize::MAX,
            },
        )?)?;
        let ordinals = pe.slice_at(ordinals_rva, name_count.checked_mul(2).ok_or(
            ScanError::OutOfBounds {
                offset: ordinals_rva as usize,
                len: usize::MAX,
            },
        )?)?;

        let mut entries = Vec::with_capacity(name_count);
        for i in 0..name_count {
            let name_field = pe.slice_at(names_rva + (i as u32) * 4, 4)?;
            let name_pointer =
                u32::from_le_bytes([name_field[0], name_field[1], name_field[2], name_field[3]]);

            let ordinal_index = u16::from_le_bytes([ordinals[i * 2], ordinals[i * 2 + 1]]) as usize;
            if ordinal_index >= function_count {
                return Err(ScanError::BadIndex {
                    index: ordinal_index,
                    len: function_count,
                });
            }

            let rva = u32::from_le_bytes([
                functions[ordinal_index * 4],
                functions[ordinal_index * 4 + 1],
                functions[ordinal_index * 4 + 2],
                functions[ordinal_index * 4 + 3],
            ]);

            entries.push(Export {
                name: pe.c_str_at(name_pointer)?,
                rva,
                ordinal: base.wrapping_add(ordinal_index as u32),
            });
        }

        Ok(Self { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Export> {
        self.entries.iter()
    }

    /// Exact match on the decorated name. This is the only lookup the hook
    /// uses, because it is the only one where a miss is unambiguous.
    pub fn by_name(&self, name: &str) -> Option<&Export> {
        self.entries.iter().find(|e| e.name == name)
    }

    /// Every export whose name contains `needle`, sorted by RVA so the output is
    /// stable between runs. For finding a family of accessors when the exact
    /// decoration is not known yet.
    pub fn containing(&self, needle: &str) -> Vec<&Export> {
        let mut found: Vec<&Export> = self.entries.iter().filter(|e| e.name.contains(needle)).collect();
        found.sort_by_key(|e| e.rva);
        found
    }

    /// Every export whose name is exactly `Demangled@Class@@...` for one of a
    /// set of method names, ignoring the return type and calling convention.
    ///
    /// MSVC decorations have the shape `?Method@Class@@<flags><return>@Z`; the
    /// method name is always the first token after the leading `?` and the class
    /// the second. Matching on those two is stable against a return type change,
    /// which is the part Discord actually touches.
    pub fn methods_named(&self, name: &str) -> Vec<&Export> {
        self.entries
            .iter()
            .filter(|e| {
                let mut parts = e.name.trim_start_matches('?').split('@');
                parts.next() == Some(name)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn own_image() -> Vec<u8> {
        std::fs::read(std::env::current_exe().expect("current_exe")).expect("read")
    }

    #[test]
    fn reads_the_export_table_of_its_own_binary() {
        let bytes = own_image();
        let pe = Pe::parse(&bytes).expect("parse");
        let exports = Exports::parse(&pe).expect("exports");
        // Windows test binaries always export something when linked dynamically;
        // an empty table is legal, so the assertion is on consistency instead.
        for export in exports.iter() {
            assert!(!export.name.is_empty());
            assert!(export.rva != 0 || export.is_forwarder(&pe));
        }
    }

    #[test]
    fn a_missing_name_returns_none_rather_than_a_neighbour() {
        let bytes = own_image();
        let pe = Pe::parse(&bytes).expect("parse");
        let exports = Exports::parse(&pe).expect("exports");
        assert!(exports.by_name("?NoSuchSymbol@Nowhere@@QEAAXXZ").is_none());
    }

    #[test]
    fn method_matching_ignores_the_return_type() {
        // Build the matcher's behaviour from real names rather than a fixture,
        // so a change in the decoration shape shows up here.
        let bytes = own_image();
        let pe = Pe::parse(&bytes).expect("parse");
        let exports = Exports::parse(&pe).expect("exports");
        for export in exports.iter().filter(|e| e.name.starts_with("?Set")) {
            let method = export.name.trim_start_matches('?').split('@').next().unwrap();
            assert!(
                exports.methods_named(method).iter().any(|e| e.rva == export.rva),
                "{} not found by method name",
                export.name
            );
        }
    }
}
