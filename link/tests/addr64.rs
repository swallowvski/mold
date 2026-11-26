//! Stage 2's absolute-address check: a 64-bit field naming a function has to
//! hold where the image will really sit. The CRT's initializer arrays and C++
//! vtables are built this way, so the value is checked against the reference
//! linker's, and the program is run.

mod common;

use common::*;

#[test]
fn a_whole_address_names_where_the_image_sits() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "addr64") else {
        eprintln!("skipped: the absolute-address fixtures could not be assembled");
        return;
    };

    // `answer.s` leaves a `.quad answer` in `.rdata`; `entry.s` reads it and
    // calls through it. Only the right address makes the program end at 42.
    let out = work.dir.join("addr64.exe");
    link_ours(&work, &out, &[&work.object("entry"), &work.object("answer")]);
    assert_eq!(run_image(&out), Some(42), "the call through the stored address failed");

    let (loaded, bytes) = load(&out);
    let stored = loaded.section_bytes(&bytes, b".rdata");
    assert!(stored.len() >= 8, "the .rdata is shorter than the field");
    let address = u64::from_le_bytes(stored[0..8].try_into().unwrap());
    let base = 0x1_4000_0000u64;
    assert!(address >= base, "the address {address:#x} is not in an image loaded at {base:#x}");
    let rva = (address - base) as u32;
    let text = loaded.sections.iter().find(|s| s.0 == b".text").expect("the image has no .text");
    assert!(
        rva >= text.1 && rva < text.1 + text.4,
        "the stored address {rva:#x} lies outside .text ({:#x}..{:#x})",
        text.1,
        text.1 + text.4
    );

    // The reference linker writes the same eight bytes.
    let reference = work.dir.join("addr64-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("entry"), &work.object("answer")]) {
        let (reference_loaded, reference_bytes) = load(&reference);
        let their = reference_loaded.section_bytes(&reference_bytes, b".rdata");
        assert_eq!(&stored[0..8], &their[0..8], "the two linkers stored different addresses");
        assert_eq!(run_image(&reference), Some(42));
    }
}

/// The blocks of a `.reloc` body: how many, and the entries' low twelve bits
/// and type.
fn read_relocs(body: &[u8]) -> (usize, Vec<(u16, u16)>) {
    let mut blocks = 0;
    let mut entries = Vec::new();
    let mut at = 0;
    while at + 8 <= body.len() {
        let page = u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
        let size =
            u32::from_le_bytes([body[at + 4], body[at + 5], body[at + 6], body[at + 7]]) as usize;
        if page == 0 || size < 8 || at + size > body.len() {
            break;
        }
        blocks += 1;
        for word in body[at + 8..at + size].as_chunks::<2>().0 {
            let entry = u16::from_le_bytes([word[0], word[1]]);
            if entry >> 12 != 0 {
                entries.push((entry >> 12, entry & 0xfff));
            }
        }
        at += size;
    }
    (blocks, entries)
}

#[test]
fn a_moveable_image_still_runs_wherever_the_loader_puts_it() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "addr64") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let paths = [work.object("entry"), work.object("answer")];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    // `/FIXED:NO` asks for an image the loader may move. The eight-byte field
    // in `.rdata` holds an address, so it needs one entry of type DIR64
    // pointing at it, and the program has to run wherever it lands.
    let out = work.dir.join("moveable.exe");
    link_ours_optioned(&work, &out, &["/FIXED:NO"], &inputs);
    let (loaded, bytes) = load(&out);
    assert_eq!(run_image(&out), Some(42), "the moveable program did not run");

    let reloc = loaded
        .directories
        .iter()
        .find(|(index, _, _)| *index == 5)
        .expect("the header names no base relocation directory");
    let at = loaded.offset_of(reloc.1).expect("the relocations are not in the file");
    let (blocks, entries) = read_relocs(&bytes[at..at + reloc.2 as usize]);
    assert_eq!(blocks, 1, "one field needs one page block");
    assert_eq!(entries, vec![(10, 0)], "the entry is not one DIR64 where the table sits");

    // The reference linker, for the same input, claims the same length.
    let reference = work.dir.join("moveable-ref.exe");
    if link_reference_optioned(&tools, &work, &reference, &["/FIXED:NO"], &inputs) {
        let (reference_loaded, reference_bytes) = load(&reference);
        let theirs = reference_loaded
            .directories
            .iter()
            .find(|(index, _, _)| *index == 5)
            .expect("lld names no base relocation directory");
        let their_at = reference_loaded.offset_of(theirs.1).expect("lld's relocations in file");
        let (their_blocks, their_entries) =
            read_relocs(&reference_bytes[their_at..their_at + theirs.2 as usize]);
        assert_eq!(their_blocks, blocks, "lld groups the relocations differently");
        assert_eq!(their_entries, entries, "lld fixes different fields");
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn a_fixed_image_writes_no_base_relocations() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "addr64") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let paths = [work.object("entry"), work.object("answer")];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();
    let out = work.dir.join("fixed.exe");
    link_ours(&work, &out, &inputs);
    let (loaded, _) = load(&out);
    assert!(
        !loaded.directories.iter().any(|(index, _, _)| *index == 5),
        "a /FIXED image named base relocations: {:?}",
        loaded.directories
    );
    assert_eq!(run_image(&out), Some(42));
}
