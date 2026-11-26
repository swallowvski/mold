//! Stage 2's import check: a program that calls a function in a system DLL
//! is linked by mold-link, run, and its import tables compared with what
//! `lld-link` writes for the same object.
//!
//! Three shapes are checked, because they are the three a compiler emits:
//! the plain name (`call Sleep`), which the linker answers with a thunk
//! jumping through the table; the `__imp_` name (`call *__imp_Sleep(%rip)`),
//! which is the slot itself; and an `ADDR32NB` field naming either, which
//! holds an address without the image base in it.

mod common;

use std::fs;
use std::path::Path;

use common::*;
use mold_coff::coff::*;

/// Reads the first import directory entry of an image: the two tables and
/// the DLL's name, all as RVAs, plus the null entry that closes the table.
#[derive(Debug, PartialEq, Eq)]
struct Directory {
    lookup: u32,
    name_rva: u32,
    address: u32,
}

fn read_directory(loaded: &Loaded, bytes: &[u8]) -> Option<Directory> {
    let (rva, size) = loaded.import_directory;
    if rva == 0 || size == 0 {
        return None;
    }
    let at = loaded.offset_of(rva)?;
    let word = |offset: usize| -> u32 {
        u32::from_le_bytes([
            bytes[at + offset],
            bytes[at + offset + 1],
            bytes[at + offset + 2],
            bytes[at + offset + 3],
        ])
    };
    let directory = Directory { lookup: word(0), name_rva: word(12), address: word(16) };
    // The table is closed by an all-zero entry.
    let null = at + 20;
    assert_eq!(&bytes[null..null + 20], &[0; 20][..], "the import table is not terminated");
    assert_eq!(size as usize, 40, "one DLL should mean one entry and the null one");
    Some(directory)
}

/// The NUL-terminated string at an RVA.
fn string_at(loaded: &Loaded, bytes: &[u8], rva: u32) -> Vec<u8> {
    let at = loaded.offset_of(rva).expect("the string is inside a section");
    bytes[at..].iter().copied().take_while(|&b| b != 0).collect()
}

/// The entry of a lookup or address table: an RVA, or the ordinal flag.
fn table_entry(loaded: &Loaded, bytes: &[u8], rva: u32, index: usize) -> u64 {
    let at = loaded.offset_of(rva).expect("the table is inside a section") + index * 8;
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn link_with_imports(work: &Work, out: &Path, object: &Path, library: &Path) -> (Loaded, Vec<u8>) {
    link_ours(work, out, &[object, library]);
    load(out)
}

#[test]
fn an_imported_function_is_linked_the_way_lld_links_it() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(library) = kernel32_lib() else {
        eprintln!("skipped: no Windows SDK kernel32.lib found (set MOLD_COFF_KERNEL32)");
        return;
    };
    let Some(work) = work(&tools, "imports") else {
        eprintln!("skipped: the import fixtures could not be assembled");
        return;
    };

    for fixture in ["plain", "pointer"] {
        let object = work.object(fixture);
        let out = work.dir.join(format!("{fixture}.exe"));
        let (loaded, bytes) = link_with_imports(&work, &out, &object, &library);

        let directory = read_directory(&loaded, &bytes).expect("the image imports nothing");
        assert_eq!(
            string_at(&loaded, &bytes, directory.name_rva),
            b"KERNEL32.dll",
            "{fixture}: the DLL is named wrong"
        );

        // The lookup table says which name to fetch, and says so with the hint
        // the import library gave. That number belongs to the SDK on the
        // machine -- Sleep is 1485 in Windows Kit 10.0.26100 where an earlier
        // kit said 1480 -- so the check is against what the reference linker
        // carries for the same library, not a fixed number (段階4-B-VS-CROSS).
        let lookup = table_entry(&loaded, &bytes, directory.lookup, 0);
        assert_eq!(lookup >> 63, 0, "{fixture}: an import by name has the ordinal flag clear");
        let hint_name = loaded.offset_of(lookup as u32).expect("the hint/name entry is placed");
        let hint = u16::from_le_bytes([bytes[hint_name], bytes[hint_name + 1]]);
        let name: Vec<u8> =
            bytes[hint_name + 2..].iter().copied().take_while(|&b| b != 0).collect();
        assert_eq!(name, b"Sleep", "{fixture}: the wrong name is imported");
        let reference = work.dir.join(format!("{fixture}-ref.exe"));
        if link_reference(&tools, &work, &reference, &[&object, &library]) {
            let (loaded_ref, ref_bytes) = load(&reference);
            let directory_ref =
                read_directory(&loaded_ref, &ref_bytes).expect("the reference imports nothing");
            let lookup_ref = table_entry(&loaded_ref, &ref_bytes, directory_ref.lookup, 0);
            let at_ref =
                loaded_ref.offset_of(lookup_ref as u32).expect("the reference's entry is placed");
            assert_eq!(
                hint,
                u16::from_le_bytes([ref_bytes[at_ref], ref_bytes[at_ref + 1]]),
                "{fixture}: the hint differs from the reference linker's"
            );
        }
        assert_eq!(
            table_entry(&loaded, &bytes, directory.lookup, 1),
            0,
            "{fixture}: no null terminator"
        );

        // Until the loader binds the image, the address table holds the same
        // thing the lookup table does: it is where the address lands.
        assert_eq!(
            table_entry(&loaded, &bytes, directory.address, 0),
            lookup,
            "{fixture}: the address table should start as a copy of the lookup table"
        );
        assert_eq!(table_entry(&loaded, &bytes, directory.address, 1), 0);

        // Running is the point: Sleep(0) returns, and the program exits 42.
        assert_eq!(run_image(&out), Some(42), "{fixture}: the imported call did not work");

        // The reference linker, on the same object and library: the same
        // shapes, though not necessarily at the same addresses.
        let reference = work.dir.join(format!("{fixture}-ref.exe"));
        if link_reference(&tools, &work, &reference, &[&object, &library]) {
            let (reference_loaded, reference_bytes) = load(&reference);
            let reference_dir =
                read_directory(&reference_loaded, &reference_bytes).expect("lld imports nothing");
            assert_eq!(
                string_at(&reference_loaded, &reference_bytes, reference_dir.name_rva),
                b"KERNEL32.dll"
            );
            let reference_hint_name = reference_loaded
                .offset_of(
                    table_entry(&reference_loaded, &reference_bytes, reference_dir.lookup, 0)
                        as u32,
                )
                .expect("lld's hint/name entry");
            let reference_name: Vec<u8> = reference_bytes[reference_hint_name + 2..]
                .iter()
                .copied()
                .take_while(|&b| b != 0)
                .collect();
            assert_eq!(reference_name, name, "lld imports a different name");
            assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
        }
    }
}

#[test]
fn a_plain_name_gets_a_thunk_and_the_pointer_spelling_does_not() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(library) = kernel32_lib() else {
        eprintln!("skipped: no Windows SDK kernel32.lib found (set MOLD_COFF_KERNEL32)");
        return;
    };
    let Some(work) = work(&tools, "imports") else {
        eprintln!("skipped: the import fixtures could not be assembled");
        return;
    };

    // `call Sleep` cannot reach a pointer, so the plain name is answered by
    // a jump through the slot: six bytes, and its displacement measured from
    // the byte after itself.
    let plain = work.object("plain");
    let out = work.dir.join("thunk.exe");
    let (loaded, bytes) = link_with_imports(&work, &out, &plain, &library);
    let directory = read_directory(&loaded, &bytes).expect("the image imports nothing");
    let text = loaded.section_bytes(&bytes, b".text");
    let thunk =
        text.windows(6).position(|w| w[0] == 0xff && w[1] == 0x25).expect("no thunk in .text");
    let text_rva = loaded.sections.iter().find(|s| s.0 == b".text").unwrap().1;
    let thunk_rva = text_rva + thunk as u32;
    let displacement =
        i32::from_le_bytes([text[thunk + 2], text[thunk + 3], text[thunk + 4], text[thunk + 5]]);
    assert_eq!(
        (thunk_rva + 6) as i64 + displacement as i64,
        i64::from(directory.address),
        "the thunk does not jump through the import address table"
    );

    // The `__imp_` spelling names the slot, so no thunk is needed: adding
    // one for every import would put code in the image nobody asked for.
    let pointer = work.object("pointer");
    let out = work.dir.join("nothunk.exe");
    let (loaded, bytes) = link_with_imports(&work, &out, &pointer, &library);
    let text = loaded.section_bytes(&bytes, b".text");
    assert!(
        !text.windows(2).any(|w| w[0] == 0xff && w[1] == 0x25),
        "a thunk was written for a program that asked for the pointer itself"
    );
    assert_eq!(run_image(&out), Some(42));
}

#[test]
fn an_absolute_rva_field_holds_the_address_it_names() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(library) = kernel32_lib() else {
        eprintln!("skipped: no Windows SDK kernel32.lib found (set MOLD_COFF_KERNEL32)");
        return;
    };
    let Some(work) = work(&tools, "imports") else {
        eprintln!("skipped: the import fixtures could not be assembled");
        return;
    };

    // `table.s` holds two ADDR32NB fields: one naming the plain symbol, one
    // naming the pointer. The linker writes each target's RVA -- no image
    // base -- which is what lets a base relocation adjust it later.
    let object = work.object("table");
    let out = work.dir.join("rva.exe");
    let (loaded, bytes) = link_with_imports(&work, &out, &object, &library);
    let directory = read_directory(&loaded, &bytes).expect("the image imports nothing");
    let text_rva = loaded.sections.iter().find(|s| s.0 == b".text").unwrap().1;
    let text = loaded.section_bytes(&bytes, b".text");
    let thunk_rva = text_rva
        + text.windows(2).position(|w| w[0] == 0xff && w[1] == 0x25).expect("no thunk in .text")
            as u32;

    let rdata = loaded.section_bytes(&bytes, b".rdata");
    let field = rdata
        .windows(8)
        .position(|w| {
            u32::from_le_bytes(w[..4].try_into().unwrap()) == thunk_rva
                && u32::from_le_bytes(w[4..].try_into().unwrap()) == directory.address
        })
        .expect("the two RVA fields are not what the imports are");
    assert_eq!(
        u32::from_le_bytes(rdata[field + 4..field + 8].try_into().unwrap()),
        directory.address,
        "the second field does not name the import address table slot"
    );
    assert_eq!(run_image(&out), Some(42));

    // The object really did ask for ADDR32NB: without that type the link
    // would have stopped with a named refusal.
    let relocations = fs::read(&object).expect("read the object");
    assert!(
        relocations
            .windows(size_of::<Relocation>())
            .any(|w| u16::from_le_bytes([w[8], w[9]]) == IMAGE_REL_AMD64_ADDR32NB),
        "the fixture stopped using ADDR32NB, so this test checks nothing"
    );
}
