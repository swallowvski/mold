//! Stage 2's COMDAT check: two objects carrying the same group -- what an
//! inline C++ function, or a generic Rust function, leaves behind -- are
//! linked into one copy, and the image still runs.

mod common;

use std::fs;

use common::*;
use mold_coff::{comdat, reader};

/// The body of `add7`: `push rax; mov [rsp+4],ecx; mov eax,[rsp+4]; add
/// eax,7; pop rcx; ret`. Counting it in the image says how many copies were
/// kept.
const ADD7: &[u8] =
    &[0x50, 0x89, 0x4c, 0x24, 0x04, 0x8b, 0x44, 0x24, 0x04, 0x83, 0xc0, 0x07, 0x59, 0xc3];

fn count(bytes: &[u8], pattern: &[u8]) -> usize {
    bytes.windows(pattern.len()).filter(|w| *w == pattern).count()
}

#[test]
fn same_size_compares_section_lengths() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler");
        return;
    };
    let work = work(&tools, "same_size").expect("assemble SAME_SIZE fixtures");
    let first = work.object("first");
    let equal = work.object("equal");
    let short = work.object("short");
    let any = work.object("any");
    let out = work.dir.join("same.exe");
    let reference = work.dir.join("reference.exe");
    for (a, b) in [(&first, &short), (&short, &first), (&first, &any), (&any, &first)] {
        let inputs = [a.as_path(), b.as_path()];
        if tools.lld_link.is_some() {
            assert!(
                link_reference_failing(&tools, &work, &reference, &inputs)
                    .contains("duplicate symbol: entry")
            );
        }
        let message = link_ours_failing(&work, &out, &inputs);
        for expected in ["entry", "SAME_SIZE", a.to_str().unwrap(), b.to_str().unwrap()] {
            assert!(message.contains(expected), "{message}");
        }
        assert!(!out.exists());
    }
    for (a, b, value) in [(&first, &equal, 42), (&equal, &first, 7)] {
        let inputs = [a.as_path(), b.as_path()];
        link_ours(&work, &out, &inputs);
        let (loaded, bytes) = load(&out);
        let expected = [0xb8, value, 0, 0, 0, 0xc3];
        assert!(loaded.section_bytes(&bytes, b".text").starts_with(&expected));
        if link_reference(&tools, &work, &reference, &inputs) {
            let (loaded, bytes) = load(&reference);
            assert!(loaded.section_bytes(&bytes, b".text").starts_with(&expected));
        }
    }
}

#[test]
fn two_copies_of_a_group_become_one() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "comdat") else {
        eprintln!("skipped: the COMDAT fixtures could not be built");
        return;
    };
    let (entry, a, b) = (work.object("entry"), work.object("a"), work.object("b"));

    // The fixtures have to keep carrying the group, or this test checks
    // nothing: both objects define the same COMDAT key.
    let mut keys = Vec::new();
    for object in [&a, &b] {
        let bytes = fs::read(object).expect("read the object");
        let parsed = reader::parse("comdat.obj", &bytes).expect("parse the object");
        for si in 0..parsed.sections.len() {
            if let Some(group) = comdat::of(&parsed, si, 8) {
                keys.push((String::from_utf8_lossy(group.key).into_owned(), group.parent));
            }
        }
    }
    assert!(
        keys.iter().filter(|(key, _)| key == "?add7@@YAHH@Z").count() >= 2,
        "neither fixture carries a second copy of add7: {keys:?}"
    );
    assert!(
        keys.iter().any(|(_, parent)| parent.is_some()),
        "no associative half (the unwind data) to carry along: {keys:?}"
    );

    let out = work.dir.join("comdat.exe");
    link_ours(&work, &out, &[&entry, &a, &b]);
    assert_eq!(run_image(&out), Some(42), "the deduplicated program disagrees");

    let (loaded, bytes) = load(&out);
    let text = loaded.section_bytes(&bytes, b".text");
    assert_eq!(count(text, ADD7), 1, "the group was kept more than once, or not at all");

    // The reference linker makes the same choice in size terms. It puts
    // `.xdata` inside `.rdata`, which is a layout difference rather than a
    // disagreement about what to keep, so the comparison is of the sections
    // that carry the kept copies.
    if tools.lld_link.is_some() {
        let reference = work.dir.join("comdat-ref.exe");
        if link_reference(&tools, &work, &reference, &[&entry, &a, &b]) {
            let (reference_loaded, reference_bytes) = load(&reference);
            assert_eq!(
                loaded.machine, reference_loaded.machine,
                "the machine differs from the reference"
            );
            assert_eq!(
                loaded.subsystem, reference_loaded.subsystem,
                "the subsystem differs from the reference"
            );
            assert_eq!(
                text.len(),
                reference_loaded.section_bytes(&reference_bytes, b".text").len(),
                "the kept code differs in size from lld's, which also drops one copy"
            );
            assert_eq!(
                loaded.section_bytes(&bytes, b".pdata").len(),
                reference_loaded.section_bytes(&reference_bytes, b".pdata").len(),
                "the unwind table kept a different number of entries"
            );
            assert_eq!(run_image(&reference), Some(42));
        } else {
            eprintln!("skipped part of the test: the reference link failed");
        }
    } else {
        eprintln!("skipped part of the test: no lld-link found (set MOLD_COFF_LLD_LINK)");
    }
}

#[test]
fn a_group_taken_from_a_library_is_linked_once() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "comdat") else {
        eprintln!("skipped: the COMDAT fixtures could not be built");
        return;
    };

    // The library case: the group's second copy is inside a .lib, and the
    // member that carries it is taken for another name. Choosing must happen
    // after that member joins, and the copy that is already in the image
    // wins.
    let lib = work.dir.join("second.lib");
    if !archive(&tools, &lib, &[&work.object("b")]) {
        eprintln!("skipped: no archiver found (set MOLD_COFF_LLVM_AR)");
        return;
    }

    let out = work.dir.join("comdat-lib.exe");
    link_ours(&work, &out, &[&work.object("entry"), &work.object("a"), &lib]);
    assert_eq!(run_image(&out), Some(42), "the library's copy did not answer use_b");

    let (loaded, bytes) = load(&out);
    let text = loaded.section_bytes(&bytes, b".text");
    assert_eq!(count(text, ADD7), 1, "the library brought a second copy of the group");
}
