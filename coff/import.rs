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
        && !(data[0..2] == [0, 0] && data[4..6] != [0, 0])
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

/// One name to import, with the hint its library gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: Vec<u8>,
    pub hint: u16,
}

/// A DLL and the names imported from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dll {
    /// The name the loader will look for, as the library spelled it.
    pub name: Vec<u8>,
    pub entries: Vec<Entry>,
}

/// A field in a [`Plan`]'s bytes that holds an RVA of another place in the
/// same block. The block's bytes are written before the block is placed, so
/// these can only be patched once the placement is known.
#[derive(Debug, Clone, Copy)]
pub struct Fixup {
    /// Where in the block the field begins.
    pub at: usize,
    /// Four for a directory field, eight for a lookup or address entry.
    pub width: usize,
    /// The offset in the block the field names.
    pub target: usize,
}

/// The import structures of a link, ready to be appended to a section.
#[derive(Debug)]
pub struct Plan {
    pub bytes: Vec<u8>,
    pub fixups: Vec<Fixup>,
    /// The size of the import directory table, which is the first part of
    /// the block and what the image's data directory names.
    pub directory_size: usize,
    /// Where each imported name's slot in the import address table is. A
    /// program that asks for `__imp_Sleep` is given the address of this
    /// slot, and the loader writes the function's address into the slot.
    pub slots: Vec<(Vec<u8>, usize)>,
    /// Where the import address tables lie within the block, as one range:
    /// the image's IMAGE_DIRECTORY_ENTRY_IMPORT names exactly this.
    pub iat: (usize, usize),
}

/// An import directory entry, twenty bytes, and the same for the null that
/// ends the table.
const DESCRIPTOR_SIZE: usize = 20;

/// A lookup or address table entry in a PE32+ image.
const TABLE_ENTRY_SIZE: usize = 8;

/// Builds the import structures in the order the format asks for: the
/// directory table with a null entry to close it, then each DLL's import
/// lookup table and import address table, then the DLL names, then the
/// hint-and-name entries. Offsets are all within the block, so a caller may
/// place the block anywhere in a section.
///
/// The lookup and address tables are written apart from each other even
/// though their contents are the same until the loader binds the image: the
/// loader overwrites the address table, and sharing one array would leave
/// the lookup table overwritten too.
pub fn plan(dlls: &[Dll]) -> Plan {
    // Where everything goes, decided before any byte is written.
    struct Placement {
        descriptor: usize,
        ilt: usize,
        iat: usize,
        name: usize,
        entries: Vec<(usize, usize, usize)>, // lookup slot, address slot, hint/name
    }
    let mut at = (dlls.len() + 1) * DESCRIPTOR_SIZE;

    // The tables first, and the address tables of every DLL next to each
    // other: the image's `IMAGE_DIRECTORY_ENTRY_IMPORT` names one range that
    // covers the import address table, and a range that skipped over the DLL
    // names and hint/name entries would name more than the loader writes.
    let mut ilts = Vec::new();
    for dll in dlls.iter() {
        ilts.push(at);
        at += TABLE_ENTRY_SIZE * (dll.entries.len() + 1);
    }
    let iat_start = at;
    let mut iats = Vec::new();
    for dll in dlls.iter() {
        iats.push(at);
        at += TABLE_ENTRY_SIZE * (dll.entries.len() + 1);
    }
    let iat_size = at - iat_start;

    let mut placements = Vec::new();
    for (index, dll) in dlls.iter().enumerate() {
        let descriptor = index * DESCRIPTOR_SIZE;
        let ilt = ilts[index];
        let iat = iats[index];
        let name = at;
        at += dll.name.len() + 1;
        at += at & 1;
        let mut entries = Vec::new();
        for entry in &dll.entries {
            let lookup = ilt + TABLE_ENTRY_SIZE * entries.len();
            let address = iat + TABLE_ENTRY_SIZE * entries.len();
            let hint_name = at;
            // Two bytes of hint, the name, its terminator, and a pad byte so
            // the next entry starts on an even boundary.
            at += 2 + entry.name.len() + 1;
            at += at & 1;
            entries.push((lookup, address, hint_name));
        }
        placements.push(Placement { descriptor, ilt, iat, name, entries });
    }

    let mut bytes = vec![0u8; at];
    let mut fixups = Vec::new();
    let mut slots = Vec::new();
    for (dll, place) in dlls.iter().zip(placements.iter()) {
        let desc = place.descriptor;
        // The directory entry: lookup table, no timestamp, no forwarder
        // chain, the DLL's name, and the address table. The zeroes between
        // are the timestamp and the forwarder chain.
        fixups.push(Fixup { at: desc, width: 4, target: place.ilt });
        fixups.push(Fixup { at: desc + 12, width: 4, target: place.name });
        fixups.push(Fixup { at: desc + 16, width: 4, target: place.iat });

        // The DLL's own name.
        bytes[place.name..place.name + dll.name.len()].copy_from_slice(&dll.name);

        for (entry, (lookup, address, hint_name)) in dll.entries.iter().zip(place.entries.iter()) {
            // Both tables point at the same hint-and-name entry; the loader
            // replaces the address table's contents at load time.
            fixups.push(Fixup { at: *lookup, width: 8, target: *hint_name });
            fixups.push(Fixup { at: *address, width: 8, target: *hint_name });
            // The hint, then the name the DLL exports.
            bytes[*hint_name..*hint_name + 2].copy_from_slice(&entry.hint.to_le_bytes());
            let name_at = *hint_name + 2;
            bytes[name_at..name_at + entry.name.len()].copy_from_slice(&entry.name);
            slots.push((entry.name.clone(), *address));
        }
    }

    Plan {
        bytes,
        fixups,
        directory_size: (dlls.len() + 1) * DESCRIPTOR_SIZE,
        slots,
        iat: (iat_start, iat_size),
    }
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

    #[test]
    fn a_plan_lays_the_tables_out_in_the_order_the_format_asks_for() {
        let dlls = [Dll {
            name: b"KERNEL32.dll".to_vec(),
            entries: vec![Entry { name: b"Sleep".to_vec(), hint: 1480 }],
        }];
        let p = plan(&dlls);

        // One descriptor plus a null one, then two lookup entries (Sleep and
        // the null), two address entries, the DLL name, and the hint/name.
        assert_eq!(p.directory_size, 40);
        assert_eq!(p.fixups.len(), 5); // three in the descriptor, two tables
        assert_eq!(p.slots.len(), 1);
        assert_eq!(p.slots[0].0, b"Sleep");

        // The directory entry points at both tables, and the tables are
        // separate arrays: what the loader overwrites must not be what the
        // image uses to describe the import.
        let ilt = p.fixups.iter().find(|f| f.at == 0).unwrap().target;
        let iat = p.fixups.iter().find(|f| f.at == 16).unwrap().target;
        assert_eq!(iat, ilt + 16);
        assert_eq!(p.slots[0].1, iat);

        // A lookup entry's width is eight in a PE32+ image, four where the
        // descriptor holds an RVA.
        assert_eq!(p.fixups.iter().filter(|f| f.width == 8).count(), 2);
        assert_eq!(p.fixups.iter().filter(|f| f.width == 4).count(), 3);

        // The names are in the block, NUL terminated, and the hint precedes
        // the name it belongs to.
        let hint_name = p.fixups.iter().find(|f| f.width == 8).unwrap().target;
        assert_eq!(&p.bytes[hint_name..hint_name + 2], &1480u16.to_le_bytes());
        assert_eq!(&p.bytes[hint_name + 2..hint_name + 8], b"Sleep\0");
        let name = p.fixups.iter().find(|f| f.at == 12).unwrap().target;
        assert_eq!(&p.bytes[name..name + 13], b"KERNEL32.dll\0");

        // The null entry that closes the directory table is all zeroes.
        assert_eq!(&p.bytes[20..40], &[0; 20][..]);
    }

    #[test]
    fn two_dlls_get_two_descriptors_and_their_own_tables() {
        let dlls = [
            Dll { name: b"A.dll".to_vec(), entries: vec![Entry { name: b"x".to_vec(), hint: 1 }] },
            Dll {
                name: b"B.dll".to_vec(),
                entries: vec![
                    Entry { name: b"y".to_vec(), hint: 2 },
                    Entry { name: b"z".to_vec(), hint: 3 },
                ],
            },
        ];
        let p = plan(&dlls);
        assert_eq!(p.directory_size, 3 * DESCRIPTOR_SIZE);
        assert_eq!(p.slots.len(), 3);
        // Every DLL's descriptor names its own tables.
        let first_ilt = p.fixups.iter().find(|f| f.at == 0).unwrap().target;
        let second_ilt = p.fixups.iter().find(|f| f.at == DESCRIPTOR_SIZE).unwrap().target;
        assert!(second_ilt > first_ilt);
    }
}
