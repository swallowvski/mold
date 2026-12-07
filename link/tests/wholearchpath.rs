//! Path-qualified /WHOLEARCHIVE selects the named archive.
mod common;

use common::{archive, holds_pattern, options, run_image, tools, work};
use std::{fs, path::Path, process::Command};

const ONE: &[u8] = &[0xb8, 0xa1, 0xa1, 0xa1, 0xa1];
const TWO: &[u8] = &[0xb8, 0xa2, 0xa2, 0xa2, 0xa2];

fn link(work: &common::Work, whole: &str, libraries: &[&str]) -> Vec<u8> {
    let image = work.dir.join("mold.exe");
    let output = Command::new(env!("CARGO_BIN_EXE_mold-link"))
        .current_dir(&work.dir)
        .args(options(&image))
        .arg(format!("/WHOLEARCHIVE:{whole}"))
        .arg("anchor.obj")
        .args(libraries)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    if cfg!(windows) {
        assert_eq!(run_image(&image), Some(42));
    }
    fs::read(image).unwrap()
}

fn make_archive(tools: &common::Tools, work: &common::Work, path: &str, member: &str) {
    let path = work.dir.join(Path::new(path));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    assert!(archive(tools, &path, &[&work.object(member)]), "COFF archiver is required");
}

#[test]
fn whole_archive_matches_a_positional_path() {
    let tools = tools().expect("COFF clang is required");
    let work = work(&tools, "wholearch").expect("assemble archive fixtures");
    make_archive(&tools, &work, "sub/extra.lib", "one");
    let bytes = link(&work, "sub/extra.lib", &["sub/extra.lib"]);
    assert!(holds_pattern(&bytes, ONE), "the unreferenced member was dropped");
}

#[test]
fn whole_archive_distinguishes_paths_with_the_same_basename() {
    let tools = tools().expect("COFF clang is required");
    let work = work(&tools, "wholearch").expect("assemble archive fixtures");
    make_archive(&tools, &work, "a/same.lib", "one");
    make_archive(&tools, &work, "b/same.lib", "two");
    let bytes = link(&work, "b/same.lib", &["a/same.lib", "b/same.lib"]);
    assert!(!holds_pattern(&bytes, ONE), "the other archive was included");
    assert!(holds_pattern(&bytes, TWO), "the named archive was dropped");
}
