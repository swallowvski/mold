//! Writing the import library a `/DLL` link hands to its consumers
//! (段階 FIELD-1B).
//!
//! `/IMPLIB:` names the file a later link reads instead of the DLL: every
//! name the DLL gives out is answered from it with an import, so no code of
//! the DLL's is placed in the consumer. The bytes written here are what
//! `lld-link` writes for the same DLL name and the same ordinals, measured
//! member by member against a reference library and recorded in
//! `COFF_PROGRESS.md`: an object per DLL holding the import descriptor and
//! the DLL's own name, an object holding the zeroed entry that ends the
//! descriptor list, an object holding the empty thunk every import table
//! closes with, and one *import header* per exported name -- twenty bytes
//! and two names, the shape an import library has used since COFF was new.
//! Two index members at the front let a linker find the member that answers
//! a name without opening any of the others.
//!
//! An ordinal that the module definition file pinned with `@<n>` travels in
//! the header's hint field as that number, so a consumer keeps the pinned
//! position; a name whose ordinal the link chose arrives there as zero and
//! is looked up by name (measured both ways: a pinned name carries its `@n`,
//! an unpinned one carries 0 wherever it sits in the table).

use crate::coff::{IMAGE_REL_AMD64_ADDR32NB, IMAGE_SYM_CLASS_EXTERNAL, IMAGE_SYM_CLASS_STATIC};

/// A symbol record naming a section itself. The format fixes 0x68, and the
/// descriptor's relocations aim at these rather than at a symbol that might
/// not survive the link.
const IMAGE_SYM_CLASS_SECTION: u8 = 0x68;

/// The machine an AMD64 import library names, header after header.
const AMD64: u16 = 0x8664;

/// One name the library hands out: the name the consumer asks for, the
/// ordinal it holds in the DLL's table, whether the module definition file
/// pinned that number, and whether it names a variable rather than code.
/// A variable is offered only as its `__imp_` name: a consumer reads it
/// through the address, while the plain name of a variable belongs to the
/// DLL alone and no import can answer with it.
pub struct Export<'a> {
    pub name: &'a [u8],
    pub ordinal: u16,
    pub pinned: bool,
    pub data: bool,
}

/// The bytes of a library for one DLL. The exports arrive in the order the
/// export table's name list keeps them, because that is the order the
/// members follow in.
pub fn build(dll_name: &[u8], exports: &[Export]) -> Vec<u8> {
    let short = dll_short_name(dll_name);
    let mut members: Vec<Vec<u8>> =
        vec![descriptor_object(dll_name, short), terminator_object(), thunk_object(short)];
    for export in exports {
        members.push(import_header(dll_name, export));
    }

    // The names the indexes carry, in the order the first index records
    // them: the DLL's own three first, then one or two names per export --
    // `__imp_` for every name, and the plain name as well for code.
    let mut names: Vec<(Vec<u8>, usize)> = vec![
        (descriptor_name(short), 0),
        (b"__NULL_IMPORT_DESCRIPTOR".to_vec(), 1),
        (thunk_name(short), 2),
    ];
    for (at, export) in exports.iter().enumerate() {
        let member = 3 + at;
        let mut imp = b"__imp_".to_vec();
        imp.extend_from_slice(export.name);
        names.push((imp, member));
        if !export.data {
            names.push((export.name.to_vec(), member));
        }
    }

    // A member is named after the DLL. Past fifteen bytes that name cannot
    // sit in the header, and the file carries it once in a long-names
    // member the headers point at by offset.
    let long = dll_name.len() > 15;
    let long_names = if long {
        let mut table = dll_name.to_vec();
        table.push(0);
        table.push(b'\n');
        table
    } else {
        Vec::new()
    };

    let armap = armap_size(&names);
    let object_index = index_size(&names, members.len());
    // Every member starts on an even byte, so an odd-sized one pads, and
    // the positions the indexes quote have to count that padding.
    let mut at = 8usize;
    at += 60 + armap + armap % 2;
    at += 60 + object_index + object_index % 2;
    if long {
        at += 60 + long_names.len() + long_names.len() % 2;
    }
    let mut offsets = Vec::with_capacity(members.len());
    for member in &members {
        offsets.push(at);
        at += 60 + member.len() + member.len() % 2;
    }

    let mut out = b"!<arch>\n".to_vec();
    out.extend_from_slice(&header(b"/", "0", armap));
    write_armap(&mut out, &names, &offsets);
    out.resize(out.len() + out.len() % 2, b'\n');
    out.extend_from_slice(&header(b"/", "0", object_index));
    write_index(&mut out, &names, &offsets);
    out.resize(out.len() + out.len() % 2, b'\n');
    if long {
        out.extend_from_slice(&header(b"//", "", long_names.len()));
        out.extend_from_slice(&long_names);
        out.resize(out.len() + out.len() % 2, b'\n');
    }
    for member in &members {
        let name = if long {
            // One long name sits at the front of the long-names member, so
            // every header quotes that same position.
            b"/0".to_vec()
        } else {
            let mut name = dll_name.to_vec();
            name.push(b'/');
            name
        };
        out.extend_from_slice(&header(&name, "644", member.len()));
        out.extend_from_slice(member);
        if !out.len().is_multiple_of(2) {
            // An odd member pads to an even one, and `lld-link` pads with a
            // newline, the byte the format's own line endings use (measured
            // at the end of every odd-sized member).
            out.push(b'\n');
        }
    }
    out
}

/// The DLL's name with the extension a consumer already knows cut off: the
/// symbol names are built from it, and `lld-link` keeps it byte-for-byte
/// otherwise -- dashes and all (measured on `long-dll-name-1234.dll`).
fn dll_short_name(dll_name: &[u8]) -> &[u8] {
    if dll_name.len() > 4 && dll_name[dll_name.len() - 4..].eq_ignore_ascii_case(b".dll") {
        &dll_name[..dll_name.len() - 4]
    } else {
        dll_name
    }
}

fn descriptor_name(short: &[u8]) -> Vec<u8> {
    let mut name = b"__IMPORT_DESCRIPTOR_".to_vec();
    name.extend_from_slice(short);
    name
}

fn thunk_name(short: &[u8]) -> Vec<u8> {
    // `lld-link` marks the null-thunk name of every DLL with a 0x7f byte in
    // both indexes and both symbol tables (measured pinned and unpinned
    // alike), and a linker reading the library knows the name by it.
    let mut name = vec![0x7f];
    name.extend_from_slice(short);
    name.extend_from_slice(b"_NULL_THUNK_DATA");
    name
}

/// One member's header: the name, zeroes where the date and ownership
/// would sit, the size, and the two bytes that end it. The mode field tells
/// what the member is (measured all three ways): `644` for an object, `0`
/// for one of the two indexes, and blank for the long-names table.
fn header(name: &[u8], mode: &str, size: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(60);
    let mut field = |field: &[u8], width: usize| {
        out.extend_from_slice(field);
        out.resize(out.len() + width - field.len(), b' ');
    };
    field(name, 16);
    field(b"0", 12);
    field(b"0", 6);
    field(b"0", 6);
    field(mode.as_bytes(), 8);
    field(size.to_string().as_bytes(), 10);
    out.extend_from_slice(b"`\n");
    out
}

/// The first index: every name, big-endian, with the file position of the
/// member that answers it -- one position per name, so a name that shares
/// its member with another quotes that member twice (measured: `answer` and
/// `__imp_answer` hold the same offset).
fn armap_size(names: &[(Vec<u8>, usize)]) -> usize {
    4 + 4 * names.len() + names.iter().map(|(name, _)| name.len() + 1).sum::<usize>()
}

fn write_armap(out: &mut Vec<u8>, names: &[(Vec<u8>, usize)], offsets: &[usize]) {
    out.extend_from_slice(&(names.len() as u32).to_be_bytes());
    for (_, member) in names {
        out.extend_from_slice(&(offsets[*member] as u32).to_be_bytes());
    }
    for (name, _) in names {
        out.extend_from_slice(name);
        out.push(0);
    }
}

/// The second index: the object members by position, then every name with
/// the number of the member that answers it, in sorted order so a linker
/// can look one up without reading the rest.
fn index_size(names: &[(Vec<u8>, usize)], members: usize) -> usize {
    4 + 4 * members
        + 4
        + 2 * names.len()
        + names.iter().map(|(name, _)| name.len() + 1).sum::<usize>()
}

fn write_index(out: &mut Vec<u8>, names: &[(Vec<u8>, usize)], offsets: &[usize]) {
    out.extend_from_slice(&(offsets.len() as u32).to_le_bytes());
    for offset in offsets {
        out.extend_from_slice(&(*offset as u32).to_le_bytes());
    }
    out.extend_from_slice(&(names.len() as u32).to_le_bytes());
    let mut sorted: Vec<&(Vec<u8>, usize)> = names.iter().collect();
    sorted.sort_by_key(|(name, _)| name.as_slice());
    for (_, member) in &sorted {
        out.extend_from_slice(&((*member + 1) as u16).to_le_bytes());
    }
    for (name, _) in &sorted {
        out.extend_from_slice(name);
        out.push(0);
    }
}

/// The object every consumer's import list starts from: the DLL's descriptor
/// and the DLL's name, with three relocations joining them to the tables the
/// other members supply.
fn descriptor_object(dll_name: &[u8], short: &[u8]) -> Vec<u8> {
    let mut idata6 = dll_name.to_vec();
    idata6.push(0);
    object(
        &[
            Section {
                name: *b".idata$2",
                characteristics: 0xC030_0040,
                data: vec![0; 20],
                // The descriptor's own fields: the lookup table, the DLL's
                // name, the address table. The offsets are the ones the
                // loader reads, and the symbols are the ones this set of
                // members defines.
                relocations: vec![(0x0C, 2), (0x00, 3), (0x10, 4)],
            },
            Section {
                name: *b".idata$6",
                characteristics: 0xC020_0040,
                data: idata6,
                relocations: Vec::new(),
            },
        ],
        &[
            (descriptor_name(short), 0, 1, IMAGE_SYM_CLASS_EXTERNAL),
            (b".idata$2".to_vec(), 0, 1, IMAGE_SYM_CLASS_SECTION),
            (b".idata$6".to_vec(), 0, 2, IMAGE_SYM_CLASS_STATIC),
            // The table sections live in other members, so these name them
            // as sections of no section at all.
            (b".idata$4".to_vec(), 0, 0, IMAGE_SYM_CLASS_SECTION),
            (b".idata$5".to_vec(), 0, 0, IMAGE_SYM_CLASS_SECTION),
            (b"__NULL_IMPORT_DESCRIPTOR".to_vec(), 0, 0, IMAGE_SYM_CLASS_EXTERNAL),
            (thunk_name(short), 0, 0, IMAGE_SYM_CLASS_EXTERNAL),
        ],
    )
}

/// The zeroed descriptor that ends the list every import table closes with.
fn terminator_object() -> Vec<u8> {
    object(
        &[Section {
            name: *b".idata$3",
            characteristics: 0xC030_0040,
            data: vec![0; 20],
            relocations: Vec::new(),
        }],
        &[(b"__NULL_IMPORT_DESCRIPTOR".to_vec(), 0, 1, IMAGE_SYM_CLASS_EXTERNAL)],
    )
}

/// The pair of empty table entries the import and lookup tables end with.
fn thunk_object(short: &[u8]) -> Vec<u8> {
    object(
        &[
            Section {
                name: *b".idata$5",
                characteristics: 0xC040_0040,
                data: vec![0; 8],
                relocations: Vec::new(),
            },
            Section {
                name: *b".idata$4",
                characteristics: 0xC040_0040,
                data: vec![0; 8],
                relocations: Vec::new(),
            },
        ],
        &[(thunk_name(short), 0, 1, IMAGE_SYM_CLASS_EXTERNAL)],
    )
}

/// One exported name, as an import header: the signature that says an
/// import library member rather than an object, the machine, the two names,
/// and the two fields that say how to ask for it.
fn import_header(dll_name: &[u8], export: &Export) -> Vec<u8> {
    let mut out = Vec::with_capacity(20 + export.name.len() + dll_name.len() + 2);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0xFFFFu16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // version, as `lld-link` leaves it
    out.extend_from_slice(&AMD64.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // the stamp a real object would carry
    let size = (export.name.len() + 1 + dll_name.len() + 1) as u32;
    out.extend_from_slice(&size.to_le_bytes());
    let hint: u16 = if export.pinned { export.ordinal } else { 0 };
    out.extend_from_slice(&hint.to_le_bytes());
    let kind: u16 = if export.data { 5 } else { 4 };
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(export.name);
    out.push(0);
    out.extend_from_slice(dll_name);
    out.push(0);
    out
}

struct Section {
    name: [u8; 8],
    characteristics: u32,
    data: Vec<u8>,
    /// (address in the section, index of the symbol to aim at). Every
    /// relocation an import library member carries is a table address.
    relocations: Vec<(u32, u32)>,
}

/// A COFF object small enough to describe here in bytes: the sections with
/// what relocations they hold, the symbols that name them, and a string
/// table for the names too long for a record.
fn object(sections: &[Section], symbols: &[(Vec<u8>, u32, i16, u8)]) -> Vec<u8> {
    // Where every name sits in the string table, and where every section's
    // data and relocations sit in the file, are fixed before a byte is
    // written: the headers quote positions.
    let mut strings: Vec<u8> = Vec::new();
    let mut name_at: Vec<u32> = Vec::new();
    for (name, _, _, _) in symbols {
        if name.len() > 8 {
            name_at.push((4 + strings.len()) as u32);
            strings.extend_from_slice(name);
            strings.push(0);
        } else {
            name_at.push(0);
        }
    }
    let string_table = if strings.is_empty() { 0 } else { (4 + strings.len()) as u32 };

    let mut placement = Vec::with_capacity(sections.len());
    let mut at = 20 + 40 * sections.len();
    for section in sections {
        let raw = at;
        at += section.data.len();
        let relocs = if section.relocations.is_empty() { 0 } else { at };
        at += 10 * section.relocations.len();
        placement.push((raw, relocs));
    }
    let symbols_at = at as u32;

    let mut out =
        Vec::with_capacity(symbols_at as usize + 18 * symbols.len() + string_table as usize);
    out.extend_from_slice(&AMD64.to_le_bytes());
    out.extend_from_slice(&(sections.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // a stamp of zero, as the reference library shows
    out.extend_from_slice(&symbols_at.to_le_bytes());
    out.extend_from_slice(&(symbols.len() as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // no optional header
    out.extend_from_slice(&0u16.to_le_bytes()); // no characteristics
    for (section, (raw, relocs)) in sections.iter().zip(&placement) {
        out.extend_from_slice(&section.name);
        out.extend_from_slice(&0u32.to_le_bytes()); // VirtualSize
        out.extend_from_slice(&0u32.to_le_bytes()); // VirtualAddress
        out.extend_from_slice(&(section.data.len() as u32).to_le_bytes()); // SizeOfRawData
        out.extend_from_slice(&(*raw as u32).to_le_bytes()); // PointerToRawData
        out.extend_from_slice(&(*relocs as u32).to_le_bytes()); // PointerToRelocations
        out.extend_from_slice(&0u32.to_le_bytes()); // PointerToLineNumbers
        out.extend_from_slice(&(section.relocations.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // NumberOfLineNumbers
        out.extend_from_slice(&section.characteristics.to_le_bytes());
    }
    for section in sections {
        out.extend_from_slice(&section.data);
        for (address, symbol) in &section.relocations {
            out.extend_from_slice(&address.to_le_bytes());
            out.extend_from_slice(&symbol.to_le_bytes());
            out.extend_from_slice(&IMAGE_REL_AMD64_ADDR32NB.to_le_bytes());
        }
    }
    for ((name, value, section, class), at) in symbols.iter().zip(&name_at) {
        if name.len() > 8 {
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&at.to_le_bytes());
        } else {
            let mut field = [0u8; 8];
            field[..name.len()].copy_from_slice(name);
            out.extend_from_slice(&field);
        }
        out.extend_from_slice(&value.to_le_bytes());
        out.extend_from_slice(&section.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // no function, no array
        out.push(*class);
        out.push(0); // no auxiliary records
    }
    if string_table != 0 {
        out.extend_from_slice(&string_table.to_le_bytes());
        out.extend_from_slice(&strings);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive::Archive;
    use crate::import;
    use crate::reader;

    fn exports() -> Vec<Export<'static>> {
        vec![
            Export { name: b"answer", ordinal: 1, pinned: true, data: false },
            Export { name: b"datum", ordinal: 3, pinned: true, data: true },
        ]
    }

    #[test]
    fn a_written_library_is_read_as_an_import_library() {
        let bytes = build(b"t.dll", &exports());
        let archive = Archive::parse("t.lib", &bytes).expect("the library reads as an archive");
        assert_eq!(archive.members.len(), 5, "the index members stand apart from the five");
        let imports: Vec<_> = archive.members.iter().filter(|member| member.is_import).collect();
        assert_eq!(imports.len(), 2, "one header per name");
        for (member, (want, want_hint)) in imports
            .iter()
            .zip([("answer", 1u16), ("datum", 3)])
            .map(|(member, (name, hint))| (member, (name.as_bytes(), hint)))
        {
            let entry = import::parse("t.lib(t.dll)", member.data).expect("the import header");
            assert_eq!(entry.name, want);
            assert_eq!(String::from_utf8_lossy(entry.dll), "t.dll");
            assert_eq!(entry.hint, want_hint, "the pinned ordinal travels as a hint");
            assert!(!entry.by_ordinal, "the name travels too");
        }
        let objects: Vec<_> = archive.members.iter().filter(|member| member.is_object).collect();
        assert_eq!(objects.len(), 3, "the descriptor trio");
    }

    #[test]
    fn the_descriptor_names_the_dll_and_the_three_tables() {
        let bytes = build(b"t.dll", &exports());
        let archive = Archive::parse("t.lib", &bytes).unwrap();
        let first = archive.members.iter().find(|m| m.is_object).unwrap();
        let object = reader::parse("t.lib(t.dll)", first.data).expect("the descriptor object");
        let names: Vec<&[u8]> = object.symbols.iter().map(|s| s.name).collect();
        let want: Vec<&[u8]> = vec![
            b"__IMPORT_DESCRIPTOR_t".as_slice(),
            b".idata$2",
            b".idata$6",
            b".idata$4",
            b".idata$5",
            b"__NULL_IMPORT_DESCRIPTOR",
            b"\x7ft_NULL_THUNK_DATA",
        ];
        assert_eq!(names, want, "{names:?}");
        assert_eq!(object.sections[0].relocations.len(), 3, "the descriptor's three fields aim");
    }

    #[test]
    fn a_long_dll_name_parks_in_the_long_names_member() {
        let bytes = build(
            b"pm-934a09394868e7b6.dll",
            &[Export {
                name: b"__rustc_proc_macro_decls_x__",
                ordinal: 1,
                pinned: false,
                data: true,
            }],
        );
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert!(text.contains("pm-934a09394868e7b6.dll"), "the name sits in the long table");
        let archive = Archive::parse("pm.lib", &bytes).expect("the library reads");
        // The reader resolves each member's quoted offset against the
        // long-names table, so every member answers by the full name.
        for member in &archive.members {
            assert_eq!(String::from_utf8_lossy(&member.name), "pm-934a09394868e7b6.dll");
        }
        let entry = archive.members.iter().find(|m| m.is_import).expect("the import header");
        let import = import::parse("pm.lib", entry.data).unwrap();
        assert_eq!(String::from_utf8_lossy(import.dll), "pm-934a09394868e7b6.dll");
        assert_eq!(import.hint, 0, "an unpinned name asks by name");
    }

    #[test]
    fn the_indexes_answer_every_name_with_its_member() {
        let bytes = build(b"t.dll", &exports());
        let archive = Archive::parse("t.lib", &bytes).unwrap();
        let armap = archive.index.expect("the library carries a symbol index");
        let count = u32::from_be_bytes(armap[0..4].try_into().unwrap()) as usize;
        assert_eq!(count, 6, "three DLL names and three of ours");
        let mut at = 4usize;
        let mut offsets = Vec::new();
        for _ in 0..count {
            offsets.push(u32::from_be_bytes(armap[at..at + 4].try_into().unwrap()) as usize);
            at += 4;
        }
        let mut names = Vec::new();
        while at < armap.len() {
            let end = armap[at..].iter().position(|b| *b == 0).unwrap() + at;
            names.push(armap[at..end].to_vec());
            at = end + 1;
        }
        let want: Vec<&[u8]> = vec![
            b"__IMPORT_DESCRIPTOR_t".as_slice(),
            b"__NULL_IMPORT_DESCRIPTOR",
            b"\x7ft_NULL_THUNK_DATA",
            b"__imp_answer",
            b"answer",
            b"__imp_datum",
        ];
        assert_eq!(names.iter().map(|n| n.as_slice()).collect::<Vec<_>>(), want, "{names:?}");
        // Each recorded offset leads to the member that answers the name:
        // the code names sit with the same header, the data name with its
        // own, and the trio ahead of them.
        let objects: Vec<usize> =
            archive.members.iter().filter(|m| m.is_object).map(|m| m.offset).collect();
        let imports: Vec<usize> =
            archive.members.iter().filter(|m| m.is_import).map(|m| m.offset).collect();
        assert_eq!(&offsets[0..3], &objects[0..3], "the trio is indexed first");
        assert_eq!(offsets[3], imports[0], "answer and __imp_answer share a member");
        assert_eq!(offsets[4], imports[0]);
        assert_eq!(offsets[5], imports[1], "datum has only its __imp_ name");
    }
}
