//! What an image declares about the subsystem it runs under, and about the
//! version of it it needs. `/SUBSYSTEM:<name>` and `/SUBSYSTEM:<name>,<version>`
//! and `/OSVERSION:<version>` are three ways to move those fields; the plain
//! names are agreed, and the version suffixes are where the linkers part.
//!
//! Pinned below (agreed by `lld-link`): `/SUBSYSTEM:CONSOLE` records subsystem
//! 3 and `/SUBSYSTEM:WINDOWS` records 2, both with operating system 6.0 and
//! subsystem version 6.0, and both run; a subsystem neither linker knows
//! (`EFI_DRIVER`, `BOGUS`) is refused with no image written; `/OSVERSION:` with
//! an empty argument fails the link and leaves no image.
//!
//! Verified fixed on 2026-11-29 and pinned in `postfix.rs`: the version suffix
//! `/SUBSYSTEM:CONSOLE,6.01` is taken and written into both the operating-system
//! and subsystem version fields, `/OSVERSION:<version>` into the operating-system
//! pair only, and `POSIX`, `NATIVE` and `EFI_APPLICATION` are subsystems 7, 1 and
//! 10. A declared 6.3 or higher is refused by naming the number, because neither
//! reference linker could start an image carrying one on this machine.
//! Verified fixed on 2026-12-05 and pinned in `postfix.rs`: an explicit
//! `/OSVERSION:` before `/SUBSYSTEM:<name>,<version>` keeps its own field.

mod common;

use common::{Tools, run, run_image, tools, work};
use std::path::Path;

const SUBSYSTEM_CONSOLE: u16 = 3;
const SUBSYSTEM_WINDOWS: u16 = 2;
const SUBSYSTEM_EFI_DRIVER: u16 = 12;

/// The subsystem code and the two version pairs.
#[derive(Debug, PartialEq, Eq)]
struct Declaration {
    subsystem: u16,
    operating_system: (u16, u16),
    subsystem_version: (u16, u16),
}

fn read_declaration(path: &Path) -> Declaration {
    let bytes = std::fs::read(path).expect("the image could not be read back");
    let at =
        usize::try_from(u32::from_le_bytes(bytes[0x3C..0x40].try_into().expect("the PE pointer")))
            .expect("the PE pointer is out of range");
    let opt = at + 24;
    let pair = |offset: usize| {
        (
            u16::from_le_bytes(
                bytes[opt + offset..opt + offset + 2]
                    .try_into()
                    .expect("the optional header is too short"),
            ),
            u16::from_le_bytes(
                bytes[opt + offset + 2..opt + offset + 4]
                    .try_into()
                    .expect("the optional header is too short"),
            ),
        )
    };
    Declaration {
        subsystem: u16::from_le_bytes(
            bytes[opt + 68..opt + 70].try_into().expect("the optional header is too short"),
        ),
        operating_system: pair(40),
        subsystem_version: pair(48),
    }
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

fn link(
    inputs: &common::Work,
    program: &Path,
    who: &str,
    stem: &str,
    extra: &[&str],
) -> (Option<i32>, std::path::PathBuf, String) {
    let exe = inputs.dir.join(format!("{stem}-{who}.exe"));
    let log = inputs.dir.join(format!("{stem}-{who}-log"));
    let mut args: Vec<String> =
        vec!["/MACHINE:X64".into(), "/ENTRY:entry".into(), "/NODEFAULTLIB".into(), "/FIXED".into()];
    for option in extra {
        args.push((*option).into());
    }
    args.push(format!("/OUT:{}", exe.to_string_lossy()));
    args.push(inputs.object("entry").to_string_lossy().into_owned());
    args.push(inputs.object("answer").to_string_lossy().into_owned());
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &owned, &log);
    (code, exe, message)
}

/// The two subsystems everybody uses are recorded with the codes the loader
/// reads, and both run.
#[test]
fn the_named_subsystems_are_recorded_as_the_references_record() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (name, code) in [("CONSOLE", SUBSYSTEM_CONSOLE), ("WINDOWS", SUBSYSTEM_WINDOWS)] {
        for (who, program) in mold_and_lld(&tools) {
            let (status, exe, message) =
                link(&work, &program, who, "subsys", &[&format!("/SUBSYSTEM:{name}")]);
            assert_eq!(status, Some(0), "{who} failed the link for {name}: {message}");
            assert_eq!(
                read_declaration(&exe),
                Declaration {
                    subsystem: code,
                    operating_system: (6, 0),
                    subsystem_version: (6, 0),
                },
                "{who} declared {name} differently"
            );
            assert_eq!(run_image(&exe), Some(42), "the {name} image does not run");
        }
    }
}

/// A subsystem that is not a subsystem is refused by name, by both linkers,
/// and nothing is written.
#[test]
fn a_subsystem_that_is_not_a_subsystem_is_refused() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    assert_eq!(SUBSYSTEM_EFI_DRIVER, 12, "the EFI driver code is documented");
    for name in ["EFI_DRIVER", "BOGUS", ""] {
        for (who, program) in mold_and_lld(&tools) {
            let (status, exe, message) =
                link(&work, &program, who, "badsubsys", &[&format!("/SUBSYSTEM:{name}")]);
            assert_ne!(status, Some(0), "{who} accepted the subsystem {name:?}");
            assert!(!exe.exists(), "{who} wrote an image after refusing {name:?}: {message}");
        }
    }
}

/// `/OSVERSION:` without a version does not silently keep the default.
#[test]
fn an_os_version_option_with_an_empty_argument_fails_the_link() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let (status, exe, message) =
            link(&work, &program, who, "osver", &["/SUBSYSTEM:CONSOLE", "/OSVERSION:"]);
        assert_ne!(status, Some(0), "{who} accepted `/OSVERSION:` with no argument");
        assert!(!exe.exists(), "{who} wrote an image after refusing: {message}");
    }
}
