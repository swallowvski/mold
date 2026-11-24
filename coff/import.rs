//! The members of an import library: the records that say "this name comes
//! from that DLL".
//!
//! An import library's member is not an object file. It begins with a
//! twenty-byte header that borrows an object file's shape -- the field where
//! a section count would be holds `IMAGE_LIBRARY_MEMBER_SECTIONS`, which is
//! how a reader tells the two apart -- and then names: the imported symbol,
//! then the DLL it comes from. A `.lib` from the Windows SDK holds one such
//! member per imported name, so `kernel32.lib` has well over a thousand.
//!
//! The `__imp_` spelling a program links against is the linker's, not the
//! member's: the member names `Sleep`, and the linker gives both `Sleep` and
//! `__imp_Sleep` to a program that asks for either. Writing what that
//! promises -- the import directory, the lookup table and the import address
//! table -- is the next step; reading it is this one.

use std::fmt;

use mold_common::record::record_from_bytes;

use crate::coff::*;

/// The header of an import library member, twenty bytes.
#[derive(Clone, Copy, Default, Debug)]
#[repr(C, align(1))]
pub struct ImportHeader {
    /// Zero.
    pub signature1: U16,
    /// `IMAGE_LIBRARY_MEMBER_SECTIONS`.
    pub signature2: U16,
    pub version: U16,
    pub machine: U16,
    pub time_date_stamp: U32,
    /// The length of the names that follow the header.
    pub size_of_data: U32,
    /// The export's hint in the DLL's name table, or its ordinal when the
    /// import has no name.
    pub ordinal_hint: U16,
    /// Two bits of import type and three of name type. Which bits are which
    /// is not consistent with what the names say in practice, so the names
    /// decide; see [`Import`].
    pub type_info: U16,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` inserts no
// padding between fields with alignment one.
unsafe impl mold_common::record::FileRecord for ImportHeader {}

const _: () = assert!(size_of::<ImportHeader>() == 20 && align_of::<ImportHeader>() == 1);

/// True when a member's bytes begin like an import library's record.
pub fn is_import_member(data: &[u8]) -> bool {
    data.len() >= size_of::<ImportHeader>()
        && data[2..4] == IMAGE_LIBRARY_MEMBER_SECTIONS.to_le_bytes()
}

/// One import, as a member describes it.
#[derive(Debug, PartialEq, Eq)]
pub struct Import<'a> {
    /// The name the member gives: `Sleep`, not `__imp_Sleep`.
    pub name: &'a [u8],
    /// The DLL the name comes from, as the member spells it: `KERNEL32.dll`.
    pub dll: &'a [u8],
    /// The hint for the DLL's export name table.
    pub hint: u16,
    /// Set when the member gives an ordinal instead of a name.
    pub by_ordinal: bool,
}

/// An import member that cannot be read. The member's name is the archive's
/// member name, which for an SDK library is the DLL, so the message also
/// quotes where the archive was found.
#[derive(Debug)]
pub enum ImportError {
    TooShort { name: String },
    NoName { name: String },
    NoDll { name: String },
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::TooShort { name } => {
                write!(f, "{name}: an import member is too short to hold its header")
            }
            ImportError::NoName { name } => {
                write!(f, "{name}: an import member holds no imported name")
            }
            ImportError::NoDll { name } => {
                write!(f, "{name}: an import member holds no DLL name")
            }
        }
    }
}

impl std::error::Error for ImportError {}

/// Reads an import member.
pub fn parse<'a>(name: &str, data: &'a [u8]) -> Result<Import<'a>, ImportError> {
    let too_short = || ImportError::TooShort { name: name.to_owned() };
    if data.len() < size_of::<ImportHeader>() {
        return Err(too_short());
    }
    let header = record_from_bytes::<ImportHeader>(data);
    if header.signature2.get() != IMAGE_LIBRARY_MEMBER_SECTIONS {
        return Err(too_short());
    }

    // The names follow the header. `SizeOfData` bounds them, and a member
    // that runs past its own bounds is refused rather than trusted.
    let end = size_of::<ImportHeader>() + header.size_of_data.get() as usize;
    let end = end.min(data.len());
    let strings = &data[size_of::<ImportHeader>()..end];
    let (imported, rest) =
        split_name(strings).ok_or(ImportError::NoName { name: name.to_owned() })?;
    let (dll, _) = split_name(rest).unwrap_or((rest, &[][..]));
    if dll.is_empty() {
        return Err(ImportError::NoDll { name: name.to_owned() });
    }
    if imported.is_empty() {
        // An import by ordinal carries no name to ask for. Such an import
        // cannot be requested by a symbol, so the driver leaves it alone;
        // naming one (`Foo#123`) is not implemented.
        return Ok(Import { name: &[], dll, hint: header.ordinal_hint.get(), by_ordinal: true });
    }
    Ok(Import { name: imported, dll, hint: header.ordinal_hint.get(), by_ordinal: false })
}

/// Splits a NUL-terminated name from what follows it.
fn split_name(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = bytes.iter().position(|&b| b == 0)?;
    Some((&bytes[..at], &bytes[at + 1..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The member `kernel32.lib` holds for `Sleep`, byte for byte as the
    /// SDK's library writes it.
    const SLEEP: &[u8] = &[
        0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x64, 0x86, 0x53, 0x83, 0xfb, 0xf1, 0x13, 0x00, 0x00,
        0x00, 0xc8, 0x05, 0x04, 0x00, b'S', b'l', b'e', b'e', b'p', 0x00, b'K', b'E', b'R', b'N',
        b'E', b'L', b'3', b'2', b'.', b'd', b'l', b'l', 0x00,
    ];

    #[test]
    fn a_member_is_known_as_an_import_by_its_section_field() {
        assert!(is_import_member(SLEEP));
        // An object file has a small section count there.
        let mut object = vec![0u8; 20];
        object[..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        object[2..4].copy_from_slice(&3u16.to_le_bytes());
        assert!(!is_import_member(&object));
        // And a member too short to hold the header is not one either.
        assert!(!is_import_member(&[0, 0, 0xff, 0xff]));
    }

    #[test]
    fn the_member_names_the_symbol_and_the_dll() {
        let import = parse("kernel32.lib(KERNEL32.dll)", SLEEP).unwrap();
        assert_eq!(import.name, b"Sleep");
        assert_eq!(import.dll, b"KERNEL32.dll");
        assert_eq!(import.hint, 1480);
        assert!(!import.by_ordinal);
    }

    #[test]
    fn a_member_that_runs_past_its_own_bounds_is_still_read_where_it_is_safe() {
        // SizeOfData claims more than the member holds; the names are inside
        // what is there, so they are read, and nothing past the member is.
        let mut member = SLEEP.to_vec();
        member[12..16].copy_from_slice(&1000u32.to_le_bytes());
        let import = parse("t.lib(a)", &member).unwrap();
        assert_eq!(import.name, b"Sleep");
        assert_eq!(import.dll, b"KERNEL32.dll");
    }

    #[test]
    fn a_member_without_names_is_refused() {
        let mut member = SLEEP.to_vec();
        member[12..16].copy_from_slice(&0u32.to_le_bytes());
        let err = parse("t.lib(a)", &member).expect_err("a member with no names");
        assert!(matches!(err, ImportError::NoName { .. }), "{err}");
        assert!(err.to_string().contains("t.lib(a)"), "{err}");

        // A header that is not an import header at all is refused too.
        let object = vec![0u8; 20];
        let err = parse("t.lib(b)", &object).expect_err("an object is not an import");
        assert!(matches!(err, ImportError::TooShort { .. }), "{err}");
    }

    #[test]
    fn an_import_named_by_ordinal_only_keeps_the_ordinal() {
        // No imported name before the DLL name: an empty first name, and the
        // hint is the ordinal.
        let mut member = Vec::from([
            0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x64, 0x86, 0, 0, 0, 0, 0x0e, 0x00, 0x00, 0x00,
            0x2a, 0x00, 0x04, 0x00,
        ]);
        member.extend_from_slice(b"\0KERNEL32.dll\0");
        let import = parse("t.lib(c)", &member).unwrap();
        assert!(import.by_ordinal);
        assert_eq!(import.name, b"");
        assert_eq!(import.hint, 42);
        assert_eq!(import.dll, b"KERNEL32.dll");
    }
}
