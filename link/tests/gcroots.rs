//! What `/OPT:REF` may discard, measured against `lld-link` on the same two
//! objects (4-A-x): sections that belong to no group -- code as well as data --
//! stay in the image whether the flag is on or off, and a group nothing reaches
//! goes when it is on and stays when `/OPT:NOREF` says otherwise. Each pattern
//! lives in one object only, so a byte search in the image is the measurement.

mod common;

use common::{holds_pattern, link_ours_optioned, link_reference_optioned, run_image, tools, work};

const PLAIN_DATA: &[u8] = b"PLAIN-DATA";
const PLAIN_CODE: &[u8] = b"PLAIN-CODE";
const GROUP_CODE: &[u8] = b"GROUP-CODE";

#[test]
fn only_group_pieces_are_discarded_and_both_halves_of_a_plain_section_survive() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "gcroots") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let plain = work.object("plain");
    let group = work.object("group");
    let inputs = [plain.as_path(), group.as_path()];

    // Asked to discard: the group goes, both halves of the plain object stay.
    let out = work.dir.join("ref.exe");
    link_ours_optioned(&work, &out, &["/OPT:REF"], &inputs);
    let bytes = std::fs::read(&out).expect("the image");
    assert_eq!(run_image(&out), Some(42), "the program did not run");
    assert!(holds_pattern(&bytes, PLAIN_DATA), "a plain data section was discarded");
    assert!(holds_pattern(&bytes, PLAIN_CODE), "a plain code section was discarded");
    assert!(!holds_pattern(&bytes, GROUP_CODE), "the unreferenced group survived");

    // Not asked: everything is there.
    let kept = work.dir.join("noref.exe");
    link_ours_optioned(&work, &kept, &["/OPT:NOREF"], &inputs);
    let kept = std::fs::read(&kept).expect("the image");
    for (name, pattern) in
        [("plain data", PLAIN_DATA), ("plain code", PLAIN_CODE), ("group", GROUP_CODE)]
    {
        assert!(holds_pattern(&kept, pattern), "/OPT:NOREF dropped {name}");
    }
    assert_eq!(run_image(&work.dir.join("noref.exe")), Some(42));

    // The reference linker decides the same way for all three.
    let reference = work.dir.join("lld-ref.exe");
    if link_reference_optioned(&tools, &work, &reference, &["/OPT:REF"], &inputs) {
        let theirs = std::fs::read(&reference).expect("lld's image");
        for (name, pattern) in
            [("plain data", PLAIN_DATA), ("plain code", PLAIN_CODE), ("group", GROUP_CODE)]
        {
            assert_eq!(
                holds_pattern(&theirs, pattern),
                holds_pattern(&bytes, pattern),
                "lld's /OPT:REF treats {name} differently"
            );
        }
        assert_eq!(run_image(&reference), Some(42));
    }
}
