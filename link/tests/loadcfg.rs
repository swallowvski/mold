//! Stage 2's load-configuration check: when an object carries the structure
//! the header can name, the entry has to point at it and claim exactly the
//! length the structure declares for itself. `lld-link` is the comparison.

mod common;

use common::*;

const LOAD_CONFIG: u32 = 10;

#[test]
fn a_load_configuration_is_named_with_the_length_it_declares() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "loadcfg") else {
        eprintln!("skipped: the load-configuration fixtures could not be assembled");
        return;
    };

    // The object says the structure is 24 bytes in its own first field.
    let out = work.dir.join("loadcfg.exe");
    link_ours(&work, &out, &[&work.object("cfg")]);
    assert_eq!(run_image(&out), Some(42), "the program did not run");

    let (loaded, _) = load(&out);
    let entry = loaded
        .directories
        .iter()
        .find(|(index, _, _)| *index == LOAD_CONFIG)
        .expect("the header names no load configuration");
    assert_eq!(entry.2, 24, "the entry does not carry the length the structure declares");
    let cfg =
        loaded.sections.iter().find(|s| s.0 == b".00cfg").expect("the image has no .00cfg section");
    assert_eq!(entry.1, cfg.1, "the entry does not point at the start of .00cfg");

    // The reference linker agrees on both numbers.
    let reference = work.dir.join("loadcfg-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("cfg")]) {
        let (reference_loaded, _) = load(&reference);
        let theirs = reference_loaded
            .directories
            .iter()
            .find(|(index, _, _)| *index == LOAD_CONFIG)
            .expect("lld names no load configuration");
        let their_cfg = reference_loaded
            .sections
            .iter()
            .find(|s| s.0 == b".00cfg")
            .or_else(|| {
                // lld may fold `.00cfg` into another section; what has to
                // agree is the length, and the RVA must still land inside one
                // of its sections.
                reference_loaded.sections.iter().find(|s| s.1 == theirs.1)
            })
            .expect("lld's entry points outside its sections");
        assert_eq!(theirs.2, entry.2, "lld claims a different length");
        assert_eq!(their_cfg.1, theirs.1, "lld's entry starts elsewhere");
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn an_image_without_a_load_configuration_leaves_the_entry_out() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the plain fixtures could not be assembled");
        return;
    };

    // A program that carries no such structure leaves the entry zero, which
    // is what the format reads as "there is none of these in this image".
    let out = work.dir.join("nocfg.exe");
    link_ours(&work, &out, &[&work.object("entry"), &work.object("answer")]);
    assert_eq!(run_image(&out), Some(42), "the plain program did not run");

    let (loaded, _) = load(&out);
    assert!(
        !loaded.directories.iter().any(|(index, _, _)| *index == LOAD_CONFIG),
        "an image with no load configuration named one: {:?}",
        loaded.directories
    );
}
