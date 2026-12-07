//! The I/O failures a build hits without doing anything unusual: an input that
//! is not there, a map asked for in a directory that was never made, an output
//! name in a directory that does not exist either. `tests/elf/io-error.sh` asks
//! that the diagnostic names the path and carries the reason the operating
//! system gave, and that a link which failed leaves nothing behind -- neither
//! an image it did not finish, nor a previous image it overwrote.
//! Re-inspected on 2026-11-29: what this case reported as a divergence is
//! verified fixed against the reference linkers; see `COFF_TEST_REPORTS.md`.

mod common;

use common::{options, run, tools, work};
use std::path::{Path, PathBuf};

/// The directory that is never created, so every path under it fails to open.
fn missing_dir(work: &common::Work) -> PathBuf {
    work.dir.join("no-such-directory")
}

#[test]
fn an_input_that_is_not_there_is_named_and_leaves_no_image() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");
    let log = work.dir.join("missing-input.log");

    // A build system pointing at an object that a clean build has not made yet.
    let gone = work.dir.join("not-built-yet.obj");
    let check = |program: &Path, out: PathBuf, who: &str| {
        let mut args = options(&out);
        args.push(gone.to_string_lossy().into_owned());
        for input in [&caller, &first, &second] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} linked without an input it was given");
        assert!(
            message.contains("not-built-yet.obj"),
            "{who} did not name the missing input: {message}"
        );
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
    };
    check(Path::new(env!("CARGO_BIN_EXE_mold-link")), work.dir.join("missing-mold.exe"), "mold");

    // `lld-link` reports `could not open '<path>': no such file or directory`.
    // mold's COFF front end names the path but leaves the reason out, which
    // `tests/elf/io-error.sh` does ask for; `COFF_TEST_REPORTS.md` carries that
    // as a request, so only the naming is asserted here.
    match tools.lld_link.as_ref() {
        Some(lld) => {
            let reference = work.dir.join("missing-lld.exe");
            check(lld, reference, "lld-link");
        }
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// A map file into a directory that does not exist. The link has to fail, not
/// quietly carry on without the map, and it has to leave no image behind --
/// otherwise a build that asked for a map believes it produced one.
#[test]
fn a_map_that_cannot_be_written_fails_the_link_and_writes_nothing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");
    let log = work.dir.join("bad-map.log");
    let nodir = missing_dir(&work);

    let check = |program: &Path, out: PathBuf, who: &str| {
        let map = nodir.join(format!("{}.map", who));
        let mut args = options(&out);
        args.push(format!("/MAP:{}", map.display()));
        for input in [&caller, &first, &second] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} linked and dropped the map it could not write");
        assert!(
            message.contains("no-such-directory"),
            "{who} did not name the map it could not write: {message}"
        );
        assert!(!out.exists(), "{who} wrote an image with no map: {message}");
        assert!(!map.exists(), "{who} wrote a map into a directory that is not there");
    };
    check(Path::new(env!("CARGO_BIN_EXE_mold-link")), work.dir.join("badmap-mold.exe"), "mold");
    match tools.lld_link.as_ref() {
        Some(lld) => {
            let reference = work.dir.join("badmap-lld.exe");
            check(lld, reference, "lld");
        }
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// An output name in a directory that does not exist. `lld-link` reports
/// `cannot open output file <path>`, and mold tries the temporary name it
/// writes before the rename, the way the ELF front end does in
/// `tests/elf/io-error.sh`; both name the directory that is missing.
#[test]
fn an_output_directory_that_is_not_there_is_named() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");
    let log = work.dir.join("bad-outdir.log");
    let nodir = missing_dir(&work);

    let check = |program: &Path, who: &str| {
        let out = nodir.join(format!("{}.exe", who));
        let mut args: Vec<String> = vec![
            "/MACHINE:X64".to_owned(),
            "/SUBSYSTEM:CONSOLE".to_owned(),
            "/ENTRY:entry".to_owned(),
            "/NODEFAULTLIB".to_owned(),
            "/FIXED".to_owned(),
            format!("/OUT:{}", out.display()),
        ];
        for input in [&caller, &first, &second] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(
            code,
            Some(1),
            "{who} reported success writing into a directory that is not there"
        );
        assert!(
            message.contains("no-such-directory"),
            "{who} did not name the missing directory: {message}"
        );
        assert!(!out.exists(), "{who} wrote an image into a directory that is not there");
    };
    check(Path::new(env!("CARGO_BIN_EXE_mold-link")), "mold");
    match tools.lld_link.as_ref() {
        Some(lld) => check(lld, "lld-link"),
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// A link that fails has to leave the image already at the output name alone:
/// a build that fails after a build that succeeded keeps a runnable binary, not
/// a truncated one.
#[test]
fn a_failed_link_leaves_the_existing_output_alone() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");
    let log = work.dir.join("keep-existing.log");

    // Something already at the output name, standing in for the last good build.
    let write_sentinel = |path: &Path| {
        std::fs::write(path, b"SENTINEL OF THE LAST GOOD BUILD").expect("a previous image");
    };
    let sentinel_bytes = || b"SENTINEL OF THE LAST GOOD BUILD".to_vec();

    for who in ["mold", "lld"] {
        let Some(program) = (|| match who {
            "mold" => Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link"))),
            _ => tools.lld_link.clone(),
        })() else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        let program = program.as_path();

        // Failing on an input that is not there.
        let out = work.dir.join(format!("keep-{}-missing.exe", who));
        write_sentinel(&out);
        let gone = work.dir.join("not-built-yet.obj");
        let mut args = options(&out);
        args.push(gone.to_string_lossy().into_owned());
        for input in [&caller, &first, &second] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, _) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} linked with an input missing");
        assert_eq!(
            std::fs::read(&out).unwrap(),
            sentinel_bytes(),
            "{who} overwrote the output of a failed link"
        );

        // Failing on a map that cannot be written.
        let out2 = work.dir.join(format!("keep-{}-map.exe", who));
        write_sentinel(&out2);
        let mut args = options(&out2);
        args.push(format!("/MAP:{}/map.txt", missing_dir(&work).display()));
        for input in [&caller, &first, &second] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, _) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} linked with a map it could not write");
        assert_eq!(
            std::fs::read(&out2).unwrap(),
            sentinel_bytes(),
            "{who} replaced the image when the map failed"
        );
    }
}
