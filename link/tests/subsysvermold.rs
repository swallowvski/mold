//! `/SUBSYSTEM:<name>,<version>` and `/OSVERSION:<version>` — what
//! `coff-subsystem-version.sh` found refused. Both references write a
//! version suffix into the operating-system *and* the subsystem version
//! pairs, `/OSVERSION:` into the operating-system pair alone, and the name
//! table reaches from `POSIX` through `EFI_APPLICATION`. Declarations 6.3,
//! 7.0 and 11.0 remain refused. Chromium's 10.0 is accepted and compared
//! structurally with lld-link; its bare stub is not executed. `subsysver.rs` keeps the agreed names,
//! the unknown-name refusal, and the empty `/OSVERSION:`; this file pins
//! what that suite left unasserted.

mod common;

use common::{Tools, run, run_image, tools, work};
use std::path::Path;

/// The subsystem code and the two version pairs, read from the optional
/// header: subsystem at +68, operating system at +40, subsystem version
/// at +48.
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
            u16::from_le_bytes(bytes[opt + offset..opt + offset + 2].try_into().unwrap()),
            u16::from_le_bytes(bytes[opt + offset + 2..opt + offset + 4].try_into().unwrap()),
        )
    };
    Declaration {
        subsystem: u16::from_le_bytes(bytes[opt + 68..opt + 70].try_into().unwrap()),
        operating_system: pair(40),
        subsystem_version: pair(48),
    }
}

fn mold_and_lld(tools: &Tools) -> Vec<(&'static str, std::path::PathBuf)> {
    let mut out = vec![("mold", std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        out.push(("lld-link", lld));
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

/// `,maj.min` is accepted and carried into both version pairs, measured
/// against `lld-link`; every accepted image still runs (`COFF-TEST
/// coff-subsystem-version.sh`, condition 1).
#[test]
fn a_subsystem_version_suffix_carries_both_declarations() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    for said in ["6", "6.0", "6.01", "6.2", "5.02"] {
        let (major, minor) = said.split_once('.').unwrap_or((said, ""));
        let minor = minor.trim_start_matches('0');
        let pair = (
            major.parse::<u16>().unwrap(),
            if minor.is_empty() { 0 } else { minor.parse().unwrap() },
        );
        for (who, program) in mold_and_lld(&tools) {
            let (status, exe, message) =
                link(&work, &program, who, "ver", &[&format!("/SUBSYSTEM:CONSOLE,{said}")]);
            assert_eq!(status, Some(0), "{who} refused `,{said}`: {message}");
            let declaration = read_declaration(&exe);
            assert_eq!(declaration.subsystem, 3, "{who} lost the subsystem for `,{said}`");
            assert_eq!(
                declaration.operating_system, pair,
                "{who} missed the os pair for `,{said}`"
            );
            assert_eq!(
                declaration.subsystem_version, pair,
                "{who} missed the subsystem pair for `,{said}`"
            );
            assert_eq!(run_image(&exe), Some(42), "the `,{said}` image does not run under {who}");
        }
    }
    // A lowercase name with a version reads the same.
    let mold = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let lowercase = "/SUBSYSTEM:console,6.00";
    let (status, exe, message) = link(&work, &mold, "mold", "lower", &[lowercase]);
    assert_eq!(status, Some(0), "the lowercase spelling was refused: {message}");
    assert_eq!(read_declaration(&exe).operating_system, (6, 0));
    assert_eq!(run_image(&exe), Some(42));
}

/// An unsupported declaration (6.3, 7.0, 11.0, or the zero pair) is refused naming the value instead of written silently --
/// the side condition 2 allows as stricter than both references (`COFF-TEST
/// coff-subsystem-version.sh`, condition 2).
#[test]
fn a_declaration_above_the_startable_range_is_refused_by_name() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    let mold = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    for said in ["6.3", "7.0", "11.0", "0.0"] {
        let (status, exe, message) =
            link(&work, &mold, "mold", "refused", &[&format!("/SUBSYSTEM:CONSOLE,{said}")]);
        assert_eq!(status, Some(1), "the unstartable version {said} was accepted");
        assert!(message.contains(said), "the value was not named: {message}");
        assert!(!exe.exists(), "an unstartable image was written for {said}");
    }
}

/// `/OSVERSION:` moves only the operating-system pair, and the two options
/// given together do not overwrite one another; `10.00` runs (`COFF-TEST
/// coff-subsystem-version.sh`, condition 3).
#[test]
fn os_version_moves_only_the_operating_system_declaration() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    for (said, want) in [("10.00", (10u16, 0u16)), ("5.02", (5, 2))] {
        for (who, program) in mold_and_lld(&tools) {
            let (status, exe, message) = link(
                &work,
                &program,
                who,
                "osver",
                &[&format!("/SUBSYSTEM:CONSOLE,6.00"), &format!("/OSVERSION:{said}")],
            );
            assert_eq!(status, Some(0), "{who} refused /OSVERSION:{said}: {message}");
            let declaration = read_declaration(&exe);
            assert_eq!(declaration.operating_system, want, "{who} moved the wrong os for {said}");
            assert_eq!(
                declaration.subsystem_version,
                (6, 0),
                "{who} let /OSVERSION move the subsystem version"
            );
            assert_eq!(run_image(&exe), Some(42), "the os={said} image does not run under {who}");
        }
    }
    for (os, subsystem, want_os, want_subsystem) in
        [("5.02", "6.00", (5, 2), (6, 0)), ("10.00", "6.01", (10, 0), (6, 1))]
    {
        for (who, program) in mold_and_lld(&tools) {
            let (status, exe, message) = link(
                &work,
                &program,
                who,
                "osver-first",
                &[&format!("/OSVERSION:{os}"), &format!("/SUBSYSTEM:CONSOLE,{subsystem}")],
            );
            assert_eq!(status, Some(0), "{who} refused the reverse ordering: {message}");
            let declaration = read_declaration(&exe);
            assert_eq!(declaration.operating_system, want_os, "{who} overwrote /OSVERSION");
            assert_eq!(declaration.subsystem_version, want_subsystem);
            assert_eq!(
                run_image(&exe),
                Some(42),
                "the reverse-order image does not run under {who}"
            );
        }
    }
    // A value that is not a version fails naming it.
    let mold = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let (status, exe, message) = link(&work, &mold, "mold", "osbogus", &["/OSVERSION:abc"]);
    assert_eq!(status, Some(1), "abc was accepted");
    assert!(message.contains("abc"), "the value was not named: {message}");
    assert!(!exe.exists(), "an image was written after all");
}

/// The names both references carry are recorded with the codes the loader
/// reads; an image declaring one of them does not run as a console program,
/// and the report does not ask it to (`COFF-TEST coff-subsystem-version.sh`,
/// condition 4).
#[test]
fn the_adopted_names_are_recorded_as_the_references_record() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    for (name, code) in [("POSIX", 7u16), ("NATIVE", 1), ("EFI_APPLICATION", 10)] {
        for (who, program) in mold_and_lld(&tools) {
            let (status, exe, message) =
                link(&work, &program, who, "name", &[&format!("/SUBSYSTEM:{name}")]);
            assert_eq!(status, Some(0), "{who} refused {name}: {message}");
            let declaration = read_declaration(&exe);
            assert_eq!(declaration.subsystem, code, "{who} recorded {name} as something else");
            assert_eq!(declaration.operating_system, (6, 0), "{name} moved the default os");
            assert_eq!(
                declaration.subsystem_version,
                (6, 0),
                "{name} moved the default subsystem version"
            );
        }
    }
}

#[test]
fn subsystem_version_10_0_is_accepted_and_matches_lld() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    for said in ["10.0", "10.00"] {
        for (who, program) in mold_and_lld(&tools) {
            let (status, exe, message) =
                link(&work, &program, who, "win10", &[&format!("/SUBSYSTEM:CONSOLE,{said}")]);
            assert_eq!(status, Some(0), "{who}: {message}");
            let declaration = read_declaration(&exe);
            assert_eq!(declaration.operating_system, (10, 0));
            assert_eq!(declaration.subsystem_version, (10, 0));
        }
    }
}
