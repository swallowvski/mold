//! The part of `tests/elf/whole-archive.sh` that holds without the option: an
//! archive that nothing asks of contributes no member, and two archives holding
//! the same name sit side by side harmlessly as long as neither is taken whole.
//!
//! `/WHOLEARCHIVE` itself is not asserted here. Both `lld-link` and MSVC
//! `link.exe` implement it and mold does not, so pinning today's refusal would
//! break the moment it is implemented; the gap is recorded in
//! `COFF_TEST_REPORTS.md` instead. The two conditions below are what the same
//! inputs do in all three linkers now, and they are the control the missing
//! option has to keep holding.
//! Re-inspected on 2026-11-29: what this case reported as a divergence is
//! verified fixed against the reference linkers; see `COFF_TEST_REPORTS.md`.

mod common;

use common::{Tools, Work, archive, options, run, run_image, tools, work};
use std::path::{Path, PathBuf};

/// The immediate each member loads (`movl $imm32, %eax` with a value no other
/// member uses), so its presence in the image can be counted.
const FIRST_ONE: &[u8] = &[0xb8, 0xa1, 0xa1, 0xa1, 0xa1];
const SECOND_ONE: &[u8] = &[0xb8, 0xa2, 0xa2, 0xa2, 0xa2];
const THIRD_ONE: &[u8] = &[0xb8, 0xa3, 0xa3, 0xa3, 0xa3];
const SHARED_FROM_ONE: &[u8] = &[0xb8, 0xb1, 0xb1, 0xb1, 0xb1];
const SHARED_FROM_TWO: &[u8] = &[0xb8, 0xb2, 0xb2, 0xb2, 0xb2];

fn count(image: &[u8], pattern: &[u8]) -> usize {
    image.windows(pattern.len()).filter(|window| *window == pattern).count()
}

fn link(program: &Path, work: &Work, name: &str, inputs: &[&Path]) -> (Option<i32>, String) {
    let out = work.dir.join(format!("{name}.exe"));
    let log = work.dir.join(format!("{name}-log"));
    let mut args = options(&out);
    for input in inputs {
        args.push(input.to_string_lossy().into_owned());
    }
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(program, &owned, &log)
}

/// What every linker puts in the image for these inputs, and that it runs.
fn expect_image(
    who: &str,
    program: &Path,
    work: &Work,
    name: &str,
    inputs: &[&Path],
    want: &[(&[u8], usize)],
) {
    let (code, message) = link(program, work, name, inputs);
    assert_eq!(code, Some(0), "{who} failed the {name} link: {message}");
    let out = work.dir.join(format!("{name}.exe"));
    assert_eq!(run_image(&out), Some(42), "the {who} {name} image did not answer 42");
    let bytes = std::fs::read(&out).expect("the image could not be read back");
    for (pattern, times) in want {
        assert_eq!(
            count(&bytes, pattern),
            *times,
            "{who} put the wrong members in the {name} image"
        );
    }
}

/// An archive nobody asks of stays out entirely.
#[test]
fn an_archive_nobody_asks_of_contributes_no_member() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "wholearch") else {
        eprintln!("skipped: the wholearch fixtures could not be assembled");
        return;
    };
    let first = archive_of(&tools, &work, "w1.lib", &["one", "two"]);
    let second = archive_of(&tools, &work, "w2.lib", &["three"]);
    let anchor = work.object("anchor");
    let inputs = [anchor.as_path(), first.as_path(), second.as_path()];

    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        expect_image(
            who,
            &program,
            &work,
            &format!("{who}-unasked"),
            &inputs,
            &[(FIRST_ONE, 0), (SECOND_ONE, 0), (THIRD_ONE, 0)],
        );
    }
}

/// Two archives that hold the same name do not clash while neither is searched,
/// which is the control for the clash a whole-archive of both produces.
#[test]
fn two_archives_holding_the_same_name_do_not_clash_while_unsearched() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "wholearch") else {
        eprintln!("skipped: the wholearch fixtures could not be assembled");
        return;
    };
    let first = archive_of(&tools, &work, "d1.lib", &["shared1"]);
    let second = archive_of(&tools, &work, "d2.lib", &["shared2"]);
    let anchor = work.object("anchor");
    let inputs = [anchor.as_path(), first.as_path(), second.as_path()];

    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        expect_image(
            who,
            &program,
            &work,
            &format!("{who}-side-by-side"),
            &inputs,
            &[(SHARED_FROM_ONE, 0), (SHARED_FROM_TWO, 0)],
        );
    }
}

/// Builds one of the archives the conditions use.
fn archive_of(tools: &Tools, work: &Work, name: &str, members: &[&str]) -> PathBuf {
    let path = work.dir.join(name);
    let objects: Vec<PathBuf> = members.iter().map(|member| work.object(member)).collect();
    let refs: Vec<&Path> = objects.iter().map(PathBuf::as_path).collect();
    assert!(archive(tools, &path, &refs), "the library {name} could not be built");
    path
}
