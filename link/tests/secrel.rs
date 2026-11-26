//! Stage 2's section-relative check: `SECREL`/`SECTION` name a place by its
//! offset inside one section and the number of that section in the image.
//! The reference linker's bytes and the program's own reading of the pair
//! both have to agree.

mod common;

use common::*;

#[test]
fn a_pair_names_a_place_by_offset_and_section_number() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "secrel") else {
        eprintln!("skipped: the section-relative fixtures could not be assembled");
        return;
    };

    // `pair.s` writes `.secrel32 mark` and `.secidx mark`, and its entry
    // checks both numbers at run time: the section must be the first one in
    // the table, and the offset must land inside it.
    let out = work.dir.join("secrel.exe");
    link_ours(&work, &out, &[&work.object("pair")]);
    assert_eq!(run_image(&out), Some(42), "the pair did not name the place");

    let (loaded, bytes) = load(&out);
    let pair = loaded.section_bytes(&bytes, b".rdata");
    let secrel = u32::from_le_bytes(pair[0..4].try_into().unwrap());
    let secidx = u16::from_le_bytes(pair[4..6].try_into().unwrap());
    assert_eq!(secidx, 1, "the pair named section {secidx}");
    let first = &loaded.sections[0];
    assert_eq!(first.0, b".text", "the first section is not the one the offset is in");
    assert!(secrel < first.4, "the offset {secrel} is past the {} bytes of .text", first.4);

    // The reference linker writes the same six bytes: agreement on what the
    // numbers mean, not just on whether the program runs.
    let reference = work.dir.join("secrel-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("pair")]) {
        let (reference_loaded, reference_bytes) = load(&reference);
        let theirs = reference_loaded.section_bytes(&reference_bytes, b".rdata");
        assert_eq!(&pair[0..6], &theirs[0..6], "the two linkers wrote different pairs");
        assert_eq!(run_image(&reference), Some(42));
    }
}
