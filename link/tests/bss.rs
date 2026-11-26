//! Stage 2's uninitialized-storage check: a `.bss` is placed so that the
//! loader zeroes it, and a program that reads and writes there agrees with
//! the reference linker.

mod common;

use common::*;
use mold_coff::coff::*;

#[test]
fn storage_the_file_does_not_carry_is_placed_and_reads_as_zero() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "bss") else {
        eprintln!("skipped: the .bss fixtures could not be assembled");
        return;
    };

    // `storage.s` asks for 13 bytes of uninitialized storage at three
    // different alignments; `entry.s` checks that all of it reads zero before
    // anything is written, writes through it, and reads the values back.
    let out = work.dir.join("bss.exe");
    link_ours(&work, &out, &[&work.object("entry"), &work.object("storage")]);
    assert_eq!(run_image(&out), Some(42), "the .bss did not behave as storage");

    let (loaded, _) = load(&out);
    // The reference linkers fold `.bss` into `.data`, and we do the same, so the
    // storage is found by the shape the loader acts on rather than by a label
    // (段階4-B-xxxv).
    let bss = loaded
        .sections
        .iter()
        .find(|s| s.4 == 13 && s.2 == 0)
        .expect("the image has no zero-filled 13-byte section");
    assert_eq!(bss.0, b".data", "the .bss did not fold into .data");
    assert_eq!(
        bss.2, 0,
        "a section with no bytes was given a position in the file: offset {:#x}",
        bss.2
    );
    assert_ne!(bss.1, 0, "the section has no address to be written through");
    assert_eq!(bss.3 & IMAGE_SCN_CNT_UNINITIALIZED_DATA, IMAGE_SCN_CNT_UNINITIALIZED_DATA);

    // The reference linker gives the same extent, the same absence of file
    // contents, and the same answer at run time. It puts the storage in a
    // section it calls `.data`; what has to agree is the shape the loader
    // acts on, not the label.
    let reference = work.dir.join("bss-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("entry"), &work.object("storage")])
    {
        let (reference_loaded, _) = load(&reference);
        let theirs = reference_loaded
            .sections
            .iter()
            .find(|s| s.4 == 13 && s.2 == 0)
            .expect("lld has no zero-filled 13-byte section");
        assert_eq!(theirs.1, bss.1, "the two linkers placed it at different addresses");
        assert_eq!(run_image(&reference), Some(42));
    }
}
