//! A common block is a request for room, not a definition: where another
//! input defines the name, the definition's size is all the image gives, and
//! a 64 KiB request beside a four-byte definition adds no page
//! (`COFF-TEST common-symbols.sh` C4d -- `lld-link` and MSVC agree, mold was
//! reserving the requested room and silently tolerating a reference the
//! reference linkers let run past the end). `coffcomm.rs` keeps the folding,
//! the priority, and the largest-wins rules; this file pins the one case it
//! left open, measured against `lld-link`.

mod common;

use common::{load, run, run_image, tools, work};
use std::path::{Path, PathBuf};

fn mold_and_lld(tools: &common::Tools) -> Vec<(&'static str, PathBuf)> {
    let mut cases = vec![("mold", PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        cases.push(("lld", lld));
    }
    cases
}

/// One link over the fixture's base options; returns the exit code and the
/// image's declared size.
fn link(
    program: &Path,
    work: &common::Work,
    tag: &str,
    names: &[&str],
) -> (Option<i32>, String, u32) {
    let log = work.dir.join(format!("{tag}.log"));
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        "/FIXED".into(),
        format!("/OUT:{}.exe", work.dir.join(tag).display()),
    ];
    let objects: Vec<PathBuf> = names.iter().map(|n| work.object(n)).collect();
    args.extend(objects.iter().map(|o| o.to_string_lossy().into_owned()));
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &owned, &log);
    let size = load(&work.dir.join(format!("{tag}.exe"))).0.size_of_image;
    (code, message, size)
}

#[test]
fn a_bigger_common_block_beside_a_definition_adds_no_room() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "coffcomm") else { return };
    let mut sizes: Vec<u32> = Vec::new();
    let mut runs: Vec<Option<i32>> = Vec::new();
    for (who, program) in mold_and_lld(&tools) {
        // The base: the definition answered by a same-size common block.
        let (code, message, base) =
            link(&program, &work, &format!("base-{who}"), &["entry", "wstrong", "rcomm"]);
        assert_eq!(code, Some(0), "{who}: the base failed: {message}");
        assert_eq!(run_image(&work.dir.join(format!("base-{who}.exe"))), Some(42));
        // C4d: the same definition with a 64 KiB request beside it. The
        // request asks for nothing -- the image stays the base's size.
        let (code, message, size) =
            link(&program, &work, &format!("big-{who}"), &["entry", "wstrong", "rcommbig"]);
        assert_eq!(code, Some(0), "{who}: the definition plus request failed: {message}");
        assert_eq!(size, base, "{who}: the 64 KiB request grew the image");
        // And the room is the definition's for the run too: the reference
        // beyond it leaves the image exactly as it does under the reference
        // linkers -- mold's once-generous image turned this crash into a
        // silent zero.
        runs.push(run_image(&work.dir.join(format!("big-{who}.exe"))));
        sizes.push(size);
    }
    assert_eq!(sizes[0], sizes[1], "the two linkers disagree on the image size");
    assert_eq!(runs[0], runs[1], "the two linkers disagree on the run");
    assert_eq!(runs[0], Some(-1073741819), "the out-of-room reference did not fail as lld's does");
}
