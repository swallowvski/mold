//! The version fields an image declares, and the option that was meant to
//! raise them. `/LATEST` is what a build command line says when it wants the
//! image to declare the newest operating system; `link.exe` today answers that
//! request by warning that the option is obsolete and ignoring it, while
//! `lld-link` does not know the name.
//!
//! Pinned below (agreed by `lld-link`, and for the operating-system and
//! subsystem pair by `link.exe` too): an image declares linker 14.0, operating
//! system 6.0, image 0.0 and subsystem 6.0, and runs; a `/LATEST:` with no
//! argument fails the link and leaves no image.
//!
//! Verified fixed on 2026-11-29 and pinned in `postfix.rs`: bare `/LATEST` and
//! `/LATEST:<anything>` are taken, change no version field, and link an image
//! that runs, while the value-less `/LATEST:` above stays refused. The version
//! suffix `/SUBSYSTEM:CONSOLE,<version>` is honoured as well -- see
//! `subsysver.rs` -- with a declared 6.3 or higher refused, because neither
//! reference could start an image carrying one (measured `0xC000007B`).

mod common;

use common::{Tools, run, run_image, tools, work};
use std::path::Path;

/// The eight version bytes, as declared.
#[derive(Debug, PartialEq, Eq)]
struct Versions {
    linker: (u16, u16),
    operating_system: (u16, u16),
    image: (u16, u16),
    subsystem: (u16, u16),
}

fn read_versions(path: &Path) -> Versions {
    let bytes = std::fs::read(path).expect("the image could not be read back");
    let at =
        usize::try_from(u32::from_le_bytes(bytes[0x3C..0x40].try_into().expect("the PE pointer")))
            .expect("the PE pointer is out of range");
    let opt = at + 24;
    // `MajorLinkerVersion` and `MinorLinkerVersion` are single bytes; the
    // operating-system, image and subsystem versions are 16-bit fields.
    let linker = (u16::from(bytes[opt + 2]), u16::from(bytes[opt + 3]));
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
    Versions { linker, operating_system: pair(40), image: pair(44), subsystem: pair(48) }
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

/// What an image asks of the operating system is a declaration the loader acts
/// on, so the numbers are fixed here rather than left to drift.
#[test]
fn an_image_declares_the_versions_the_references_declare() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let exe = work.dir.join(format!("versions-{who}.exe"));
        let log = work.dir.join(format!("versions-{who}-log"));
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
            read_versions(&exe),
            Versions {
                linker: (14, 0),
                operating_system: (6, 0),
                image: (0, 0),
                subsystem: (6, 0),
            },
            "{who} declared different versions"
        );
        assert_eq!(run_image(&exe), Some(42), "the image does not run");
    }
}

/// `/LATEST:` with an empty argument asks for a version that was not named.
/// No linker takes that quietly.
#[test]
fn a_latest_option_with_an_empty_argument_fails_the_link() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the impliblink fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let exe = work.dir.join(format!("latest-empty-{who}.exe"));
        let log = work.dir.join(format!("latest-empty-{who}-log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:entry".into(),
            "/NODEFAULTLIB".into(),
            "/FIXED".into(),
            "/LATEST:".into(),
            format!("/OUT:{}", exe.to_string_lossy()),
            work.object("entry").to_string_lossy().into_owned(),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_ne!(code, Some(0), "{who} accepted `/LATEST:` with no argument");
        assert!(!exe.exists(), "{who} wrote an image after refusing: {message}");
    }
}
