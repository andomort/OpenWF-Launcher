//! Small, read-only PE32/PE32+ import-table reader.
//!
//! The launcher only needs DLL names, so this parser deliberately skips the
//! import address thunk tables and never executes or maps the image. A
//! `Read + Seek` reader is bounded by the total image length, and only small
//! headers, descriptors, and DLL names are read instead of the whole binary.

use std::fmt;
use std::fs::File;
use std::io::{self, Cursor, Read, Seek, SeekFrom};
use std::path::Path;

const DOS_HEADER_MINIMUM: usize = 64;
const PE_SIGNATURE: &[u8; 4] = b"PE\0\0";
const IMAGE_FILE_MACHINE_I386: u16 = 0x014c;
const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const OPTIONAL_MAGIC_PE32: u16 = 0x010b;
const OPTIONAL_MAGIC_PE32_PLUS: u16 = 0x020b;
const IMPORT_DIRECTORY_INDEX: u32 = 1;
const IMPORT_DESCRIPTOR_BYTES: usize = 20;
const SECTION_HEADER_BYTES: usize = 40;
const MAX_IMPORT_DESCRIPTORS: usize = 4096;
const MAX_DLL_NAME_BYTES: usize = 260;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PeArchitecture {
    X64,
    X86,
}

impl PeArchitecture {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::X64 => "x64",
            Self::X86 => "x86",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeImports {
    pub(crate) architecture: PeArchitecture,
    /// Sorted, deduplicated, lowercase DLL names from IMAGE_IMPORT_DESCRIPTOR.
    pub(crate) dlls: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PeError {
    NotMz,
    TruncatedDosHeader,
    InvalidPeOffset(u32),
    InvalidPeSignature,
    UnsupportedMachine(u16),
    UnsupportedOptionalMagic(u16),
    MachineMagicMismatch { machine: u16, magic: u16 },
    TruncatedOptionalHeader,
    UnsupportedOptionalHeaderSize(usize),
    TruncatedSectionTable,
    InvalidImportDirectoryRva(u32),
    TruncatedImportDirectory,
    UnterminatedImportDirectory,
    InvalidImportNameRva { descriptor: usize, rva: u32 },
    EmptyImportName { rva: u32 },
    TruncatedImportName { rva: u32 },
    InvalidImportNameByte { rva: u32 },
    ImportNameTooLong { rva: u32 },
    Io(String),
}

impl fmt::Display for PeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotMz => formatter.write_str("file does not begin with MZ"),
            Self::TruncatedDosHeader => formatter.write_str("DOS header is truncated"),
            Self::InvalidPeOffset(offset) => {
                write!(
                    formatter,
                    "PE header offset 0x{offset:08X} is outside the file"
                )
            }
            Self::InvalidPeSignature => formatter.write_str("PE signature is missing"),
            Self::UnsupportedMachine(machine) => {
                write!(formatter, "unsupported COFF machine 0x{machine:04X}")
            }
            Self::UnsupportedOptionalMagic(magic) => {
                write!(formatter, "unsupported optional-header magic 0x{magic:04X}")
            }
            Self::MachineMagicMismatch { machine, magic } => write!(
                formatter,
                "COFF machine 0x{machine:04X} does not match optional-header magic 0x{magic:04X}"
            ),
            Self::TruncatedOptionalHeader => {
                formatter.write_str("optional header or data directories are truncated")
            }
            Self::UnsupportedOptionalHeaderSize(size) => {
                write!(formatter, "optional header size {size} is too small")
            }
            Self::TruncatedSectionTable => formatter.write_str("section table is truncated"),
            Self::InvalidImportDirectoryRva(rva) => {
                write!(
                    formatter,
                    "import directory RVA 0x{rva:08X} is not file-backed"
                )
            }
            Self::TruncatedImportDirectory => formatter.write_str("import descriptor is truncated"),
            Self::UnterminatedImportDirectory => {
                formatter.write_str("import descriptor table has no null terminator")
            }
            Self::InvalidImportNameRva { descriptor, rva } => write!(
                formatter,
                "import descriptor {descriptor} has invalid DLL-name RVA 0x{rva:08X}"
            ),
            Self::EmptyImportName { rva } => {
                write!(formatter, "DLL name at RVA 0x{rva:08X} is empty")
            }
            Self::TruncatedImportName { rva } => {
                write!(formatter, "DLL name at RVA 0x{rva:08X} is truncated")
            }
            Self::InvalidImportNameByte { rva } => {
                write!(
                    formatter,
                    "DLL name at RVA 0x{rva:08X} has non-printable bytes"
                )
            }
            Self::ImportNameTooLong { rva } => {
                write!(formatter, "DLL name at RVA 0x{rva:08X} is too long")
            }
            Self::Io(message) => write!(formatter, "could not read PE image: {message}"),
        }
    }
}

impl std::error::Error for PeError {}

#[derive(Debug, Clone, Copy)]
struct Section {
    virtual_address: u32,
    virtual_size: u32,
    raw_pointer: u32,
    raw_size: u32,
}

fn io_failure(error: io::Error) -> PeError {
    PeError::Io(error.to_string())
}

fn field_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice: [u8; 4] = bytes.get(offset..offset.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(slice))
}

struct BoundedReader<R> {
    inner: R,
    total_len: u64,
}

impl<R: Read + Seek> BoundedReader<R> {
    fn new(mut inner: R) -> Result<Self, PeError> {
        let total_len = inner.seek(SeekFrom::End(0)).map_err(io_failure)?;
        Ok(Self { inner, total_len })
    }

    fn contains(&self, offset: u64, length: usize) -> bool {
        offset
            .checked_add(length as u64)
            .is_some_and(|end| end <= self.total_len)
    }

    fn read_exact(&mut self, offset: u64, buffer: &mut [u8]) -> Result<(), PeError> {
        if !self.contains(offset, buffer.len()) {
            return Err(PeError::Io(
                "attempted read beyond the PE image length".to_owned(),
            ));
        }
        self.inner
            .seek(SeekFrom::Start(offset))
            .map_err(io_failure)?;
        self.inner.read_exact(buffer).map_err(io_failure)
    }

    fn u16_at(&mut self, offset: u64) -> Result<Option<u16>, PeError> {
        if !self.contains(offset, 2) {
            return Ok(None);
        }
        let mut buffer = [0_u8; 2];
        self.read_exact(offset, &mut buffer)?;
        Ok(Some(u16::from_le_bytes(buffer)))
    }

    fn u32_at(&mut self, offset: u64) -> Result<Option<u32>, PeError> {
        if !self.contains(offset, 4) {
            return Ok(None);
        }
        let mut buffer = [0_u8; 4];
        self.read_exact(offset, &mut buffer)?;
        Ok(Some(u32::from_le_bytes(buffer)))
    }

    fn bytes_at(&mut self, offset: u64, length: usize) -> Result<Option<Vec<u8>>, PeError> {
        if !self.contains(offset, length) {
            return Ok(None);
        }
        let mut buffer = vec![0_u8; length];
        self.read_exact(offset, &mut buffer)?;
        Ok(Some(buffer))
    }
}

fn rva_to_file_offset(
    rva: u32,
    total_len: u64,
    size_of_headers: u32,
    sections: &[Section],
) -> Option<u64> {
    if rva < size_of_headers {
        let offset = u64::from(rva);
        return (offset < total_len).then_some(offset);
    }
    for section in sections {
        let Some(delta) = rva.checked_sub(section.virtual_address) else {
            continue;
        };
        let mapped_size = section.virtual_size.max(section.raw_size);
        if delta >= mapped_size {
            continue;
        }
        // Bytes beyond SizeOfRawData are zero-filled in memory, not present in
        // the file. Refuse to translate an import that points into that gap.
        if delta >= section.raw_size {
            return None;
        }
        let raw = u64::from(section.raw_pointer) + u64::from(delta);
        return (raw < total_len).then_some(raw);
    }
    None
}

fn read_dll_name<R: Read + Seek>(
    reader: &mut BoundedReader<R>,
    offset: u64,
    rva: u32,
) -> Result<String, PeError> {
    if offset >= reader.total_len {
        return Err(PeError::TruncatedImportName { rva });
    }
    let available = reader.total_len - offset;
    let length = available.min(MAX_DLL_NAME_BYTES as u64) as usize;
    let mut bytes = vec![0_u8; length];
    reader.read_exact(offset, &mut bytes)?;
    let mut name = Vec::new();
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == 0 {
            if name.is_empty() {
                return Err(PeError::EmptyImportName { rva });
            }
            return String::from_utf8(name).map_err(|_| PeError::InvalidImportNameByte { rva });
        }
        if index >= MAX_DLL_NAME_BYTES - 1 {
            return Err(PeError::ImportNameTooLong { rva });
        }
        if !(0x20..=0x7e).contains(byte) {
            return Err(PeError::InvalidImportNameByte { rva });
        }
        name.push(byte.to_ascii_lowercase());
    }
    if length < MAX_DLL_NAME_BYTES {
        Err(PeError::TruncatedImportName { rva })
    } else {
        Err(PeError::ImportNameTooLong { rva })
    }
}

/// Parse a PE32 or PE32+ image and return its static import DLL names.
///
/// Delay-load imports, bound imports, and runtime `LoadLibrary` calls are not
/// part of the image import directory and are intentionally out of scope.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn parse_imports(bytes: &[u8]) -> Result<PeImports, PeError> {
    parse_imports_from_reader(Cursor::new(bytes))
}

/// Parse a PE image directly from disk. Only headers, section headers, import
/// descriptors, and imported DLL names are read; the rest of the binary is
/// skipped with absolute seeks.
pub(crate) fn parse_imports_from_file(path: &Path) -> Result<PeImports, PeError> {
    parse_imports_from_reader(File::open(path).map_err(io_failure)?)
}

fn parse_imports_from_reader<R: Read + Seek>(reader: R) -> Result<PeImports, PeError> {
    let mut reader = BoundedReader::new(reader)?;
    if reader.total_len < 2 {
        return Err(PeError::NotMz);
    }
    let mut dos_magic = [0_u8; 2];
    reader.read_exact(0, &mut dos_magic)?;
    if dos_magic != *b"MZ" {
        return Err(PeError::NotMz);
    }
    if reader.total_len < DOS_HEADER_MINIMUM as u64 {
        return Err(PeError::TruncatedDosHeader);
    }
    let pe_offset = reader.u32_at(0x3c)?.ok_or(PeError::TruncatedDosHeader)?;
    let pe = u64::from(pe_offset);
    if pe.checked_add(24).is_none_or(|end| end > reader.total_len) {
        return Err(PeError::InvalidPeOffset(pe_offset));
    }
    let mut pe_signature = [0_u8; 4];
    reader.read_exact(pe, &mut pe_signature)?;
    if pe_signature != *PE_SIGNATURE {
        return Err(PeError::InvalidPeSignature);
    }
    let machine = reader
        .u16_at(pe + 4)?
        .expect("validated COFF machine field");
    let section_count = reader
        .u16_at(pe + 6)?
        .expect("validated COFF section count") as usize;
    let optional_size = reader
        .u16_at(pe + 20)?
        .expect("validated COFF optional-header size") as usize;
    let optional = pe + 24;
    let optional_end = optional
        .checked_add(optional_size as u64)
        .ok_or(PeError::TruncatedOptionalHeader)?;
    if optional_end > reader.total_len || optional_size < 2 {
        return Err(PeError::TruncatedOptionalHeader);
    }
    let magic = reader
        .u16_at(optional)?
        .expect("validated optional-header magic");
    let architecture = match magic {
        OPTIONAL_MAGIC_PE32_PLUS => PeArchitecture::X64,
        OPTIONAL_MAGIC_PE32 => PeArchitecture::X86,
        other => return Err(PeError::UnsupportedOptionalMagic(other)),
    };
    if machine != IMAGE_FILE_MACHINE_I386 && machine != IMAGE_FILE_MACHINE_AMD64 {
        return Err(PeError::UnsupportedMachine(machine));
    }
    let expected_machine = match architecture {
        PeArchitecture::X64 => IMAGE_FILE_MACHINE_AMD64,
        PeArchitecture::X86 => IMAGE_FILE_MACHINE_I386,
    };
    if machine != expected_machine {
        return Err(PeError::MachineMagicMismatch { machine, magic });
    }
    let directory_count_offset = match architecture {
        PeArchitecture::X64 => 108_usize,
        PeArchitecture::X86 => 92_usize,
    };
    if optional_size < directory_count_offset + 4 {
        return Err(PeError::UnsupportedOptionalHeaderSize(optional_size));
    }
    let directory_count = reader
        .u32_at(optional + directory_count_offset as u64)?
        .expect("validated optional-header directory count");
    if directory_count <= IMPORT_DIRECTORY_INDEX {
        return Ok(PeImports {
            architecture,
            dlls: Vec::new(),
        });
    }
    let import_directory_entry = directory_count_offset + 4 + (IMPORT_DIRECTORY_INDEX as usize * 8);
    if optional_size < import_directory_entry + 8 {
        return Err(PeError::UnsupportedOptionalHeaderSize(optional_size));
    }
    let import_rva = reader
        .u32_at(optional + import_directory_entry as u64)?
        .expect("validated import directory entry");
    let size_of_headers = reader
        .u32_at(optional + 60)?
        .expect("validated SizeOfHeaders field");
    let section_table = optional_end;
    let section_table_bytes = section_count
        .checked_mul(SECTION_HEADER_BYTES)
        .ok_or(PeError::TruncatedSectionTable)?;
    let Some(table) = reader.bytes_at(section_table, section_table_bytes)? else {
        return Err(PeError::TruncatedSectionTable);
    };
    let sections = (0..section_count)
        .map(|index| {
            let offset = index * SECTION_HEADER_BYTES;
            Section {
                virtual_size: field_u32(&table, offset + 8).expect("validated section field"),
                virtual_address: field_u32(&table, offset + 12).expect("validated section field"),
                raw_size: field_u32(&table, offset + 16).expect("validated section field"),
                raw_pointer: field_u32(&table, offset + 20).expect("validated section field"),
            }
        })
        .collect::<Vec<_>>();
    if import_rva == 0 {
        return Ok(PeImports {
            architecture,
            dlls: Vec::new(),
        });
    }
    let import_offset =
        rva_to_file_offset(import_rva, reader.total_len, size_of_headers, &sections)
            .ok_or(PeError::InvalidImportDirectoryRva(import_rva))?;
    let mut dlls = Vec::new();
    let mut terminated = false;
    for descriptor in 0..MAX_IMPORT_DESCRIPTORS {
        let offset = import_offset
            .checked_add((descriptor * IMPORT_DESCRIPTOR_BYTES) as u64)
            .ok_or(PeError::TruncatedImportDirectory)?;
        let Some(descriptor_bytes) = reader.bytes_at(offset, IMPORT_DESCRIPTOR_BYTES)? else {
            return Err(PeError::TruncatedImportDirectory);
        };
        let original_first_thunk =
            field_u32(&descriptor_bytes, 0).expect("validated descriptor field");
        let time_date_stamp = field_u32(&descriptor_bytes, 4).expect("validated descriptor field");
        let forwarder_chain = field_u32(&descriptor_bytes, 8).expect("validated descriptor field");
        let name_rva = field_u32(&descriptor_bytes, 12).expect("validated descriptor field");
        let first_thunk = field_u32(&descriptor_bytes, 16).expect("validated descriptor field");
        if original_first_thunk == 0
            && time_date_stamp == 0
            && forwarder_chain == 0
            && name_rva == 0
            && first_thunk == 0
        {
            terminated = true;
            break;
        }
        if name_rva == 0 {
            return Err(PeError::InvalidImportNameRva {
                descriptor,
                rva: name_rva,
            });
        }
        let name_offset =
            rva_to_file_offset(name_rva, reader.total_len, size_of_headers, &sections).ok_or(
                PeError::InvalidImportNameRva {
                    descriptor,
                    rva: name_rva,
                },
            )?;
        let name = read_dll_name(&mut reader, name_offset, name_rva)?;
        dlls.push(name);
    }
    if !terminated {
        return Err(PeError::UnterminatedImportDirectory);
    }
    dlls.sort_unstable();
    dlls.dedup();
    Ok(PeImports { architecture, dlls })
}

#[cfg(test)]
pub(crate) fn synthetic_pe(architecture: PeArchitecture, dlls: &[&str]) -> Vec<u8> {
    const PE_OFFSET: usize = 0x80;
    const OPTIONAL_OFFSET: usize = PE_OFFSET + 24;
    const SECTION_RAW: usize = 0x200;
    const SECTION_RVA: u32 = 0x1000;
    const SECTION_SIZE: usize = 0x800;
    let optional_size = match architecture {
        PeArchitecture::X64 => 0xf0,
        PeArchitecture::X86 => 0xe0,
    };
    let section_header = OPTIONAL_OFFSET + optional_size;
    let mut bytes = vec![0_u8; SECTION_RAW + SECTION_SIZE];
    bytes[0..2].copy_from_slice(b"MZ");
    bytes[0x3c..0x40].copy_from_slice(&(PE_OFFSET as u32).to_le_bytes());
    bytes[PE_OFFSET..PE_OFFSET + 4].copy_from_slice(PE_SIGNATURE);
    let machine = match architecture {
        PeArchitecture::X64 => IMAGE_FILE_MACHINE_AMD64,
        PeArchitecture::X86 => IMAGE_FILE_MACHINE_I386,
    };
    bytes[PE_OFFSET + 4..PE_OFFSET + 6].copy_from_slice(&machine.to_le_bytes());
    bytes[PE_OFFSET + 6..PE_OFFSET + 8].copy_from_slice(&1_u16.to_le_bytes());
    bytes[PE_OFFSET + 20..PE_OFFSET + 22].copy_from_slice(&(optional_size as u16).to_le_bytes());
    let magic = match architecture {
        PeArchitecture::X64 => OPTIONAL_MAGIC_PE32_PLUS,
        PeArchitecture::X86 => OPTIONAL_MAGIC_PE32,
    };
    bytes[OPTIONAL_OFFSET..OPTIONAL_OFFSET + 2].copy_from_slice(&magic.to_le_bytes());
    bytes[OPTIONAL_OFFSET + 56..OPTIONAL_OFFSET + 60].copy_from_slice(&0x2000_u32.to_le_bytes());
    bytes[OPTIONAL_OFFSET + 60..OPTIONAL_OFFSET + 64]
        .copy_from_slice(&(SECTION_RAW as u32).to_le_bytes());
    let (directory_count_offset, data_directories_offset) = match architecture {
        PeArchitecture::X64 => (108_usize, 112_usize),
        PeArchitecture::X86 => (92_usize, 96_usize),
    };
    bytes[OPTIONAL_OFFSET + directory_count_offset..OPTIONAL_OFFSET + directory_count_offset + 4]
        .copy_from_slice(&16_u32.to_le_bytes());
    if !dlls.is_empty() {
        bytes[OPTIONAL_OFFSET + data_directories_offset + 8
            ..OPTIONAL_OFFSET + data_directories_offset + 12]
            .copy_from_slice(&SECTION_RVA.to_le_bytes());
    }
    let section = &mut bytes[section_header..section_header + SECTION_HEADER_BYTES];
    section[8..12].copy_from_slice(&(SECTION_SIZE as u32).to_le_bytes());
    section[12..16].copy_from_slice(&SECTION_RVA.to_le_bytes());
    section[16..20].copy_from_slice(&(SECTION_SIZE as u32).to_le_bytes());
    section[20..24].copy_from_slice(&(SECTION_RAW as u32).to_le_bytes());
    let mut name_offset = 0x300_usize;
    for (index, dll) in dlls.iter().enumerate() {
        let descriptor = SECTION_RAW + index * IMPORT_DESCRIPTOR_BYTES;
        let name_rva = SECTION_RVA + (name_offset - SECTION_RAW) as u32;
        bytes[descriptor + 12..descriptor + 16].copy_from_slice(&name_rva.to_le_bytes());
        bytes[descriptor + 16..descriptor + 20].copy_from_slice(&(name_rva + 0x100).to_le_bytes());
        let name_bytes = dll.as_bytes();
        bytes[name_offset..name_offset + name_bytes.len()].copy_from_slice(name_bytes);
        bytes[name_offset + name_bytes.len()] = 0;
        name_offset += name_bytes.len() + 1;
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_IMPORT_DESCRIPTORS, PeArchitecture, PeError, parse_imports, parse_imports_from_file,
        parse_imports_from_reader, synthetic_pe,
    };
    use std::fs;
    use std::io::{self, Cursor, Read, Seek, SeekFrom};
    use tempfile::tempdir;

    struct CountingReader<R> {
        inner: R,
        bytes_read: usize,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let count = self.inner.read(buffer)?;
            self.bytes_read += count;
            Ok(count)
        }
    }

    impl<R: Seek> Seek for CountingReader<R> {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.inner.seek(position)
        }
    }

    #[test]
    fn parses_pe32_plus_imports_and_normalizes_names() {
        let image = synthetic_pe(
            PeArchitecture::X64,
            &["KERNEL32.dll", "MSVCP110.dll", "d3d9.dll", "KERNEL32.DLL"],
        );
        let parsed = parse_imports(&image).unwrap();
        assert_eq!(parsed.architecture, PeArchitecture::X64);
        assert_eq!(parsed.dlls, ["d3d9.dll", "kernel32.dll", "msvcp110.dll"]);
    }

    #[test]
    fn parses_pe32_imports_with_the_32_bit_directory_layout() {
        let image = synthetic_pe(
            PeArchitecture::X86,
            &["XInput1_3.dll", "MSVCR110.dll", "user32.dll"],
        );
        let parsed = parse_imports(&image).unwrap();
        assert_eq!(parsed.architecture, PeArchitecture::X86);
        assert_eq!(parsed.dlls, ["msvcr110.dll", "user32.dll", "xinput1_3.dll"]);
    }

    #[test]
    fn accepts_a_valid_image_without_an_import_directory() {
        let image = synthetic_pe(PeArchitecture::X64, &[]);
        let parsed = parse_imports(&image).unwrap();
        assert!(parsed.dlls.is_empty());
    }

    #[test]
    fn rejects_non_pe_and_truncated_headers() {
        assert_eq!(parse_imports(b""), Err(PeError::NotMz));
        assert_eq!(parse_imports(b"MZ"), Err(PeError::TruncatedDosHeader));
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[0] = b'X';
        assert_eq!(parse_imports(&image), Err(PeError::NotMz));
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image.truncate(0xb8);
        assert_eq!(parse_imports(&image), Err(PeError::TruncatedOptionalHeader));
    }

    #[test]
    fn rejects_invalid_offsets_signature_machine_and_optional_magic() {
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[0x3c..0x40].copy_from_slice(&0xffff_fff0_u32.to_le_bytes());
        assert!(matches!(
            parse_imports(&image),
            Err(PeError::InvalidPeOffset(0xffff_fff0))
        ));

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[0x80] = b'X';
        assert_eq!(parse_imports(&image), Err(PeError::InvalidPeSignature));

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[0x84..0x86].copy_from_slice(&0x1234_u16.to_le_bytes());
        assert_eq!(
            parse_imports(&image),
            Err(PeError::UnsupportedMachine(0x1234))
        );

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[0x98..0x9a].copy_from_slice(&0x020c_u16.to_le_bytes());
        assert_eq!(
            parse_imports(&image),
            Err(PeError::UnsupportedOptionalMagic(0x020c))
        );
    }

    #[test]
    fn reports_arm64_as_an_unsupported_machine_before_mismatch() {
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[0x84..0x86].copy_from_slice(&0xaa64_u16.to_le_bytes());
        assert_eq!(
            parse_imports(&image),
            Err(PeError::UnsupportedMachine(0xaa64))
        );
    }

    #[test]
    fn parses_from_a_file_and_seeks_past_large_file_bodies() {
        let image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll", "xinput1_3.dll"]);
        let file = tempdir().unwrap();
        let path = file.path().join("large-synthetic.exe");
        let mut large = image.clone();
        large.resize(large.len() + 8 * 1024 * 1024, 0xcc);
        fs::write(&path, &large).unwrap();
        let from_file = parse_imports_from_file(&path).unwrap();
        assert_eq!(from_file.architecture, PeArchitecture::X64);
        assert_eq!(from_file.dlls, ["kernel32.dll", "xinput1_3.dll"]);

        let mut counted = CountingReader {
            inner: Cursor::new(&large),
            bytes_read: 0,
        };
        let parsed = parse_imports_from_reader(&mut counted);
        // The reader type itself must implement Read + Seek; use &mut to verify
        // the parser only needs that interface.
        let parsed = parsed.unwrap();
        assert_eq!(parsed.dlls, ["kernel32.dll", "xinput1_3.dll"]);
        assert!(
            counted.bytes_read < 4096,
            "PE parser read {} bytes instead of seeking",
            counted.bytes_read
        );
    }

    #[test]
    fn rejects_truncated_or_invalid_section_tables() {
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[0x86..0x88].copy_from_slice(&0xffff_u16.to_le_bytes());
        assert_eq!(parse_imports(&image), Err(PeError::TruncatedSectionTable));

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[0x98..0x9a].copy_from_slice(&0x010b_u16.to_le_bytes());
        assert!(matches!(
            parse_imports(&image),
            Err(PeError::MachineMagicMismatch { .. })
        ));
    }

    #[test]
    fn rejects_out_of_bounds_import_directory_and_name_rvas() {
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        // Import directory entry is at optional + 112 + 8.
        let import_entry = 0x98 + 112 + 8;
        image[import_entry..import_entry + 4].copy_from_slice(&0xffff_fff0_u32.to_le_bytes());
        assert_eq!(
            parse_imports(&image),
            Err(PeError::InvalidImportDirectoryRva(0xffff_fff0))
        );

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        let descriptor = 0x200;
        image[descriptor + 12..descriptor + 16].copy_from_slice(&0x0000_00ff_u32.to_le_bytes());
        assert!(matches!(
            parse_imports(&image),
            Err(PeError::EmptyImportName { .. })
        ));

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        let name_rva = 0x1000 + (0x300 - 0x200) as u32;
        image[descriptor + 12..descriptor + 16].copy_from_slice(&name_rva.to_le_bytes());
        let raw_size = 0x200 + (0x300 - 0x280); // directory near the raw-data end
        image[0x98 + 0xf0 + 16..0x98 + 0xf0 + 20].copy_from_slice(&(raw_size as u32).to_le_bytes());
        image.truncate(0x280 + 8);
        assert!(parse_imports(&image).is_err());
    }

    #[test]
    fn rejects_truncated_unterminated_and_unprintable_import_names() {
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        let name_raw = 0x300;
        image[name_raw..name_raw + 260].fill(b'a');
        image[name_raw..name_raw + 12].copy_from_slice(b"kernel32.dll");
        assert!(matches!(
            parse_imports(&image),
            Err(PeError::ImportNameTooLong { .. })
        ));

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image[name_raw + 3] = 0x01;
        assert!(matches!(
            parse_imports(&image),
            Err(PeError::InvalidImportNameByte { .. })
        ));

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image.truncate(name_raw + 5);
        // Descriptor itself is still readable, but its name runs past EOF.
        assert!(matches!(
            parse_imports(&image),
            Err(PeError::TruncatedImportName { .. })
        ));
    }

    #[test]
    fn rejects_truncated_descriptor_list_and_missing_terminator() {
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        image.truncate(0x200 + 10);
        assert_eq!(
            parse_imports(&image),
            Err(PeError::TruncatedImportDirectory)
        );

        let mut image = synthetic_pe(PeArchitecture::X64, &["k.dll"]);
        let raw_size = MAX_IMPORT_DESCRIPTORS * 20 + 0x100;
        image.resize(0x200 + raw_size, 0);
        let section_header = 0x98 + 0xf0;
        image[section_header + 8..section_header + 12]
            .copy_from_slice(&(raw_size as u32).to_le_bytes());
        image[section_header + 16..section_header + 20]
            .copy_from_slice(&(raw_size as u32).to_le_bytes());
        let name_raw = 0x200 + MAX_IMPORT_DESCRIPTORS * 20 + 0x80;
        let name_rva = 0x1000 + (name_raw - 0x200) as u32;
        image[name_raw..name_raw + 6].copy_from_slice(b"k.dll\0");
        for index in 0..MAX_IMPORT_DESCRIPTORS {
            let offset = 0x200 + index * 20;
            image[offset + 12..offset + 16].copy_from_slice(&name_rva.to_le_bytes());
            image[offset + 16..offset + 20].copy_from_slice(&1_u32.to_le_bytes());
        }
        assert_eq!(
            parse_imports(&image),
            Err(PeError::UnterminatedImportDirectory)
        );
    }

    #[test]
    fn rejects_imports_in_zero_filled_virtual_space_or_outside_file_backing() {
        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        let section_header = 0x98 + 0xf0;
        // Keep the section mapped but make its raw-data pointer outside the file.
        image[section_header + 20..section_header + 24]
            .copy_from_slice(&0xffff_fff0_u32.to_le_bytes());
        assert_eq!(
            parse_imports(&image),
            Err(PeError::InvalidImportDirectoryRva(0x1000))
        );

        let mut image = synthetic_pe(PeArchitecture::X64, &["kernel32.dll"]);
        let section_header = 0x98 + 0xf0;
        image[section_header + 8..section_header + 12].copy_from_slice(&0x3000_u32.to_le_bytes());
        image[section_header + 16..section_header + 20].copy_from_slice(&0x300_u32.to_le_bytes());
        let descriptor = 0x200;
        // 0x2000 is inside VirtualSize but beyond SizeOfRawData (zero-filled).
        image[descriptor + 12..descriptor + 16].copy_from_slice(&0x2000_u32.to_le_bytes());
        assert!(matches!(
            parse_imports(&image),
            Err(PeError::InvalidImportNameRva { descriptor: 0, .. })
        ));
    }
}
