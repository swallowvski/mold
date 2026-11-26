//! A reference inside an object to a COMDAT copy that the group rules
//! discarded. The plain `.rdata` belongs to no group, so it is always in the
//! image, and it names `dup_fn` in the object whose copy lost the choice.
//! Measured here (and against `lld-link` on the same inputs): the answer is the
//! copy that survived, and the program still reaches 42.

mod common;

use common::{link_ours, link_reference, run_image, tools, work};

#[test]
fn a_reference_to_a_discarded_copy_finds_the_copy_that_survived() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "comdatref") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    // `keep` first: its `dup_fn` owns the group, `drop`'s copy is discarded.
    let keep = work.object("keep");
    let drop = work.object("drop");
    let inputs = [keep.as_path(), drop.as_path()];

    let out = work.dir.join("dup.exe");
    link_ours(&work, &out, &inputs);
    assert_eq!(run_image(&out), Some(42), "the kept copy did not run");

    // The section-relative field names the function: it has to point at the
    // kept body (`movl $42`), not the discarded one (`movl $7`).
    let (loaded, bytes) = common::load(&out);
    let rdata = loaded.section_bytes(&bytes, b".rdata");
    let text = loaded.section_bytes(&bytes, b".text");
    assert!(!rdata.is_empty() && !text.is_empty(), "the image lost .rdata or .text");
    let secret = u32::from_le_bytes([rdata[0], rdata[1], rdata[2], rdata[3]]) as usize;
    let body = &text[secret..secret + 6];
    assert_eq!(
        body,
        [0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3],
        "the reference landed on the discarded copy: {body:?}"
    );

    // `lld-link` agrees about the exit code on the same inputs.
    let reference = work.dir.join("dup-lld.exe");
    if link_reference(&tools, &work, &reference, &inputs) {
        assert_eq!(run_image(&reference), Some(42), "the reference link disagrees");
    }
}
