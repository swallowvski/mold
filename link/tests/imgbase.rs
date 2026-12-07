//! Where an image asks to be loaded. `/BASE:` is the option that says so, and
//! the module definition file has a statement of the same name; both are
//! measured here as far as this linker goes today.
//!
//! Pinned below: an executable linked without a base request gets the
//! conventional `0x140000000` (agreed with `lld-link`), and a module definition
//! statement written as `BASE <address>` -- two words -- is taken, changes
//! nothing, and still produces a runnable image (the way `link.exe` takes it,
//! and the way this linker does today).
//!
//! Verified fixed on 2026-11-29 and pinned in `postfix.rs`: `/BASE:<address>` is
//! honoured in hexadecimal, decimal and the `<address>,<size>` form whose second
//! value is ignored, and a `BASE=<address>` statement in a module definition file
//! is taken and changes nothing. Values that cannot load are refused by naming
//! them -- the `link.exe` side, since `lld-link` writes an image the OS cannot
//! start for `0x1000` and `0` and silently ignores an all-ones address.

mod common;

use common::{Tools, run, run_image, tools, work};
use std::path::Path;

/// `OptionalHeader.ImageBase`, the address the image asks for.
fn image_base(path: &Path) -> u64 {
    let bytes = std::fs::read(path).expect("the image could not be read back");
    let at =
        usize::try_from(u32::from_le_bytes(bytes[0x3C..0x40].try_into().expect("the PE pointer")))
            .expect("the PE pointer is out of range");
    let opt = at + 24;
    u64::from_le_bytes(
        bytes[opt + 24..opt + 32].try_into().expect("the optional header is too short"),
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

/// An executable that was never told where to go asks for the address every
/// Windows linker uses for executables.
#[test]
fn an_executable_gets_the_conventional_base_without_a_request() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let exe = work.dir.join(format!("conventional-{who}.exe"));
        let log = work.dir.join(format!("conventional-{who}-log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:entry".into(),
            "/NODEFAULTLIB".into(),
            "/FIXED".into(),
            format!("/OUT:{}", exe.to_string_lossy()),
            work.object("entry").to_string_lossy().into_owned(),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who} failed the link: {message}");
        assert_eq!(
            image_base(&exe),
            0x14000_0000,
            "{who} did not use the conventional executable base"
        );
        assert_eq!(run_image(&exe), Some(42), "the image does not run");
    }
}

/// A module definition statement written as two words is a statement this
/// linker knows: it is taken, no address changes, and the image still runs.
/// `link.exe` takes the statement the same way and warns that the platform
/// does not use it; `lld-link` refuses the keyword outright, so the reference
/// for this test is `link.exe` (measured).
#[test]
fn a_module_definition_statement_written_with_a_space_is_taken_and_changes_nothing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    let def = work.dir.join("space-form.def");
    std::fs::write(&def, "BASE 0x20000000\nEXPORTS\n").expect("the module definition file");

    let program = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let exe = work.dir.join("space-form.exe");
    let log = work.dir.join("space-form-log");
    let args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        "/FIXED".into(),
        format!("/DEF:{}", def.display()),
        format!("/OUT:{}", exe.display()),
        work.object("entry").to_string_lossy().into_owned(),
        work.object("answer").to_string_lossy().into_owned(),
    ];
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(&program, &owned, &log);
    assert_eq!(code, Some(0), "the statement was refused: {message}");
    assert_eq!(
        image_base(&exe),
        0x14000_0000,
        "a statement the platform does not use moved the base"
    );
    assert_eq!(run_image(&exe), Some(42), "the image does not run");
}
