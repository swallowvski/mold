//! `/LATEST` — the option `coff-options-latest.sh` found refused in every
//! shape. The current `link.exe` warns that it is invalid and links the
//! unchanged, runnable image (`LNK4044`), so the bare form and every
//! sub-value are accepted here and dropped -- the version declarations keep
//! the plain link's values, which already match `lld-link`, and the refusal
//! stays only for the colon that says nothing. `latestopt.rs` keeps the
//! version baseline and the empty-sub-value refusal; this file pins the
//! acceptance.

mod common;

use common::{run, run_image, tools, work};
use std::path::{Path, PathBuf};

/// The four version declarations, as "maj.min" quadruple text. The linker
/// pair is one byte each at +2/+3 of the optional header; the other three
/// pairs are 16-bit at +40, +44, +48.
fn declared(path: &Path) -> String {
    let bytes = std::fs::read(path).expect("image");
    let lf = u32::from_le_bytes(bytes[0x3C..0x40].try_into().unwrap()) as usize + 24;
    let word = |off: usize| u16::from_le_bytes(bytes[lf + off..lf + off + 2].try_into().unwrap());
    format!(
        "{}.{}.{}.{}.{}.{}.{}.{}",
        bytes[lf + 2],
        bytes[lf + 3],
        word(40),
        word(42),
        word(44),
        word(46),
        word(48),
        word(50)
    )
}

/// One EXE link over the fixture's base options plus whatever the case adds.
fn link_exe(
    program: &Path,
    work: &common::Work,
    tag: &str,
    extra: &[&str],
    subsystem: &str,
) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{tag}.log"));
    let args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        subsystem.to_owned(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        "/FIXED".into(),
        format!("/OUT:{}.exe", work.dir.join(tag).display()),
        work.object("entry").to_string_lossy().into_owned(),
        work.object("answer").to_string_lossy().into_owned(),
    ]
    .into_iter()
    .chain(extra.iter().map(|s| (*s).to_owned()))
    .collect();
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(program, &owned, &log)
}

#[test]
fn the_latest_option_vanishes_without_touching_the_versions() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    // The control: what the plain link declares.
    let (code, message) = link_exe(&mold, &work, "plain", &[], "/SUBSYSTEM:CONSOLE");
    assert_eq!(code, Some(0), "the plain link failed: {message}");
    let baseline = declared(&work.dir.join("plain.exe"));
    assert_eq!(run_image(&work.dir.join("plain.exe")), Some(42));
    // Bare, the YES/NO words, a repeat, and the WINDOWS subsystem: all
    // accepted, the declared versions and the run unchanged (MSVC's warned
    // and did the same; we keep silent).
    for (tag, extra, subsystem) in [
        ("latest", vec!["/LATEST"], "/SUBSYSTEM:CONSOLE"),
        ("yes", vec!["/LATEST:YES"], "/SUBSYSTEM:CONSOLE"),
        ("no", vec!["/LATEST:NO"], "/SUBSYSTEM:CONSOLE"),
        ("twice", vec!["/LATEST", "/LATEST"], "/SUBSYSTEM:CONSOLE"),
        ("win", vec!["/LATEST"], "/SUBSYSTEM:WINDOWS"),
    ] {
        let (code, message) = link_exe(&mold, &work, tag, &extra, subsystem);
        assert_eq!(code, Some(0), "{tag} was refused: {message}");
        let image = work.dir.join(format!("{tag}.exe"));
        assert_eq!(declared(&image), baseline, "{tag} moved the versions");
        assert_eq!(run_image(&image), Some(42), "{tag} left an unrunnable image");
    }
    // The one refused shape: the colon that says nothing.
    let (code, message) = link_exe(&mold, &work, "empty", &["/LATEST:"], "/SUBSYSTEM:CONSOLE");
    assert_eq!(code, Some(1), "the empty spelling was accepted");
    assert!(message.contains("/LATEST:"), "the spelling was not named: {message}");
    assert!(!work.dir.join("empty.exe").exists(), "an image was written after all");
}

#[test]
fn a_latest_dll_answers_the_consumer_built_against_it() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "impliblink") else { return };
    let Some(lld) = tools.lld_link.clone() else { return };
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let log = work.dir.join("dll.log");
    let args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/NODEFAULTLIB".into(),
        "/ENTRY:dllentry".into(),
        "/DLL".into(),
        "/EXPORT:answer".into(),
        "/LATEST".into(),
        format!("/IMPLIB:{}.lib", work.dir.join("dll").display()),
        format!("/OUT:{}.dll", work.dir.join("dll").display()),
        work.object("answer").to_string_lossy().into_owned(),
    ];
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(&mold, &owned, &log);
    assert_eq!(code, Some(0), "the /LATEST DLL failed: {message}");
    let exe = work.dir.join("dll-use.exe");
    let use_log = work.dir.join("dll-use.log");
    let cargs: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        format!("/OUT:{}", exe.display()),
        work.object("consumer").to_string_lossy().into_owned(),
        work.dir.join("dll.lib").to_string_lossy().into_owned(),
    ];
    let consumer: Vec<&str> = cargs.iter().map(String::as_str).collect();
    let (code, message) = run(&lld, &consumer, &use_log);
    assert_eq!(code, Some(0), "the consumer did not link: {message}");
    assert_eq!(run_image(&exe), Some(42), "the consumer did not run");
    // The DLL keeps the plain DLL's declared versions too.
    let plain = work.dir.join("dll-plain.dll");
    let plain_log = work.dir.join("dll-plain.log");
    let pargs: Vec<String> = args
        .iter()
        .filter(|a| !a.contains("/LATEST") && !a.contains("/IMPLIB") && !a.contains("/OUT"))
        .cloned()
        .chain([
            format!("/IMPLIB:{}.lib", work.dir.join("dll-plain").display()),
            format!("/OUT:{}", plain.display()),
        ])
        .collect();
    let powned: Vec<&str> = pargs.iter().map(String::as_str).collect();
    let (code, message) = run(&mold, &powned, &plain_log);
    assert_eq!(code, Some(0), "the plain DLL failed: {message}");
    assert_eq!(declared(&plain), declared(&work.dir.join("dll.dll")), "the DLL versions moved");
}
