//! `/WHOLEARCHIVE` takes every member of the library it names, whether or
//! not anything asks (`COFF-TEST whole-archive.sh` 1-8). `wholearch.rs`
//! keeps the two un-instructed conditions; this file keeps the instructed
//! ones as measured against `lld-link`: the named library is found with and
//! without being written as an input, searched under `/LIBPATH:`, and read
//! from a response file; a missing name fails naming it; two wholes holding
//! one name clash naming both; half a whole takes one member only; and the
//! colon that says no name is refused (policy 8 follows `link.exe`'s LNK1146
//! -- `lld-link` reads it as a no-op, so that one case is mold's side only).

mod common;

use common::{archive, holds_pattern, run, run_image, tools, work};
use std::path::{Path, PathBuf};

// Each member's own `movl $imm32, %eax` -- the bytes that say the member is
// in the image (the fixture's own signature, as the report counted them).
const ONE: &[u8] = &[0xb8, 0xa1, 0xa1, 0xa1, 0xa1];
const TWO: &[u8] = &[0xb8, 0xa2, 0xa2, 0xa2, 0xa2];
const THREE: &[u8] = &[0xb8, 0xa3, 0xa3, 0xa3, 0xa3];
const SHARED1: &[u8] = &[0xb8, 0xb1, 0xb1, 0xb1, 0xb1];
const SHARED2: &[u8] = &[0xb8, 0xb2, 0xb2, 0xb2, 0xb2];

fn mold_and_lld(tools: &common::Tools) -> Vec<(&'static str, PathBuf)> {
    let mut cases = vec![("mold", PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        cases.push(("lld", lld));
    }
    cases
}

/// The five archives the report builds: `w1=one+two`, `w2=three`,
/// `d1=shared1`, `d2=shared2`, and `libs\subw=one+two` for the search alone.
fn libraries(tools: &common::Tools, work: &common::Work) -> bool {
    let (one, two) = (work.object("one"), work.object("two"));
    let (three, s1, s2) = (work.object("three"), work.object("shared1"), work.object("shared2"));
    let sub = work.dir.join("libs");
    if std::fs::create_dir_all(&sub).is_err() && !sub.is_dir() {
        return false;
    }
    archive(tools, &work.dir.join("w1.lib"), &[&one, &two])
        && archive(tools, &work.dir.join("w2.lib"), &[&three])
        && archive(tools, &work.dir.join("d1.lib"), &[&s1])
        && archive(tools, &work.dir.join("d2.lib"), &[&s2])
        && archive(tools, &sub.join("subw.lib"), &[&one, &two])
}

/// One link over the fixture's base options, logged.
fn link(
    program: &Path,
    work: &common::Work,
    tag: &str,
    extra: &[&str],
    inputs: &[&str],
) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{tag}.log"));
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        "/FIXED".into(),
        format!("/LIBPATH:{}", work.dir.display()),
        format!("/LIBPATH:{}", work.dir.join("libs").display()),
    ];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args.push(format!("/OUT:{}.exe", work.dir.join(tag).display()));
    args.extend(inputs.iter().map(|s| (*s).to_owned()));
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(program, &owned, &log)
}

fn image(work: &common::Work, tag: &str) -> Vec<u8> {
    std::fs::read(work.dir.join(format!("{tag}.exe"))).expect("the linker wrote its output")
}

#[test]
fn a_whole_library_is_found_and_every_member_joins() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "wholearch") else { return };
    let anchor = work.object("anchor").to_string_lossy().into_owned();
    if !libraries(&tools, &work) {
        eprintln!("skipped: no archiver found (set MOLD_COFF_LLVM_AR to llvm-ar)");
        return;
    }
    for (who, program) in mold_and_lld(&tools) {
        // Condition 1: named without being written as an input; the other
        // library on the line stays searched, not whole.
        let (code, message) = link(
            &program,
            &work,
            &format!("named-{who}"),
            &["/WHOLEARCHIVE:w1.lib"],
            &[&anchor, "w2.lib"],
        );
        assert_eq!(code, Some(0), "{who}: named-but-unsaid failed: {message}");
        let bytes = image(&work, &format!("named-{who}"));
        assert!(
            holds_pattern(&bytes, ONE) && holds_pattern(&bytes, TWO),
            "{who}: w1 members missing"
        );
        assert!(!holds_pattern(&bytes, THREE), "{who}: w2 joined without being asked");
        assert_eq!(run_image(&work.dir.join(format!("named-{who}.exe"))), Some(42));
        // Condition 2: written and named at once takes no member twice --
        // a second `one.obj` would clash on `first_one` and fail the link.
        let (code, message) = link(
            &program,
            &work,
            &format!("both-{who}"),
            &["/WHOLEARCHIVE:w1.lib"],
            &[&anchor, "w1.lib"],
        );
        assert_eq!(code, Some(0), "{who}: the double spelling failed: {message}");
        // Condition 3: bare `/WHOLEARCHIVE` makes every command-line library
        // whole.
        let (code, message) = link(
            &program,
            &work,
            &format!("bare-{who}"),
            &["/WHOLEARCHIVE"],
            &[&anchor, "w1.lib", "w2.lib"],
        );
        assert_eq!(code, Some(0), "{who}: the bare form failed: {message}");
        let bytes = image(&work, &format!("bare-{who}"));
        assert!(
            holds_pattern(&bytes, ONE)
                && holds_pattern(&bytes, TWO)
                && holds_pattern(&bytes, THREE),
            "{who}: the bare form left a library out"
        );
        // Condition 4: `/LIBPATH:` answers a whole library the command line
        // never wrote.
        let (code, message) = link(
            &program,
            &work,
            &format!("libpath-{who}"),
            &["/WHOLEARCHIVE:subw.lib"],
            &[&anchor],
        );
        assert_eq!(code, Some(0), "{who}: the searched form failed: {message}");
        let bytes = image(&work, &format!("libpath-{who}"));
        assert!(
            holds_pattern(&bytes, ONE) && holds_pattern(&bytes, TWO),
            "{who}: subw members missing"
        );
    }
}

#[test]
fn a_response_file_carries_the_directive_like_any_option() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "wholearch") else { return };
    let anchor = work.object("anchor").to_string_lossy().into_owned();
    if !libraries(&tools, &work) {
        eprintln!("skipped: no archiver found (set MOLD_COFF_LLVM_AR to llvm-ar)");
        return;
    }
    let rsp = work.dir.join("whole.rsp");
    std::fs::write(&rsp, "/WHOLEARCHIVE:w1.lib").expect("the response file");
    let at = format!("@{}", rsp.display());
    for (who, program) in mold_and_lld(&tools) {
        let (code, message) =
            link(&program, &work, &format!("rsp-{who}"), &[&at], &[&anchor, "w2.lib"]);
        assert_eq!(code, Some(0), "{who}: the response file failed: {message}");
        let bytes = image(&work, &format!("rsp-{who}"));
        assert!(
            holds_pattern(&bytes, ONE) && holds_pattern(&bytes, TWO),
            "{who}: rsp members missing"
        );
    }
}

#[test]
fn a_missing_whole_library_is_named_and_leaves_no_image() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "wholearch") else { return };
    let anchor = work.object("anchor").to_string_lossy().into_owned();
    for (who, program) in mold_and_lld(&tools) {
        let (code, message) = link(
            &program,
            &work,
            &format!("missing-{who}"),
            &["/WHOLEARCHIVE:no-such.lib"],
            &[&anchor],
        );
        assert_eq!(code, Some(1), "{who}: a library nobody holds was accepted");
        assert!(message.contains("no-such.lib"), "{who}: the name was not spoken: {message}");
        assert!(!work.dir.join(format!("missing-{who}.exe")).exists(), "{who} wrote an image");
    }
}

#[test]
fn two_wholes_holding_one_name_clash_naming_both() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "wholearch") else { return };
    let anchor = work.object("anchor").to_string_lossy().into_owned();
    if !libraries(&tools, &work) {
        eprintln!("skipped: no archiver found (set MOLD_COFF_LLVM_AR to llvm-ar)");
        return;
    }
    for (who, program) in mold_and_lld(&tools) {
        let (code, message) = link(
            &program,
            &work,
            &format!("clash-{who}"),
            &["/WHOLEARCHIVE:d1.lib", "/WHOLEARCHIVE:d2.lib"],
            &[&anchor],
        );
        assert_eq!(code, Some(1), "{who}: the clash was accepted");
        assert!(message.contains("shared_name"), "{who}: the name was not spoken: {message}");
        assert!(
            message.contains("d1.lib") && message.contains("shared1"),
            "{who}: d1 was not named: {message}"
        );
        assert!(
            message.contains("d2.lib") && message.contains("shared2"),
            "{who}: d2 was not named: {message}"
        );
        assert!(!work.dir.join(format!("clash-{who}.exe")).exists(), "{who} wrote an image");
    }
    // Condition 6 second half: one whole, the other left searched -- the
    // searched library is never asked, so nothing clashes and only the
    // whole member answers.
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let (code, message) =
        link(&mold, &work, "half-mold", &["/WHOLEARCHIVE:d1.lib"], &[&anchor, "d2.lib"]);
    assert_eq!(code, Some(0), "the half case failed: {message}");
    let bytes = image(&work, "half-mold");
    assert!(holds_pattern(&bytes, SHARED1), "the whole member is missing");
    assert!(!holds_pattern(&bytes, SHARED2), "the searched member joined unasked");
    assert_eq!(run_image(&work.dir.join("half-mold.exe")), Some(42));
}

#[test]
fn the_colon_that_says_no_name_is_refused() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "wholearch") else { return };
    let anchor = work.object("anchor").to_string_lossy().into_owned();
    // Policy 8: MSVC's LNK1146 is the side to follow -- a silent no-op loses
    // the forced members exactly like the empty `/INCLUDE:` did
    // (`undefined.sh`). `lld-link` reads it as nothing and links; that
    // divergence is disclosed rather than copied.
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let (code, message) = link(&mold, &work, "empty", &["/WHOLEARCHIVE:"], &[&anchor]);
    assert_eq!(code, Some(1), "the nameless `/WHOLEARCHIVE:` was accepted");
    assert!(message.contains("/WHOLEARCHIVE:"), "the refusal did not name the option: {message}");
    assert!(!work.dir.join("empty.exe").exists(), "an image was written after all");
}
