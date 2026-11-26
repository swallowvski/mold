//! `/THROWINGNEW`, the directive `libcmt.lib(new_scalar.obj)` carries. It looks
//! like a switch that should pull the throwing `operator new` in, but measured
//! against `lld-link` on the same two files it asks for nothing: the member
//! defining the name stays out, the image is byte-for-byte the same size with
//! or without the option, and the directive is not even recognised in the
//! `:NO` spelling (lld reads that as an input file). We accept it and set it
//! aside, and this test pins that no member is pulled while `/INCLUDE:` on the
//! same pair does pull one -- the control that shows the fixture is wired up.

mod common;

use common::{
    archive, holds_pattern, link_ours_optioned, link_reference_optioned, run_image, tools, work,
};

const NEW: &[u8] = b"THROW-NEW";

#[test]
fn the_throwing_new_directive_asks_for_nothing_but_include_does() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "throwingnew") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let library = work.dir.join("newlib.lib");
    if !archive(&tools, &library, &[&work.object("marker")]) {
        eprintln!("skipped: no archiver to make a .lib with (set MOLD_COFF_LLVM_AR)");
        return;
    }
    let asker = work.object("asker");
    let inputs = [asker.as_path(), library.as_path()];

    // The directive in the object: nothing is pulled, and the link says nothing
    // about it.
    let out = work.dir.join("thndefault.exe");
    link_ours_optioned(&work, &out, &[], &inputs);
    let bytes = std::fs::read(&out).expect("the image");
    assert!(
        !holds_pattern(&bytes, NEW),
        "the /throwingnew directive pulled a member that nothing refers to"
    );
    assert_eq!(run_image(&out), Some(42), "the program did not run");
    let log = std::fs::read_to_string(work.dir.join("thndefault.log")).unwrap_or_default();
    assert!(!log.contains("THROWINGNEW"), "the directive still produces a diagnostic: {log}");

    // The command line spelling is accepted and changes nothing.
    let asked = work.dir.join("thnopt.exe");
    link_ours_optioned(&work, &asked, &["/THROWINGNEW"], &inputs);
    let asked_bytes = std::fs::read(&asked).expect("the image");
    assert!(!holds_pattern(&asked_bytes, NEW), "/THROWINGNEW pulled a member on its own");
    assert_eq!(asked_bytes.len(), bytes.len(), "/THROWINGNEW changed the image");
    assert_eq!(run_image(&asked), Some(42));

    // The control: the same name forced with `/INCLUDE:` is answered.
    let forced = work.dir.join("forced.exe");
    link_ours_optioned(&work, &forced, &["/INCLUDE:opnew"], &inputs);
    assert!(
        holds_pattern(&std::fs::read(&forced).expect("the image"), NEW),
        "/INCLUDE:opnew did not pull the member"
    );
    assert_eq!(run_image(&forced), Some(42));

    // `lld-link` behaves the same way about the directive.
    let reference = work.dir.join("lld.exe");
    if link_reference_optioned(&tools, &work, &reference, &[], &inputs) {
        let theirs = std::fs::read(&reference).expect("lld's image");
        assert_eq!(
            holds_pattern(&theirs, NEW),
            holds_pattern(&bytes, NEW),
            "lld treats /throwingnew differently about the member"
        );
        assert_eq!(run_image(&reference), Some(42), "lld disagrees");
    }
}
