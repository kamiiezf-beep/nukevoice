//! The container: headers, sections, and the RVA-to-offset mapping every other
//! reader in this crate depends on.

use crate::{Result, ScanError};

/// `IMAGE_FILE_MACHINE_AMD64`. The only machine this crate reads. ARM64 Discord
/// builds exist; they are not what this bench ships into.
pub const MACHINE_AMD64: u16 = 0x8664;

/// `IMAGE_FILE_MACHINE_I386`, recognised only so the error message can say
/// "this is a 32-bit image" instead of "unknown".
pub const MACHINE_I386: u16 = 0x014C;

/// `IMAGE_FILE_MACHINE_ARM64`, same purpose.
pub const MACHINE_ARM64: u16 = 0xAA64;

const OPTIONAL_HEADER_PE32: u16 = 0x010B;
const OPTIONAL_HEADER_PE32_PLUS: u16 = 0x020B;

/// Data directory index 0: the export table.
const DIR_EXPORT: usize = 0;
/// Data directory index 3: the exception table, which is `.pdata` on x64.
const DIR_EXCEPTION: usize = 3;

/// One entry of the section table.
#[derive(Clone, Copy, Debug)]
pub struct Section {
    name: [u8; 8],
    virtual_size: u32,
    virtual_address: u32,
    raw_size: u32,
    raw_pointer: u32,
}

impl Section {
    /// The section's name, trimmed at the first NUL. PE names are at most eight
    /// bytes and are not NUL-terminated when they use all eight.
    pub fn name(&self) -> String {
        let end = self.name.iter().position(|&b| b == 0).unwrap_or(8);
        String::from_utf8_lossy(&self.name[..end]).into_owned()
    }

    pub fn virtual_address(&self) -> u32 {
        self.virtual_address
    }

    /// The size the section occupies in memory. Loaders round this up to the
    /// section alignment; for RVA mapping the unrounded value is what matters,
    /// with `raw_size` as the fallback for linkers that leave it zero.
    pub fn virtual_size(&self) -> u32 {
        self.virtual_size
    }

    pub fn raw_size(&self) -> u32 {
        self.raw_size
    }

    pub fn raw_pointer(&self) -> u32 {
        self.raw_pointer
    }

    /// How far this section extends in RVA space. Linkers sometimes write a
    /// `virtual_size` smaller than the raw data (or zero), so the larger of the
    /// two is the honest answer.
    fn span(&self) -> u32 {
        self.virtual_size.max(self.raw_size)
    }

    fn contains(&self, rva: u32) -> bool {
        rva >= self.virtual_address && rva < self.virtual_address.saturating_add(self.span())
    }
}

/// A parsed PE image, borrowing the file's bytes.
#[derive(Debug)]
pub struct Pe<'a> {
    bytes: &'a [u8],
    machine: u16,
    is_64: bool,
    size_of_headers: u32,
    image_base: u64,
    sections: Vec<Section>,
    directories: Vec<(u32, u32)>,
}

impl<'a> Pe<'a> {
    /// Parse the headers of a PE image.
    ///
    /// Reads only the DOS header, the NT headers, the section table and the
    /// data directories. Everything else is resolved lazily, so a 22 MB module
    /// costs the same to open as a 20 KB one.
    pub fn parse(bytes: &'a [u8]) -> Result<Self> {
        let e_lfanew = read_u32_at(bytes, 0x3C)? as usize;

        // "MZ"
        if read_u16_at(bytes, 0)? != 0x5A4D {
            return Err(ScanError::NotPe);
        }
        // "PE\0\0"
        if read_u32_at(bytes, e_lfanew)? != 0x0000_4550 {
            return Err(ScanError::NotPe);
        }

        let file_header = e_lfanew + 4;
        let machine = read_u16_at(bytes, file_header)?;
        let number_of_sections = read_u16_at(bytes, file_header + 2)? as usize;
        let size_of_optional_header = read_u16_at(bytes, file_header + 16)? as usize;

        let optional = file_header + 20;
        let magic = read_u16_at(bytes, optional)?;
        let is_64 = match magic {
            OPTIONAL_HEADER_PE32_PLUS => true,
            OPTIONAL_HEADER_PE32 => false,
            other => return Err(ScanError::UnsupportedOptionalHeader(other)),
        };

        if !matches!(machine, MACHINE_AMD64 | MACHINE_I386 | MACHINE_ARM64) {
            return Err(ScanError::UnsupportedMachine(machine));
        }

        // PE32+ keeps ImageBase at +24 as a u64; PE32 keeps it at +28 as a u32.
        let image_base = if is_64 {
            read_u64_at(bytes, optional + 24)?
        } else {
            read_u32_at(bytes, optional + 28)? as u64
        };
        let size_of_headers = read_u32_at(bytes, optional + 60)?;

        // NumberOfRvaAndSizes is at +92 in PE32 and +108 in PE32+; the
        // directories themselves follow at +96 and +112.
        let directories_offset = if is_64 { optional + 112 } else { optional + 96 };
        let directory_count = read_u32_at(bytes, if is_64 { optional + 108 } else { optional + 92 })?;
        // Cap at 16, the only value any linker has ever written. A file that
        // claims more is either corrupt or hostile, and either way there is
        // nothing past 16 this crate reads.
        let directory_count = (directory_count as usize).min(16);
        let mut directories = Vec::with_capacity(directory_count);
        for i in 0..directory_count {
            let at = directories_offset + i * 8;
            directories.push((read_u32_at(bytes, at)?, read_u32_at(bytes, at + 4)?));
        }

        let section_table = optional + size_of_optional_header;
        let mut sections = Vec::with_capacity(number_of_sections);
        for i in 0..number_of_sections {
            let at = section_table + i * 40;
            let mut name = [0u8; 8];
            let name_bytes =
                bytes.get(at..at + 8).ok_or(ScanError::OutOfBounds { offset: at, len: 8 })?;
            name.copy_from_slice(name_bytes);
            sections.push(Section {
                name,
                virtual_size: read_u32_at(bytes, at + 8)?,
                virtual_address: read_u32_at(bytes, at + 12)?,
                raw_size: read_u32_at(bytes, at + 16)?,
                raw_pointer: read_u32_at(bytes, at + 20)?,
            });
        }

        Ok(Self {
            bytes,
            machine,
            is_64,
            size_of_headers,
            image_base,
            sections,
            directories,
        })
    }

    pub fn machine(&self) -> u16 {
        self.machine
    }

    /// True for PE32+. The `.pdata` reader refuses anything else, because PE32
    /// uses `.pdata` for something entirely different.
    pub fn is_64(&self) -> bool {
        self.is_64
    }

    pub fn image_base(&self) -> u64 {
        self.image_base
    }

    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub fn sections(&self) -> &[Section] {
        &self.sections
    }

    pub fn section(&self, name: &str) -> Option<&Section> {
        self.sections.iter().find(|s| s.name() == name)
    }

    /// (RVA, Size) for a data directory, or `None` if the file declares fewer
    /// directories than the index asks for. An entry of (0, 0) means "not
    /// present" and is normalised to `None`.
    pub fn directory(&self, index: usize) -> Option<(u32, u32)> {
        match self.directories.get(index) {
            Some(&(rva, size)) if size != 0 && rva != 0 => Some((rva, size)),
            _ => None,
        }
    }

    pub fn export_directory(&self) -> Option<(u32, u32)> {
        self.directory(DIR_EXPORT)
    }

    pub fn exception_directory(&self) -> Option<(u32, u32)> {
        self.directory(DIR_EXCEPTION)
    }

    /// Turn an RVA into an offset into the file's bytes.
    ///
    /// An RVA inside the headers maps to itself, which is how the export and
    /// resource directories sometimes end up addressed. Anything else must land
    /// inside a section: a wrong answer here would be read as data and used as
    /// an address, so it is an error rather than a guess.
    pub fn rva_to_offset(&self, rva: u32) -> Result<usize> {
        if rva < self.size_of_headers {
            if (rva as usize) < self.bytes.len() {
                return Ok(rva as usize);
            }
            return Err(ScanError::UnmappedRva(rva));
        }
        for section in &self.sections {
            if section.contains(rva) {
                let delta = rva - section.virtual_address;
                let offset = section.raw_pointer.saturating_add(delta) as usize;
                if offset < self.bytes.len() {
                    return Ok(offset);
                }
                return Err(ScanError::UnmappedRva(rva));
            }
        }
        Err(ScanError::UnmappedRva(rva))
    }

    /// `len` bytes starting at an RVA, bounded-checked.
    pub fn slice_at(&self, rva: u32, len: usize) -> Result<&'a [u8]> {
        let offset = self.rva_to_offset(rva)?;
        self.bytes
            .get(offset..offset + len)
            .ok_or(ScanError::OutOfBounds { offset, len })
    }

    /// Read a NUL-terminated ASCII string starting at an RVA.
    ///
    /// Bounded by the end of the underlying bytes rather than by the section,
    /// because a string that runs off the end of the file is exactly the thing
    /// worth refusing.
    pub fn c_str_at(&self, rva: u32) -> Result<String> {
        let offset = self.rva_to_offset(rva)?;
        let rest = &self.bytes[offset..];
        let end = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or(ScanError::UnterminatedString { rva })?;
        Ok(String::from_utf8_lossy(&rest[..end]).into_owned())
    }
}

fn read_u16_at(bytes: &[u8], at: usize) -> Result<u16> {
    let slice = bytes
        .get(at..at + 2)
        .ok_or(ScanError::OutOfBounds { offset: at, len: 2 })?;
    Ok(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32_at(bytes: &[u8], at: usize) -> Result<u32> {
    let slice = bytes
        .get(at..at + 4)
        .ok_or(ScanError::OutOfBounds { offset: at, len: 4 })?;
    Ok(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn read_u64_at(bytes: &[u8], at: usize) -> Result<u64> {
    let slice = bytes
        .get(at..at + 8)
        .ok_or(ScanError::OutOfBounds { offset: at, len: 8 })?;
    let mut buf = [0u8; 8];
    buf.copy_from_slice(slice);
    Ok(u64::from_le_bytes(buf))
}

/// Truncated-file behaviour is the one thing a parser has to get right before
/// anything else, so it is tested against every header field rather than one.
#[cfg(test)]
mod tests {
    use super::*;

    /// The test binary is a real PE with real sections, which makes it the one
    /// fixture this crate can never fail to find.
    fn this_exe() -> Vec<u8> {
        let path = std::env::current_exe().expect("current_exe");
        std::fs::read(path).expect("read own binary")
    }

    #[test]
    fn parses_its_own_test_binary() {
        let bytes = this_exe();
        let pe = Pe::parse(&bytes).expect("parse");
        assert!(pe.sections().len() >= 3, "sections: {}", pe.sections().len());
        assert!(pe.section(".text").is_some(), "no .text section");
        if cfg!(target_arch = "x86_64") {
            assert!(pe.is_64());
            assert_eq!(pe.machine(), MACHINE_AMD64);
        }
    }

    #[test]
    fn every_section_maps_back_to_itself() {
        let bytes = this_exe();
        let pe = Pe::parse(&bytes).expect("parse");
        for section in pe.sections() {
            if section.raw_size() == 0 {
                continue;
            }
            let offset = pe
                .rva_to_offset(section.virtual_address())
                .expect("section start maps");
            assert_eq!(offset, section.raw_pointer() as usize, "{}", section.name());
        }
    }

    #[test]
    fn an_unmapped_rva_is_an_error_not_a_guess() {
        let bytes = this_exe();
        let pe = Pe::parse(&bytes).expect("parse");
        let err = pe.rva_to_offset(0xFFFF_F000).unwrap_err();
        assert!(matches!(err, ScanError::UnmappedRva(_)), "{err:?}");
    }

    #[test]
    fn a_file_that_is_not_a_pe_is_refused() {
        let junk = vec![0u8; 512];
        assert_eq!(Pe::parse(&junk).unwrap_err(), ScanError::NotPe);
    }

    #[test]
    fn a_truncated_header_is_refused_at_every_cut() {
        let bytes = this_exe();
        // Every cut inside the headers, before the section table can possibly
        // be complete. None of these may panic, and none may claim success.
        for cut in [0, 2, 0x20, 0x40, 0x100, 0x200] {
            let result = Pe::parse(&bytes[..cut.min(bytes.len())]);
            assert!(result.is_err(), "cut at {cut} parsed");
        }
    }

    /// A file whose headers are intact but whose body is missing parses - header
    /// parsing does not need the body - and then refuses to read outside what is
    /// actually there. That is the property that matters: the boundary is
    /// enforced on the read, not guessed at parse time.
    #[test]
    fn a_half_file_parses_but_cannot_be_read_past_its_end() {
        let bytes = this_exe();
        let half = &bytes[..bytes.len() / 2];
        let pe = Pe::parse(half).expect("headers are intact, so this is a valid PE header");
        let last_section = pe
            .sections()
            .iter()
            .filter(|s| s.raw_size() > 0)
            .last()
            .expect("a section with data");
        let far = last_section.virtual_address() + last_section.raw_size() - 1;
        assert!(
            pe.slice_at(far, 16).is_err(),
            "read past the end of the file succeeded"
        );
    }

    #[test]
    fn c_str_rejects_an_unterminated_string() {
        let bytes = this_exe();
        let pe = Pe::parse(&bytes).expect("parse");
        // Point at the last byte of the file: no NUL can follow it.
        let last = (bytes.len() - 1) as u32;
        // Only meaningful if that offset happens to be inside a section; if it
        // is not, the mapping error is equally acceptable as a refusal.
        match pe.c_str_at(last) {
            Ok(s) => panic!("read {s:?} from an unterminated field"),
            Err(ScanError::UnterminatedString { .. }) | Err(ScanError::UnmappedRva(_)) => {}
            Err(other) => panic!("unexpected error {other:?}"),
        }
    }
}
