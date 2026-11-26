//! What `/GUARDSYM:<name>,S` does to member selection, measured against
//! `lld-link` on the same two files. The CRT leans on this directive --
//! `libvcruntime.lib` carries six of them (`__C_specific_handler`, the four
//! `__CxxFrameHandler` spellings, `longjmp`) and `libucrt.lib` one
//! (`_getdllprocaddr`) -- so it looks like a forced reference. It is not:
//! with nothing referring to `guardfn`, neither linker takes the member that
//! defines it. `/INCLUDE:` on the same pair does take it, which is the control
//! that shows the fixture and the library are wired up. (4-A-xxi found the
//! directive count; 4-A-xxii measured what it is worth.)

mod common;

use common::{
    archive, holds_pattern, link_ours_optioned, link_reference_optioned, run_image, tools, work,
};

const GUARD: &[u8] = b"GUARD-FN";

#[test]
fn a_guard_symbol_directive_does_not_force_a_member_but_include_does() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "guardsym") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let library = work.dir.join("guardlib.lib");
    if !archive(&tools, &library, &[&work.object("marker")]) {
        eprintln!("skipped: no archiver to make a .lib with (set MOLD_COFF_LLVM_AR)");
        return;
    }
    let asker = work.object("asker");
    let inputs = [asker.as_path(), library.as_path()];

    // The directive on its own: the member stays out, and the link is clean.
    let out = work.dir.join("guardsym.exe");
    link_ours_optioned(&work, &out, &[], &inputs);
    let bytes = std::fs::read(&out).expect("the image");
    assert!(!holds_pattern(&bytes, GUARD), "/GUARDSYM pulled a member that nothing refers to");
    assert_eq!(run_image(&out), Some(42), "the program did not run");

    // The control: the same name asked for with `/INCLUDE:` is answered, so
    // the library and the member name are wired up as intended.
    let forced = work.dir.join("forced.exe");
    link_ours_optioned(&work, &forced, &["/INCLUDE:guardfn"], &inputs);
    assert!(
        holds_pattern(&std::fs::read(&forced).expect("the image"), GUARD),
        "/INCLUDE:guardfn did not pull the member"
    );
    assert_eq!(run_image(&forced), Some(42));

    // `lld-link` reads the directive the same way.
    let reference = work.dir.join("lld.exe");
    if link_reference_optioned(&tools, &work, &reference, &[], &inputs) {
        let theirs = std::fs::read(&reference).expect("lld's image");
        assert_eq!(
            holds_pattern(&theirs, GUARD),
            holds_pattern(&bytes, GUARD),
            "lld treats /GUARDSYM differently about the member"
        );
        assert_eq!(run_image(&reference), Some(42), "lld disagrees");
    }
}
