//! Stage 2's linker-provided-names check: `__ImageBase` is a name no object
//! defines, and the link has to answer it -- both for a reference measured
//! from the field and for a field that holds an address on its own.

mod common;

use common::*;

#[test]
fn the_image_header_is_a_name_the_linker_answers() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "imagebase") else {
        eprintln!("skipped: the image-base fixtures could not be assembled");
        return;
    };

    // The program reads the two bytes at `__ImageBase` and checks they are
    // `MZ`, and checks that the `ADDR32NB` field naming the same place holds
    // zero. Both are answered by the link, and both are checked at run time.
    let out = work.dir.join("imagebase.exe");
    link_ours(&work, &out, &[&work.object("probe")]);
    assert_eq!(run_image(&out), Some(42), "`__ImageBase` did not name the image header");

    // The reference linker's answer is the same address, and its program
    // reads the same two bytes.
    let reference = work.dir.join("imagebase-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("probe")]) {
        assert_eq!(run_image(&reference), Some(42));
        let (loaded, _) = load(&out);
        let (reference_loaded, _) = load(&reference);
        let text =
            loaded.sections.iter().find(|s| s.0 == b".text").expect("the image has no .text");
        let their_text = reference_loaded
            .sections
            .iter()
            .find(|s| s.0 == b".text")
            .expect("the reference has no .text");
        assert_eq!(text.1, their_text.1, "the two linkers placed the code apart");
    }
}

#[test]
fn a_name_nothing_defines_and_the_linker_does_not_answer_is_named() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "imagebase") else {
        eprintln!("skipped: the image-base fixtures could not be assembled");
        return;
    };

    // The answer is not open-ended: a name the linker does not promise stays
    // an error naming the asker, so this is not a way to hide a missing
    // object file.
    let out = work.dir.join("unknown.exe");
    let text = link_ours_extra(
        &work,
        &out,
        &["/DEFAULTLIB:nothing-of-this-name-would-exist"],
        &[&work.object("probe")],
    );
    assert!(text.contains("nothing-of-this-name"), "the message was: {text}");
}
