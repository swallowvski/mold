//! The CodeView inside an object has to be read before any of it can be moved
//! into a PDB. This walks the `-g` fixture's `.debug$S` with our own reader and
//! checks the subsections and the relocations they carry line up, so the next
//! step -- writing them into a module stream -- starts from pinned facts
//! (段階4-B-xxi).

mod common;

use common::{tools, work};
use mold_coff::coff::{
    CV_SECTION_FILE_NAMES, CV_SECTION_LINES, CV_SECTION_SYMBOL_RECORDS, IMAGE_REL_AMD64_SECREL,
    IMAGE_REL_AMD64_SECTION,
};
use mold_coff::{pdb, reader};

#[test]
fn the_codeview_fixture_holds_the_subsections_we_expect() {
    let Some(tools) = tools() else {
        return;
    };
    let Some(work) = work(&tools, "codeview") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let path = work.object("one");
    let bytes = std::fs::read(&path).expect("one.obj");
    let object = reader::parse("one.obj", &bytes).expect("the fixture parses");

    let debug = object
        .sections
        .iter()
        .find(|section| section.name == b".debug$S")
        .expect("a .debug$S section");
    let subs = pdb::subsections(debug.contents).expect("the subsections of .debug$S");
    let kinds: Vec<u32> = subs.iter().map(|sub| sub.kind).collect();
    let sizes: Vec<usize> = subs.iter().map(|sub| sub.bytes.len()).collect();
    eprintln!(".debug$S {} B: kinds {:02x?} sizes {sizes:?}", debug.contents.len(), kinds);
    assert!(
        kinds.contains(&CV_SECTION_SYMBOL_RECORDS),
        "no section carrying symbol records in {kinds:?}"
    );
    assert!(kinds.contains(&CV_SECTION_LINES), "no line section in {kinds:?}");
    assert!(kinds.contains(&CV_SECTION_FILE_NAMES), "no file-name section in {kinds:?}");
    assert!(
        subs.iter().all(|sub| !sub.bytes.is_empty() && sub.bytes.len() < debug.contents.len()),
        "a subsection claims a size the section cannot hold: {sizes:?}"
    );

    // The kind names are labelled by content, so check the content: walking the
    // records of the sections that hold symbol records has to find the object's
    // name, how it was compiled, and the function's scope -- the same records
    // `lld-link` lists as eight entries for this input (段階4-B-xx).
    let records: Vec<u16> = subs
        .iter()
        .filter(|sub| sub.kind == CV_SECTION_SYMBOL_RECORDS)
        .flat_map(|sub| {
            let mut at = 0;
            let mut found = Vec::new();
            while at + 4 <= sub.bytes.len() {
                let len = u16::from_le_bytes([sub.bytes[at], sub.bytes[at + 1]]) as usize;
                found.push(u16::from_le_bytes([sub.bytes[at + 2], sub.bytes[at + 3]]));
                at += 2 + len;
            }
            found
        })
        .collect();
    let bytes_of_records: usize = subs
        .iter()
        .filter(|sub| sub.kind == CV_SECTION_SYMBOL_RECORDS)
        .map(|sub| sub.bytes.len())
        .sum();
    eprintln!(
        "symbol sections hold {} records over {bytes_of_records} B: {records:?}",
        records.len()
    );
    assert!(records.contains(&pdb::S_OBJNAME), "no object name: {records:?}");
    assert!(records.contains(&pdb::S_COMPILE3), "no compile record: {records:?}");
    assert!(records.contains(&pdb::S_GPROC32_ID), "no function scope: {records:?}");
    assert_eq!(records.len(), 8, "the input holds the eight records lld lists");

    // The relocations over that section are the ones a PDB writer has to
    // resolve: offsets within a section, paired with the section itself.
    let sites: Vec<(u32, u32, u16)> = debug
        .relocations
        .iter()
        .map(|reloc| {
            (reloc.virtual_address.get(), reloc.symbol_table_index.get(), reloc.symbol_type.get())
        })
        .collect();
    eprintln!(".debug$S relocations: {sites:?}");
    assert!(
        sites.iter().all(|(_, _, kind)| *kind == IMAGE_REL_AMD64_SECREL
            || *kind == IMAGE_REL_AMD64_SECTION),
        "unexpected relocation kinds in .debug$S: {sites:?}"
    );
    assert_eq!(
        sites.len(),
        6,
        "the fixture's .debug$S holds six relocations, measured in 段階4-B-xx"
    );

    // The types section needs no relocation at all, which is what lets its
    // records move into the TPI stream with only their indices renumbered.
    let types = object
        .sections
        .iter()
        .find(|section| section.name == b".debug$T")
        .expect("a .debug$T section");
    assert!(
        types.relocations.is_empty(),
        ".debug$T carried {} relocations, which the plan does not expect",
        types.relocations.len()
    );
    eprintln!(".debug$T {} B, {} relocations", types.contents.len(), types.relocations.len());
}

/// Real `cl` objects pad subsections to four bytes and hold sizes that are not
/// multiples of four. Walking every CodeView section of the CRT libraries is the
/// regression 段階4-B-xxiii fixes: the walk used to stop with "the subsection at
/// 190 claims 299171840 bytes" on `msvcrt.lib(exe_main.obj)`, and the linker had
/// to give up copying that input's symbol records.
#[test]
fn every_codeview_section_in_the_real_libraries_walks() {
    let Some((msvc, ucrt, _)) = common::crt_libs() else {
        eprintln!("skipped: no MSVC CRT libraries found");
        return;
    };
    let mut walked = 0;
    let mut with_symbols = 0;
    let mut stubs = 0;
    let mut failures: Vec<String> = Vec::new();
    for path in [msvc.join("msvcrt.lib"), msvc.join("vcruntime.lib"), ucrt.join("libucrt.lib")] {
        let Ok(bytes) = std::fs::read(&path) else {
            eprintln!("skipped: {} is not readable", path.display());
            continue;
        };
        let Ok(archive) = mold_coff::archive::Archive::parse(&path.to_string_lossy(), &bytes)
        else {
            eprintln!("skipped: {} does not parse as an archive", path.display());
            continue;
        };
        for member in archive.objects() {
            // The stub members of an import library are named after the DLL they
            // stand for, and their `.debug$S` is not a subsection chain at all
            // (measured on `msvcrt.lib`: three such members -- VCRUNTIME140.dll,
            // VCRUNTIME140_1.dll, VCRUNTIME140_THREADS.dll -- each holding a
            // 70-byte section that opens `02 00 00 00 17 00 09 00 …`). They are
            // never linked as objects, so they are skipped here; that our reader
            // leaves `is_import` false for them is noted in the progress file.
            if member.name.ends_with(b".dll") {
                stubs += 1;
                continue;
            }
            let Ok(object) = reader::parse("member", member.data) else { continue };
            for section in object.sections.iter().filter(|sec| sec.name.starts_with(b".debug$S")) {
                match pdb::subsections(section.contents) {
                    Ok(subs) => {
                        walked += 1;
                        if subs.iter().any(|sub| sub.kind == CV_SECTION_SYMBOL_RECORDS) {
                            with_symbols += 1;
                        }
                    }
                    Err(err) => {
                        let head: String = section.contents[..section.contents.len().min(16)]
                            .iter()
                            .map(|byte| format!("{byte:02x}"))
                            .collect::<Vec<_>>()
                            .join(" ");
                        failures.push(format!(
                            "{}: {err} (section {} B starts {head})",
                            String::from_utf8_lossy(&member.name),
                            section.contents.len()
                        ));
                    }
                }
            }
        }
    }
    eprintln!(
        "CodeView sections walked: {walked}, holding symbol records: {with_symbols}, import stubs skipped: {stubs}"
    );
    assert!(walked > 100, "the libraries hold few CodeView sections: only {walked}");
    assert!(with_symbols > 100, "few of those sections hold symbol records: only {with_symbols}");
    assert!(stubs > 0, "no import stubs were seen: the archives may have changed");
    assert!(
        failures.is_empty(),
        "{} CodeView sections failed to walk: {:?}",
        failures.len(),
        &failures[..failures.len().min(3)]
    );
}
