//! Stage 2's data-directory check: an image that holds unwind tables, an
//! import address table, or a load configuration has to say so in its header,
//! or the loader walks into a wall. The reference linker's entries are the
//! comparison.

mod common;

use common::*;

const EXCEPTION: u32 = 3;
const IAT: u32 = 12;

fn directory(loaded: &Loaded, index: u32) -> Option<(u32, u32)> {
    loaded.directories.iter().find(|(at, _, _)| *at == index).map(|(_, rva, size)| (*rva, *size))
}

#[test]
fn the_unwind_tables_are_named_by_the_header() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "directories") else {
        eprintln!("skipped: the directory fixtures could not be assembled");
        return;
    };

    // A C++ function on x64 always carries unwind info, so the image needs an
    // exception directory pointing at the whole of `.pdata`.
    let out = work.dir.join("directories.exe");
    link_ours(&work, &out, &[&work.object("entry"), &work.object("probe")]);
    assert_eq!(run_image(&out), Some(42), "the two-language program did not run");

    let (loaded, _) = load(&out);
    let pdata = loaded
        .sections
        .iter()
        .find(|s| s.0 == b".pdata")
        .expect("the image has no .pdata, so the fixture is wrong");
    let entry = directory(&loaded, EXCEPTION).expect("the header names no exception directory");
    assert_eq!(entry.0, pdata.1, "the exception directory does not start at .pdata");
    assert_eq!(entry.1, pdata.4, "the exception directory does not cover all of .pdata");

    // No imports in this program, so the import entries stay out rather than
    // claiming something that is not there.
    assert!(directory(&loaded, IAT).is_none(), "an image with no imports named an IAT");

    let reference = work.dir.join("directories-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("entry"), &work.object("probe")]) {
        let (reference_loaded, _) = load(&reference);
        let theirs =
            directory(&reference_loaded, EXCEPTION).expect("lld names no exception directory");
        // lld may merge the pieces differently, so the sizes can differ; the
        // entry must still describe the whole of the image's own `.pdata`.
        let their_pdata = reference_loaded
            .sections
            .iter()
            .find(|s| s.0 == b".pdata")
            .expect("lld's image has no .pdata");
        assert_eq!(theirs.0, their_pdata.1, "lld's entry starts elsewhere than its .pdata");
        assert_eq!(theirs.1, their_pdata.4, "lld's entry does not cover its .pdata");
        assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
    }
}

#[test]
fn the_import_address_table_is_one_named_range() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(kernel32) = kernel32_lib() else {
        eprintln!("skipped: no Windows SDK import library (set MOLD_COFF_KERNEL32)");
        return;
    };
    let Some(work) = work(&tools, "imports") else {
        eprintln!("skipped: the import fixtures could not be assembled");
        return;
    };

    let out = work.dir.join("iat.exe");
    link_ours(&work, &out, &[&work.object("plain"), &kernel32]);
    assert_eq!(run_image(&out), Some(42), "the imported call did not run");

    let (loaded, _) = load(&out);
    let import = directory(&loaded, 1).expect("the header names no import directory");
    let iat = directory(&loaded, IAT).expect("the header names no import address table");
    // One DLL with two names: the directory is 20 bytes plus a null entry,
    // and the address table holds a slot for each name plus the null.
    assert_eq!(import.1, 40, "the import directory is the wrong length");
    // One DLL with one name: a slot for it and a null to close the table.
    assert_eq!(iat.1, 2 * 8, "the IAT range does not cover the slot and its null");
    // The range has to lie inside one of the image's sections, or the header
    // points at nothing.
    let inside = loaded.sections.iter().any(|s| iat.0 >= s.1 && iat.0 + iat.1 <= s.1 + s.4);
    assert!(inside, "the IAT range {:#x}..{:#x} lies outside every section", iat.0, iat.0 + iat.1);

    let reference = work.dir.join("iat-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("plain"), &kernel32]) {
        let (reference_loaded, _) = load(&reference);
        let theirs = directory(&reference_loaded, IAT).expect("lld names no IAT");
        assert_eq!(theirs.1, iat.1, "lld's IAT range is a different length");
        assert_eq!(run_image(&reference), Some(42));
    }
}
