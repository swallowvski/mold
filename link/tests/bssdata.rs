//! Stage 2's uninitialized data: a section that occupies memory but stores no
//! bytes in the file still has to give its symbols a place, or a reference to
//! them cannot be answered. `lld-link` is the reference for the answer.

mod common;

use common::*;

/// `slot` lives in `.bss`: no bytes in the file, four bytes of memory. The
/// program writes 42 there and reads it back, so the exit code says whether the
/// name came to rest somewhere it can be pointed at.
#[test]
fn a_symbol_in_an_uninitialized_section_can_be_pointed_at() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "bssdata") else {
        eprintln!("skipped: the bssdata fixture could not be assembled");
        return;
    };
    let object = work.object("entry");
    let inputs: [&std::path::Path; 1] = [&object];

    let reference = work.dir.join("ref.exe");
    if link_reference_optioned(&tools, &work, &reference, &["/ENTRY:answer"], &inputs) {
        assert_eq!(
            run_image(&reference),
            Some(42),
            "`lld-link` does not answer 42 for a .bss variable"
        );
    } else {
        eprintln!("skipped: no reference linker, only our own answer was checked");
    }

    let out = work.dir.join("mold.exe");
    link_ours_optioned(&work, &out, &["/ENTRY:answer"], &inputs);
    assert_eq!(run_image(&out), Some(42), "a reference to a .bss symbol could not be answered");

    if reference.exists() {
        let (ours, _) = load(&out);
        let (theirs, _) = load(&reference);
        assert_eq!(
            ours.size_of_uninitialized_data, theirs.size_of_uninitialized_data,
            "the header counts the room `.bss` leaves zero differently from `lld-link`"
        );
    }
}
