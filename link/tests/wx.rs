//! `/WX`: warnings are errors. `lld-link` re-speaks the warning sentence
//! under `error:` and the link ends with exit 1; without the switch, and
//! again after `/WX:NO`, the same link succeeds and merely warns (measured
//! against `/INCREMENTAL` with `/OPT:REF`, 段階 WX-IMPL). The `/incremental`
//! warning is one both linkers speak with the same words, so this suite can
//! hold the two side by side.

mod common;

use common::{tools, work};
use std::path::Path;
use std::process::Command;

/// Link with our binary and return (exit code, stderr).
fn ours(dir: &Path, extra: &[&str], inputs: &[&Path]) -> (i32, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mold-link"));
    command.current_dir(dir).args([
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:entry",
        "/NODEFAULTLIB",
    ]);
    command.args(extra);
    command.args(inputs);
    let out = command.output().expect("mold-link runs");
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned())
}

/// The same, with `lld-link`, for the comparison the assertions quote.
fn theirs(tools: &common::Tools, dir: &Path, extra: &[&str], inputs: &[&Path]) -> (i32, String) {
    let lld = tools.lld_link.as_ref().expect("lld-link is present when the fixtures linked");
    let mut command = Command::new(lld);
    command.current_dir(dir).args([
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:entry",
        "/NODEFAULTLIB",
    ]);
    command.args(extra);
    command.args(inputs);
    let out = command.output().expect("lld-link runs");
    (out.status.code().unwrap_or(-1), String::from_utf8_lossy(&out.stderr).into_owned())
}

#[test]
fn wx_turns_a_warning_into_an_error() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the stage 1 fixtures could not be assembled");
        return;
    };
    let entry = work.object("entry");
    let answer = work.object("answer");
    let inputs: Vec<&Path> = vec![entry.as_path(), answer.as_path()];

    // The warning on its own: both linkers exit 0 and say it in words.
    let (exit, text) = ours(&work.dir, &["/INCREMENTAL", "/OPT:REF", "/OUT:wx0.exe"], &inputs);
    assert_eq!(exit, 0, "the plain warning must not fail the link:\n{text}");
    assert!(text.contains("mold-link: warning: ignoring '/incremental'"), "{text}");

    // `/WX`: the same sentence, `error:` where `warning:` stood, exit 1 --
    // the lld-measured shape (its prefix difference, our `fatal:`, follows
    // the house form).
    let (exit, text) =
        ours(&work.dir, &["/INCREMENTAL", "/OPT:REF", "/WX", "/OUT:wx1.exe"], &inputs);
    assert_eq!(exit, 1, "/WX must fail a link that warns:\n{text}");
    assert!(text.contains("error: ignoring '/incremental'"), "{text}");
    assert!(!text.contains("warning: ignoring"), "{text}");

    // `/WX:NO` releases it again.
    let (exit, text) =
        ours(&work.dir, &["/INCREMENTAL", "/OPT:REF", "/WX:NO", "/OUT:wx2.exe"], &inputs);
    assert_eq!(exit, 0, "/WX:NO must let the warning pass:\n{text}");
    assert!(text.contains("mold-link: warning: ignoring '/incremental'"), "{text}");

    // lld, for the record of what these assertions copy.
    let (exit, text) =
        theirs(&tools, &work.dir, &["/INCREMENTAL", "/OPT:REF", "/WX", "/OUT:wxr.exe"], &inputs);
    assert_eq!(exit, 1, "lld's /WX shape changed: {text}");
    assert!(text.contains("error: ignoring '/incremental'"), "{text}");
}

#[test]
fn a_quiet_link_is_unmoved_by_wx() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the stage 1 fixtures could not be assembled");
        return;
    };
    let entry = work.object("entry");
    let answer = work.object("answer");
    let inputs: Vec<&Path> = vec![entry.as_path(), answer.as_path()];
    let (exit, text) = ours(&work.dir, &["/FIXED", "/WX", "/OUT:wxq.exe"], &inputs);
    assert_eq!(exit, 0, "a link with no warning must survive /WX:\n{text}");
    // And the image still answers.
    let status = common::run_image(&work.dir.join("wxq.exe"));
    assert_eq!(status, Some(42));
}
