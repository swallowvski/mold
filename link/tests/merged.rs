//! Stage 2's section-merging check: an object may cut one image section into
//! pieces named `base$suffix`, and the name says both which section the piece
//! belongs to and where it sits inside it.

mod common;

use common::*;

/// `movabs rax, 0x1111222233334444; ret` and `movabs rax, 0xdeadbeefcafebabe;
/// ret`, the two pieces of `.text`.
const EARLY: &[u8] = &[0x48, 0xb8, 0x44, 0x44, 0x33, 0x33, 0x22, 0x22, 0x11, 0x11, 0xc3];
const LATE: &[u8] = &[0x48, 0xb8, 0xbe, 0xba, 0xfe, 0xca, 0xef, 0xbe, 0xad, 0xde, 0xc3];

/// The two quads of `.mydata`, little endian.
const ONE: &[u8] = &[0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x11];
const TWO: &[u8] = &[0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22, 0x22];

fn first_at(hay: &[u8], needle: &[u8], what: &str) -> usize {
    hay.windows(needle.len())
        .position(|w| w == needle)
        .unwrap_or_else(|| panic!("{what} ({needle:?}) is not in the section"))
}

#[test]
fn pieces_join_the_section_their_names_name_and_keep_their_names_order() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "merged") else {
        eprintln!("skipped: the merged-section fixtures could not be assembled");
        return;
    };

    // `b_first.obj` is given before `a_second.obj`, so appending in command
    // order would put `.text$b` first. The names say otherwise.
    let out = work.dir.join("merged.exe");
    link_ours(
        &work,
        &out,
        &[&work.object("entry"), &work.object("b_first"), &work.object("a_second")],
    );
    assert_eq!(run_image(&out), Some(42), "the merged program does not run");

    let (loaded, bytes) = load(&out);
    let names: Vec<String> =
        loaded.sections.iter().map(|s| String::from_utf8_lossy(&s.0).into_owned()).collect();
    for piece in [".text$a", ".text$b", ".mydata$one", ".mydata$two"] {
        assert!(!names.iter().any(|n| n == piece), "a piece name reached the image: {names:?}");
    }
    assert_eq!(
        names.iter().filter(|n| n.as_str() == ".text").count(),
        1,
        "two .text sections: {names:?}"
    );
    assert_eq!(
        names.iter().filter(|n| n.as_str() == ".mydata").count(),
        1,
        "no merged .mydata: {names:?}"
    );

    let text = loaded.section_bytes(&bytes, b".text");
    assert!(
        first_at(text, EARLY, "the .text$a piece") < first_at(text, LATE, "the .text$b piece"),
        "`.text$a` did not come first"
    );
    let mydata = loaded.section_bytes(&bytes, b".mydata");
    assert!(
        first_at(mydata, ONE, "the .mydata$one piece")
            < first_at(mydata, TWO, "the .mydata$two piece"),
        "`.mydata$one` did not come first"
    );

    // The reference linker orders them the same way, which is what makes the
    // check above a check of agreement rather than of my own preference.
    let reference = work.dir.join("merged-ref.exe");
    if link_reference(
        &tools,
        &work,
        &reference,
        &[&work.object("entry"), &work.object("b_first"), &work.object("a_second")],
    ) {
        let (reference_loaded, reference_bytes) = load(&reference);
        let reference_text = reference_loaded.section_bytes(&reference_bytes, b".text");
        assert!(
            first_at(reference_text, EARLY, "lld's .text$a piece")
                < first_at(reference_text, LATE, "lld's .text$b piece"),
            "lld ordered the pieces differently, so the check itself is wrong"
        );
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn linker_metadata_sections_are_not_carried_into_the_image() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "debug") else {
        eprintln!("skipped: the debug fixtures could not be assembled");
        return;
    };

    // An object compiled with CodeView carries `.debug$S` and `.debug$T`,
    // whose relocations name sections rather than addresses. Neither
    // `lld-link` nor mold puts them in an image until the stage that writes
    // a PDB, and the objects' other sections still link and run.
    let out = work.dir.join("nodebug.exe");
    link_ours(&work, &out, &[&work.object("debugged")]);
    assert_eq!(run_image(&out), Some(42), "an object with debug info does not link");

    let (loaded, _) = load(&out);
    for section in &loaded.sections {
        assert!(
            !section.0.starts_with(b".debug"),
            "debug info reached the image: {:?}",
            String::from_utf8_lossy(&section.0)
        );
    }

    let reference = work.dir.join("nodebug-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("debugged")]) {
        let (reference_loaded, _) = load(&reference);
        let ours: Vec<String> =
            loaded.sections.iter().map(|s| String::from_utf8_lossy(&s.0).into_owned()).collect();
        let theirs: Vec<String> = reference_loaded
            .sections
            .iter()
            .map(|s| String::from_utf8_lossy(&s.0).into_owned())
            .collect();
        assert_eq!(ours, theirs, "the section list differs from the reference linker's");
        assert_eq!(run_image(&reference), Some(42));
    }
}
