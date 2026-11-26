//! Stage 2's common definitions: the tentative definition C writes for
//! `int x;` has no section and carries its size, and two objects declaring the
//! same name mean one variable -- not a clash, and not a name to ask an archive
//! for. `lld-link` is the reference for what the program sees.

mod common;

use common::*;

/// `put` writes 20 into a common named `shared`; `get` reads it back and adds
/// 22. Each of the two objects declares the common, so the link has to give the
/// name one place with room enough. Answering anything but 42 means the two
/// declarations did not share a place.
#[test]
fn two_objects_declaring_one_common_share_a_place() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "commons") else {
        eprintln!("skipped: the commons fixtures could not be assembled");
        return;
    };
    let paths = [work.object("entry"), work.object("a"), work.object("b")];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    let out = work.dir.join("commons.exe");
    link_ours_optioned(&work, &out, &["/ENTRY:answer"], &inputs);
    assert_eq!(
        run_image(&out),
        Some(42),
        "the two declarations of `shared` did not come to rest in one place"
    );

    let reference = work.dir.join("commons-ref.exe");
    if !link_reference_optioned(&tools, &work, &reference, &["/ENTRY:answer"], &inputs) {
        eprintln!("skipped: no reference linker, only our own answer was checked");
        return;
    }
    assert_eq!(
        run_image(&reference),
        Some(42),
        "`lld-link` does not answer 42 for the same three objects"
    );
}

/// A common is a definition, not a name to hunt through archives for, and two
/// declarations of one name -- even from different files -- share a place:
/// `lld-link` reads no member for the CRT's `__dyn_tls_init_callback`, where we
/// used to take `libcmt.lib(tlsdyn.obj)` with its own copy of the code
/// (段階2-DUPLIB3/5).
#[test]
fn a_common_declared_by_an_archive_member_shares_the_same_place() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "commons") else {
        eprintln!("skipped: the commons fixtures could not be assembled");
        return;
    };
    // `a.s` declares the common and defines `put`; it reaches the link only
    // through the archive, because nothing else defines `put`. Its declaration
    // of `shared` has to join the one `b.s` already made, not take room of its
    // own: reading its own place would answer 22 instead of 42.
    let lib = work.dir.join("shared.lib");
    if !archive(&tools, &lib, &[&work.object("a")]) {
        eprintln!("skipped: no archiver found (set MOLD_COFF_AR to llvm-ar)");
        return;
    }
    let paths = [work.object("entry"), work.object("b"), lib.clone()];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    let out = work.dir.join("merged.exe");
    link_ours_optioned(&work, &out, &["/ENTRY:answer"], &inputs);
    assert_eq!(
        run_image(&out),
        Some(42),
        "the common from the archive member did not share the place the other declared"
    );

    let reference = work.dir.join("merged-ref.exe");
    if !link_reference_optioned(&tools, &work, &reference, &["/ENTRY:answer"], &inputs) {
        eprintln!("skipped: no reference linker, only our own answer was checked");
        return;
    }
    assert_eq!(
        run_image(&reference),
        Some(42),
        "`lld-link` does not answer 42 for the same inputs"
    );
}
