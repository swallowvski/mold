//! Stage 2's library-clash check: which library answers a name, and what a
//! genuine clash looks like. `lld-link` is the reference for both, because
//! the difference is the one that decides whether a link with several `.lib`
//! files works at all.

mod common;

use std::fs;

use common::*;

/// A library handed over as an input must not be opened a second time because a
/// directive asks for the same name: reading one file twice makes every symbol
/// in it clash with itself. Measured with an explicit `libcmt.lib` plus the CRT's
/// own `/DEFAULTLIB:libcmt`, where our report named the *same member* on both
/// sides of “is defined by both” (段階2).
#[test]
fn a_library_given_out_loud_is_not_searched_again() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let lib = work.dir.join("answer.lib");
    assert!(archive(&tools, &lib, &[&work.object("answer")]), "answer.lib failed");
    let out = work.dir.join("once.exe");
    let libpath = format!("/LIBPATH:{}", work.dir.display());
    link_ours_optioned(
        &work,
        &out,
        &["/ENTRY:entry", libpath.as_str(), "/DEFAULTLIB:answer.lib"],
        &[&work.object("entry"), &lib],
    );
    assert_eq!(run_image(&out), Some(42), "the image stopped running");
}
const THREE_BODY: &[u8] = &[0xb8, 0x03, 0x00, 0x00, 0x00, 0xc3];
const ONLY_THREE: &[u8] = &[0x48, 0xb8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0xc3];

#[test]
fn the_first_library_that_answers_a_name_is_the_one_asked() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "duplicate") else {
        eprintln!("skipped: the duplicate fixtures could not be assembled");
        return;
    };

    // `first.lib` and `third.lib` both answer `needed_one`. The question stops
    // at the first, so `third.lib`'s member never joins -- and neither does
    // anything else it holds.
    let first = work.dir.join("first.lib");
    let third = work.dir.join("third.lib");
    assert!(archive(&tools, &first, &[&work.object("one")]), "first.lib failed");
    assert!(archive(&tools, &third, &[&work.object("three")]), "third.lib failed");

    let out = work.dir.join("answered.exe");
    link_ours(&work, &out, &[&work.object("first_entry"), &first, &third]);
    assert_eq!(run_image(&out), Some(42), "the program that should link does not");

    let image = fs::read(&out).expect("read the image");
    assert!(
        !holds_pattern(&image, THREE_BODY),
        "the second library's copy of the answered name was linked in"
    );
    assert!(
        !holds_pattern(&image, ONLY_THREE),
        "a member was taken from a library that had already been asked"
    );
}

#[test]
fn a_name_two_libraries_each_define_once_is_a_clash_for_both_linkers() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "duplicate") else {
        eprintln!("skipped: the duplicate fixtures could not be assembled");
        return;
    };

    // This is not the case above: `needed_one` and `needed_two` are each
    // asked of one library only, so both members join, and both of them
    // define `shared_dup` as ordinary code. No linker can choose between two
    // different bodies, and neither pretends to.
    let first = work.dir.join("first2.lib");
    let second = work.dir.join("second2.lib");
    assert!(archive(&tools, &first, &[&work.object("one")]), "first2.lib failed");
    assert!(archive(&tools, &second, &[&work.object("two")]), "second2.lib failed");

    let out = work.dir.join("clash.exe");
    let ours = link_ours_failing(&work, &out, &[&work.object("entry"), &first, &second]);
    assert!(ours.contains("shared_dup"), "our message was: {ours}");
    assert!(!out.exists(), "a failed link left an output file behind");

    if tools.lld_link.is_some() {
        let reference = work.dir.join("clash-ref.exe");
        let theirs = link_reference_failing(
            &tools,
            &work,
            &reference,
            &[&work.object("entry"), &first, &second],
        );
        assert!(theirs.contains("duplicate symbol"), "lld's message was: {theirs}");
        assert!(theirs.contains("shared_dup"), "lld's message was: {theirs}");
    } else {
        eprintln!("skipped part of the test: no lld-link found (set MOLD_COFF_LLD_LINK)");
    }
}
