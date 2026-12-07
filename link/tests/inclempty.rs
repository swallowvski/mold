//! A `/INCLUDE:` that says no name stops the link (`COFF-TEST
//! undefined.sh`): `link.exe` refuses it with LNK1146 and no image, and
//! `lld-link` crashes on it, so the reference here is MSVC and this
//! linker's own refusal of the value-less `/ENTRY:`/`/SUBSYSTEM:`/`/MACHINE:`
//! (`option-without-argument.sh`). The `inclchain` fixtures answer:
//! `anchor.s` links and runs (42) on its own, so a refusal is the option's
//! doing alone. `inclchain.rs` keeps the nine agreed conditions; this file
//! keeps the empty-value one the report left unfixed.

mod common;

use common::{run, tools, work};
use std::path::Path;

/// One mold link, logged.
fn link(work: &common::Work, program: &Path, tag: &str, extra: &[&str]) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{tag}.log"));
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/FIXED".into(),
    ];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args.push(format!("/OUT:{}", work.dir.join(format!("{tag}.exe")).display()));
    args.push(work.object("anchor").to_string_lossy().into_owned());
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(program, &owned, &log)
}

#[test]
fn an_include_that_says_no_name_fails_and_writes_no_image() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "inclchain") else { return };
    let mold = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    // The same inputs link without the option (the fixtures' own agreement);
    // with the nameless `/INCLUDE:` the link stops naming the option.
    for (tag, extra) in [("empty", ["/INCLUDE:"]), ("quoted", ["/INCLUDE:\"\""])] {
        let (code, message) = link(&work, mold, tag, &extra);
        assert_eq!(code, Some(1), "{tag}: the nameless `/INCLUDE:` was accepted");
        assert!(
            message.contains("/INCLUDE:"),
            "{tag}: the refusal did not name the option: {message}"
        );
        assert!(
            !work.dir.join(format!("{tag}.exe")).exists(),
            "{tag}: an image was written after all"
        );
    }
    // The refusal comes before any input work: a second, named `/INCLUDE:`
    // in the same command line does not hide it.
    let (code, message) = link(&work, mold, "both", &["/INCLUDE:wanted", "/INCLUDE:"]);
    assert_eq!(code, Some(1), "a later nameless `/INCLUDE:` was accepted");
    assert!(message.contains("/INCLUDE:"), "{message}");
    assert!(!work.dir.join("both.exe").exists(), "an image was written after all");
}
