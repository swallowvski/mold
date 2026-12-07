//! A `/DLL` asks for the base both references use, names its library after
//! itself when told no other name, and leaves no DLL behind when the library
//! cannot be written (`COFF-TEST coff-implib.sh` items 1-3). The reference
//! is `lld-link` on the same `impliblink` fixtures: `answer.s` exports
//! `answer` (which returns 42) from `dllentry`, and `consumer.s` jumps to
//! `answer` from `entry`.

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

/// One link, logged, as the harness spells it.
fn link(program: &Path, work: &common::Work, tag: &str, args: &[&str]) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{tag}.log"));
    run(program, args, &log)
}

/// A consumer image against one library, run for its exit code.
fn consumer_answers(work: &common::Work, lib: &Path, tag: &str) -> Option<i32> {
    let program = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let exe = work.dir.join(format!("{tag}.exe"));
    let args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        format!("/OUT:{}", exe.display()),
        work.object("consumer").to_string_lossy().into_owned(),
        lib.to_string_lossy().into_owned(),
    ];
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = link(&program, work, tag, &owned);
    assert_eq!(code, Some(0), "the consumer could not be linked: {message}");
    run_image(&exe)
}

#[test]
fn a_dll_asks_for_the_base_the_references_use() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "impliblink") else { return };
    let answer = work.object("answer");
    let obj = answer.to_string_lossy().into_owned();
    for (who, program) in mold_and_lld(&tools) {
        let dll = work.dir.join(format!("base-{who}.dll"));
        let out = format!("/OUT:{}", dll.display());
        let (code, message) = link(
            &program,
            &work,
            &format!("base-{who}"),
            &[
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/NODEFAULTLIB",
                "/DLL",
                "/ENTRY:dllentry",
                "/EXPORT:answer",
                &out,
                &obj,
            ],
        );
        assert_eq!(code, Some(0), "{who} refused the DLL link: {message}");
        // 0x180000000: what `lld-link` and MSVC answer, so an executable at
        // the conventional 0x140000000 and this DLL never overlap.
        assert_eq!(
            load(&dll).0.image_base,
            0x1_8000_0000,
            "{who}: the DLL did not ask for the reference base"
        );
    }
    // The executable default stays where it was.
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let exe = work.dir.join("base-exe.exe");
    let out = format!("/OUT:{}", exe.display());
    let (code, message) = link(
        &mold,
        &work,
        "base-exe",
        &[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:answer",
            "/NODEFAULTLIB",
            "/FIXED",
            &out,
            &obj,
        ],
    );
    assert_eq!(code, Some(0), "the executable link failed: {message}");
    assert_eq!(load(&exe).0.image_base, 0x1_4000_0000, "the executable base moved");
    assert_eq!(run_image(&exe), Some(42), "the executable does not run");
}

#[test]
fn a_fixed_dll_still_answers_its_consumer() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "impliblink") else { return };
    let answer = work.object("answer");
    let obj = answer.to_string_lossy().into_owned();
    // The harness's step 2: a /FIXED DLL. With the old shared base the
    // consumer died at load (0xC0000409); the answer base separates them.
    for (who, program) in mold_and_lld(&tools) {
        let dll = work.dir.join(format!("fx-{who}.dll"));
        let lib = work.dir.join(format!("fx-{who}.lib"));
        let (out, implib) =
            (format!("/OUT:{}", dll.display()), format!("/IMPLIB:{}", lib.display()));
        let (code, message) = link(
            &program,
            &work,
            &format!("fx-{who}"),
            &[
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/NODEFAULTLIB",
                "/FIXED",
                "/DLL",
                "/ENTRY:dllentry",
                "/EXPORT:answer",
                &implib,
                &out,
                &obj,
            ],
        );
        assert_eq!(code, Some(0), "{who} refused the fixed DLL link: {message}");
        assert_eq!(
            load(&dll).0.image_base,
            0x1_8000_0000,
            "{who}: the fixed DLL did not ask for the reference base"
        );
        assert_eq!(
            consumer_answers(&work, &lib, &format!("fx-app-{who}")),
            Some(42),
            "{who}: the consumer of the fixed DLL did not answer 42"
        );
    }
}

#[test]
fn a_dll_without_an_implib_option_names_the_library_after_itself() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "impliblink") else { return };
    let answer = work.object("answer");
    let obj = answer.to_string_lossy().into_owned();
    for (who, program) in mold_and_lld(&tools) {
        let dll = work.dir.join(format!("d-{who}.dll"));
        let out = format!("/OUT:{}", dll.display());
        let (code, message) = link(
            &program,
            &work,
            &format!("d-{who}"),
            &[
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/NODEFAULTLIB",
                "/DLL",
                "/ENTRY:dllentry",
                "/EXPORT:answer",
                &out,
                &obj,
            ],
        );
        assert_eq!(code, Some(0), "{who} refused the nameless-implib link: {message}");
        // The name MSBuild and CMake hand to the next target, next to the DLL.
        let lib = work.dir.join(format!("d-{who}.lib"));
        assert!(lib.exists(), "{who} wrote no {}", lib.display());
        assert_eq!(
            consumer_answers(&work, &lib, &format!("d-app-{who}")),
            Some(42),
            "{who}: the defaulted library did not answer a later link"
        );
    }
    // A DLL exporting nothing leaves the default unused (the references
    // disagree there, so this pins this linker's side: nothing is written).
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let dll = work.dir.join("quiet-mold.dll");
    let out = format!("/OUT:{}", dll.display());
    let (code, message) = link(
        &mold,
        &work,
        "quiet-mold",
        &[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/NODEFAULTLIB",
            "/DLL",
            "/ENTRY:dllentry",
            &out,
            &obj,
        ],
    );
    assert_eq!(code, Some(0), "the export-less DLL failed: {message}");
    assert!(!work.dir.join("quiet-mold.lib").exists(), "an export-less DLL wrote a library");
}

#[test]
fn a_library_that_cannot_be_written_leaves_no_dll() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "impliblink") else { return };
    let answer = work.object("answer");
    let obj = answer.to_string_lossy().into_owned();
    for (who, program) in mold_and_lld(&tools) {
        let dll = work.dir.join(format!("leftover-{who}.dll"));
        let _ = std::fs::remove_file(&dll);
        let out = format!("/OUT:{}", dll.display());
        let nowhere = work.dir.join("nope").join("x.lib");
        let implib = format!("/IMPLIB:{}", nowhere.display());
        let (code, message) = link(
            &program,
            &work,
            &format!("leftover-{who}"),
            &[
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/NODEFAULTLIB",
                "/DLL",
                "/ENTRY:dllentry",
                "/EXPORT:answer",
                &implib,
                &out,
                &obj,
            ],
        );
        assert_eq!(code, Some(1), "{who} accepted a library path it could not write");
        assert!(!dll.exists(), "{who} left a fresh DLL behind a failed library write");
        if who == "mold" {
            assert!(message.contains("cannot write"), "{who} did not say the reason: {message}");
        }
    }
}
