//! Stage 2's first check: a `.lib` on the command line is an archive, and a
//! link takes from it only the members it needs.
//!
//! That rule is the difference between a library and a list of objects, so
//! the test asks for the same library twice: once with an object that needs
//! something from it, and once with an object that needs something else. The
//! member nobody asked for must not be in the image, which is checked by
//! looking for a pattern that only that member holds. `lld-link` is run on
//! the same inputs, and must make the same two decisions.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;
use mold_coff::coff::*;

/// The little-endian encoding of the immediate in `decoy`, the one member
/// this test expects to be left in the library unless something asks.
const DECOY: &[u8] = &[0xbe, 0xba, 0xfe, 0xca, 0xef, 0xbe, 0xad, 0xde];

/// The library both tests use, built in the work directory. Its member
/// holding `answer` is deliberately named longer than sixteen characters, so
/// the archive's long-name table has to be read to find it.
fn library(tools: &Tools, work: &Work) -> Option<PathBuf> {
    if tools.ar.is_none() {
        eprintln!("skipped: no archiver found (set MOLD_COFF_LLVM_AR to llvm-ar)");
        return None;
    }
    let long = work.dir.join("a-quite-long-member-name.obj");
    fs::copy(work.object("hidden"), &long).expect("copy the member");
    let members = [long.clone(), work.object("decoy")];
    let members: Vec<&Path> = members.iter().map(PathBuf::as_path).collect();
    let lib = work.dir.join("parts.lib");
    if !archive(tools, &lib, &members) {
        eprintln!("skipped: the archiver could not build parts.lib");
        return None;
    }
    Some(lib)
}

#[test]
fn a_library_gives_only_the_members_a_link_needs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "archive") else {
        eprintln!("skipped: the archive fixtures could not be assembled");
        return;
    };
    let Some(lib) = library(&tools, &work) else { return };

    // `entry` jumps to `answer`, which only the library holds: the member
    // that defines it is taken, the one that holds `decoy` is not.
    let needed = work.dir.join("needed.exe");
    link_ours(&work, &needed, &[&work.object("entry"), &lib]);
    let (loaded, bytes) = load(&needed);
    assert!(!holds_pattern(&bytes, DECOY), "a member nobody asked for was linked in");
    assert_eq!(run_image(&needed), Some(42), "the image from the library did not run");

    // `user` calls `decoy` as well, so the second member is now needed too.
    let also = work.dir.join("also.exe");
    link_ours(&work, &also, &[&work.object("user"), &lib]);
    let (also_loaded, also_bytes) = load(&also);
    assert!(holds_pattern(&also_bytes, DECOY), "the member the link asked for is missing");
    assert_eq!(run_image(&also), Some(42), "the image with both members did not run");

    // The reference linker must agree about which members are needed, on the
    // same inputs and the same options.
    let reference = work.dir.join("needed-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("entry"), &lib]) {
        let (reference_loaded, reference_bytes) = load(&reference);
        assert_loader_fields(&loaded, &reference_loaded);
        assert!(
            !holds_pattern(&reference_bytes, DECOY),
            "lld-link left a member out that mold-link took, or the reverse"
        );
    }
    let reference2 = work.dir.join("also-ref.exe");
    if link_reference(&tools, &work, &reference2, &[&work.object("user"), &lib]) {
        let (reference2_loaded, reference2_bytes) = load(&reference2);
        assert_loader_fields(&also_loaded, &reference2_loaded);
        assert!(holds_pattern(&reference2_bytes, DECOY), "lld-link made a different choice");
    }
}

#[test]
fn an_import_is_named_as_an_import_rather_than_as_undefined() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "archive") else {
        eprintln!("skipped: the archive fixtures could not be assembled");
        return;
    };

    // `entry` needs `answer`, and this library offers it as an import. An
    // import address table is not written yet, so the link must fail -- but
    // with the reason, the DLL and the library named, not a bare
    // "undefined symbol" that sends the user looking elsewhere.
    let lib = work.dir.join("fake.lib");
    write_import_library(&lib, "answer", "FAKE.dll", 7);
    let out = work.dir.join("fake.exe");
    let log = work.dir.join("fake.log");
    let (code, text) = run(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        &[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:entry",
            "/NODEFAULTLIB",
            "/FIXED",
            &format!("/OUT:{}", out.display()),
            work.object("entry").to_str().unwrap(),
            lib.to_str().unwrap(),
        ],
        &log,
    );
    assert!(!matches!(code, Some(0)), "an unfulfilled import was linked");
    assert!(
        text.contains("answer is offered as an import from FAKE.dll"),
        "the message was: {text}"
    );
    assert!(text.contains("stage-2"), "the message did not say when: {text}");
    assert!(!out.exists(), "a failed link left an output file behind");
}

#[test]
fn libraries_are_asked_in_the_order_the_command_line_gives() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "archive") else {
        eprintln!("skipped: the archive fixtures could not be assembled");
        return;
    };
    if tools.ar.is_none() {
        eprintln!("skipped: no archiver found (set MOLD_COFF_LLVM_AR to llvm-ar)");
        return;
    }

    // Two libraries, and the name the link needs is in the second one.
    let first = work.dir.join("first.lib");
    let second = work.dir.join("second.lib");
    if !archive(&tools, &first, &[work.object("decoy").as_path()])
        || !archive(&tools, &second, &[work.object("hidden").as_path()])
    {
        eprintln!("skipped: the archiver could not build the two libraries");
        return;
    }
    let out = work.dir.join("two.exe");
    link_ours(&work, &out, &[&work.object("entry"), &first, &second]);
    let (loaded, bytes) = load(&out);
    assert_eq!(loaded.subsystem, IMAGE_SUBSYSTEM_WINDOWS_CUI);
    assert!(!holds_pattern(&bytes, DECOY), "a library was emptied of members nobody needed");
    assert_eq!(run_image(&out), Some(42), "the answer came from the wrong library");

    // A library that holds no answer is not a reason to succeed or to blame
    // the wrong file: the message still names the symbol and the asker.
    let failed = work.dir.join("failed.exe");
    let log = work.dir.join("failed.log");
    let (code, text) = run(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        &[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:entry",
            "/NODEFAULTLIB",
            "/FIXED",
            &format!("/OUT:{}", failed.display()),
            work.object("entry").to_str().unwrap(),
            first.to_str().unwrap(),
        ],
        &log,
    );
    assert!(!matches!(code, Some(0)), "a link with nothing to answer it succeeded");
    assert!(text.contains("undefined symbol: answer"), "the message was: {text}");
    assert!(!failed.exists(), "a failed link left an output file behind");
}
