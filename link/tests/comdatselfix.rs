//! The two COMDAT selection conditions `comdat-odr.sh` found ignored:
//! `same_contents` (4, `pick exact match`) counts copies as duplicates only
//! when their bodies are the same bytes, and `largest` (6, `pick largest`)
//! hands the group to the longest copy however the command line ordered them
//! (`lld-link` and MSVC agree on both). `comdatsel.rs` keeps the cases whose
//! survivor it refuses to pin; this file pins the two it left open for the
//! fix, measured against `lld-link`.

mod common;

use common::{run, run_image, tools, work};
use std::path::{Path, PathBuf};

// `movl $42, %eax` and `movl $43, %eax` -- the bodies the fixture's copies
// carry, counted in the image as the report counted them.
const BODY42: &[u8] = &[0xb8, 0x2a, 0x00, 0x00, 0x00];
const BODY43: &[u8] = &[0xb8, 0x2b, 0x00, 0x00, 0x00];

fn count(bytes: &[u8], pattern: &[u8]) -> usize {
    bytes.windows(pattern.len()).filter(|window| *window == pattern).count()
}

fn mold_and_lld(tools: &common::Tools) -> Vec<(&'static str, PathBuf)> {
    let mut cases = vec![("mold", PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        cases.push(("lld", lld));
    }
    cases
}

/// One link over the fixture's base options. The objects are absolute paths
/// the work directory assembled from the `comdatsel` fixtures.
fn link(program: &Path, work: &common::Work, tag: &str, names: &[&str]) -> (Option<i32>, String) {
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
    run(program, &owned, &log)
}

#[test]
fn copies_that_only_claim_the_same_contents_are_refused() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "comdatsel") else { return };
    for (who, program) in mold_and_lld(&tools) {
        // (a): the two `pick exact match` copies differ (42 against 43), so
        // nothing is prevailing and the link fails naming both inputs --
        // folding them silently would ship an image that runs a body one
        // translation unit never saw.
        let (code, message) = link(&program, &work, "exact", &["entry", "sc_a42", "sc_b43"]);
        assert_eq!(code, Some(1), "{who}: differing same_contents copies folded");
        assert!(message.contains("shared"), "{who}: the group name was not spoken: {message}");
        assert!(
            message.contains("sc_a42") && message.contains("sc_b43"),
            "{who}: both inputs were not named: {message}"
        );
        assert!(!work.dir.join("exact.exe").exists(), "{who} wrote an image");
        if who == "mold" {
            // The refusal says why: the contents, not the size.
            assert!(
                message.contains("SAME_CONTENTS") && message.contains("contents"),
                "the diagnosis did not say what differed: {message}"
            );
        }
    }
}

#[test]
fn the_largest_copy_wins_whichever_order_the_inputs_come_in() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "comdatsel") else { return };
    for (who, program) in mold_and_lld(&tools) {
        // (b): `pick largest` keeps the longest body. `lld-link` and MSVC
        // both run 43; a first-come choice runs 42 on the small-first order.
        for (tag, order) in [
            ("large_last", ["entry", "lg_small42", "lg_big43"]),
            ("large_first", ["entry", "lg_big43", "lg_small42"]),
        ] {
            let (code, message) = link(&program, &work, tag, &order);
            assert_eq!(code, Some(0), "{who}: {tag} failed: {message}");
            let bytes =
                std::fs::read(work.dir.join(format!("{tag}.exe"))).expect("the linker wrote it");
            assert_eq!(count(&bytes, BODY43), 1, "{who}: {tag} kept no large body");
            assert_eq!(count(&bytes, BODY42), 0, "{who}: {tag} kept the small body too");
            assert_eq!(run_image(&work.dir.join(format!("{tag}.exe"))), Some(43));
        }
    }
}
