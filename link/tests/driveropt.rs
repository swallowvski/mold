//! `/DRIVER` and the option-shaped things around it. The reference linkers
//! mention this option whenever `/ALIGN` is used without it (`lld-link`:
//! `/align specified without /driver`; `link.exe`: `LNK4108`), so the option
//! belongs to the same surface as the alignment one.
//!
//! Pinned below (agreed by `lld-link`): a `/DRIVER:` that carries no argument
//! fails the link and leaves no image, and an executable linked without
//! `/FIXED` -- the control for the driver-option measurements -- advertises
//! dynamic base and runs.
//!
//! Verified fixed on 2026-11-29 and pinned in `postfix.rs`: bare `/DRIVER` is
//! taken and produces a runnable image, alone and together with `/ALIGN:`. The
//! references still disagree about what it does -- `lld-link` changes no header
//! bit and only stops warning, `link.exe` advertises dynamic base, drops
//! `TERMINAL_SERVER_AWARE` and ignores `/FIXED` -- so no header outcome is
//! pinned, and none is demanded. Verified fixed on 2026-12-05 and pinned in
//! `postfix.rs`: `/DRIVER:UPONLY` (case-insensitively) is taken and runs,
//! sets `IMAGE_FILE_UP_SYSTEM_ONLY` (`0x4000`) in the PE file header while
//! plain links and bare `/DRIVER` leave it clear, and unknown sub-values remain
//! refused. Also verified fixed on 2026-12-05 and pinned in `postfix.rs`:
//! `/DRIVER:WDM`, comma-combined (`UPONLY,WDM` / `WDM,UPONLY`), and repeated
//! `/DRIVER` sub-values under `/SUBSYSTEM:NATIVE` are taken, set
//! `IMAGE_DLLCHARACTERISTICS_WDM_DRIVER` (`0x2000`) alongside `0x4000` when
//! `UPONLY` is present, and reject invalid comma forms with no image written.

mod common;

use common::{Tools, run, run_image, tools, work};
use std::path::Path;

/// `IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE`.
const DYNAMIC_BASE: u16 = 0x0040;

fn dll_characteristics(path: &Path) -> u16 {
    let bytes = std::fs::read(path).expect("the image could not be read back");
    let at =
        usize::try_from(u32::from_le_bytes(bytes[0x3C..0x40].try_into().expect("the PE pointer")))
            .expect("the PE pointer is out of range");
    u16::from_le_bytes(
        bytes[at + 24 + 70..at + 24 + 72].try_into().expect("the optional header is too short"),
    )
}

fn mold_and_lld(tools: &Tools) -> Vec<(&'static str, std::path::PathBuf)> {
    let mut out = vec![("mold", std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        out.push(("lld-link", lld));
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
    out
}

fn base_args(work: &common::Work, exe: &Path, fixed: bool) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
    ];
    if fixed {
        args.push("/FIXED".into());
    }
    args.push(format!("/OUT:{}", exe.to_string_lossy()));
    args.push(work.object("entry").to_string_lossy().into_owned());
    args.push(work.object("answer").to_string_lossy().into_owned());
    args
}

/// A `/DRIVER:` whose argument slot is empty is not a statement about the
/// image, and no linker accepts it silently.
#[test]
fn a_driver_option_with_an_empty_argument_fails_the_link() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let exe = work.dir.join(format!("drv-empty-{who}.exe"));
        let log = work.dir.join(format!("drv-empty-{who}-log"));
        let mut args = base_args(&work, &exe, true);
        args.insert(args.len() - 3, "/DRIVER:".into());
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_ne!(code, Some(0), "{who} accepted `/DRIVER:` with no argument");
        assert!(!exe.exists(), "{who} wrote an image after refusing: {message}");
    }
}

/// The control for the driver-option measurements: an executable that was not
/// told to sit at a fixed address advertises that it may move, and runs.
#[test]
fn an_executable_without_the_fixed_option_still_runs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let exe = work.dir.join(format!("relocatable-{who}.exe"));
        let log = work.dir.join(format!("relocatable-{who}-log"));
        let args = base_args(&work, &exe, false);
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who} failed the link: {message}");
        let characteristics = dll_characteristics(&exe);
        assert_ne!(
            characteristics & DYNAMIC_BASE,
            0,
            "a relocatable image does not advertise dynamic base: {characteristics:#06x}"
        );
        assert_eq!(run_image(&exe), Some(42), "the relocatable image does not run");
    }
}
