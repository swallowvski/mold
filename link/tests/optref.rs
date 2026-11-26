//! `/OPT:REF`: what a linker may leave out. Measured against `lld-link` on the
//! same four inputs (4-A-i): an unreferenced COMDAT group goes, a section that
//! belongs to no group stays, and a name the link was forced to ask for stays
//! however little reaches it. The fixture `entry.s` only returns 42 when both
//! live pieces survived, so the exit code says the survivors are intact.

mod common;

use common::{
    archive, holds_pattern, link_ours_optioned, link_reference_optioned, run_image, tools, work,
};

const PLAIN: &[u8] = b"PLAIN-UNREFERENCED";
const UNUSED: &[u8] = b"UNUSED-PIECE";
const ANCHOR: &[u8] = b"ANCHOR-PULLED";

fn inputs(work: &common::Work) -> Vec<std::path::PathBuf> {
    vec![work.object("entry"), work.object("unused"), work.object("plain")]
}

#[test]
fn opt_ref_drops_the_unreferenced_group_and_keeps_the_rest() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "optref") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let library = work.dir.join("anchors.lib");
    if !archive(&tools, &library, &[&work.object("anchor")]) {
        eprintln!("skipped: no archiver to make a .lib with");
        return;
    }
    let mut paths = inputs(&work);
    paths.push(library);
    let all: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    // Asked to discard: the unreferenced group goes, everything reachable or
    // forced stays, and the program still returns 42.
    let out = work.dir.join("ref.exe");
    link_ours_optioned(&work, &out, &["/OPT:REF"], &all);
    let bytes = std::fs::read(&out).expect("the image");
    assert!(holds_pattern(&bytes, PLAIN), "a section outside any group was dropped");
    assert!(!holds_pattern(&bytes, UNUSED), "the unreferenced group survived");
    assert!(holds_pattern(&bytes, ANCHOR), "a forced reference did not survive /OPT:REF");
    assert_eq!(run_image(&out), Some(42), "the surviving pieces were damaged");

    // Not asked: everything is there, as `lld-link` with `/OPT:NOREF` leaves it.
    let kept = work.dir.join("noref.exe");
    link_ours_optioned(&work, &kept, &["/OPT:NOREF"], &all);
    let kept = std::fs::read(&kept).expect("the image");
    for (name, pattern) in [("plain", PLAIN), ("unused", UNUSED), ("anchor", ANCHOR)] {
        assert!(holds_pattern(&kept, pattern), "/OPT:NOREF dropped {name}");
    }

    // The reference linker agrees about which of the three live and die.
    let reference = work.dir.join("lld-ref.exe");
    if link_reference_optioned(&tools, &work, &reference, &["/OPT:REF"], &all) {
        let theirs = std::fs::read(&reference).expect("lld's image");
        for (name, pattern) in [("plain", PLAIN), ("unused", UNUSED), ("anchor", ANCHOR)] {
            assert_eq!(
                holds_pattern(&theirs, pattern),
                holds_pattern(&bytes, pattern),
                "lld's /OPT:REF treats {name} differently"
            );
        }
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn a_forced_group_survives_even_though_nothing_calls_it() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "optref") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let library = work.dir.join("anchors2.lib");
    if !archive(&tools, &library, &[&work.object("anchor")]) {
        eprintln!("skipped: no archiver to make a .lib with");
        return;
    }
    let paths = [work.object("entry"), work.object("unused"), library];
    let all: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    // `entry.s` says nothing about `anchor`, so without the `/INCLUDE:` in its
    // own `.drectve` the member would never be pulled at all: this is the
    // directive-forced case, checked with an explicit command-line one too.
    let out = work.dir.join("forced.exe");
    link_ours_optioned(&work, &out, &["/OPT:REF", "/INCLUDE:anchor"], &all);
    let bytes = std::fs::read(&out).expect("the image");
    assert!(holds_pattern(&bytes, ANCHOR), "a command-line /INCLUDE: did not survive");
    assert!(!holds_pattern(&bytes, UNUSED), "the unreferenced group survived");
    assert_eq!(run_image(&out), Some(42), "the forced member and the live code did not both run");
}
