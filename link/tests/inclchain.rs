//! `/INCLUDE:<name>` -- the COFF spelling of the ELF `-u` in
//! `tests/elf/undefined.sh`: a name nothing refers to is asked for anyway, and
//! that alone has to pull the member which answers it, and nothing more. The
//! chain this test leans on is the one the CRT uses: the forced member carries
//! a `.drectve` asking for a second library, which then has to be searched in
//! the same link.
//!
//! Measured against `lld-link` and MSVC `link.exe`: every inclusion count here
//! agrees between the three. The one thing that does not -- an empty
//! `/INCLUDE:` value, which mold ignores while MSVC refuses it (LNK1146) and
//! `lld-link` crashes -- is left unasserted; see `COFF_TEST_REPORTS.md`.
//! Re-inspected on 2026-11-29: what this case reported as a divergence is
//! verified fixed against the reference linkers; see `COFF_TEST_REPORTS.md`.

mod common;

use common::{Tools, Work, archive, options, run, run_image, tools, work};
use std::path::{Path, PathBuf};

/// The immediate each fixture member loads, so its presence in the image can be
/// counted: `movl $imm32, %eax` with a value no other member uses.
const WANTED: &[u8] = &[0xb8, 0x44, 0x33, 0x22, 0x11];
const ANSWERED: &[u8] = &[0xb8, 0x88, 0x77, 0x66, 0x55];
const WANTED2: &[u8] = &[0xb8, 0x99, 0x88, 0x77, 0x66];

fn count(image: &[u8], pattern: &[u8]) -> usize {
    image.windows(pattern.len()).filter(|window| *window == pattern).count()
}

/// `main.lib` holds the two names a command line can force; `chain.lib` answers
/// the reference the first of them makes and is only ever found through that
/// member's own `/DEFAULTLIB:`.
fn libraries(tools: &Tools, work: &Work) -> PathBuf {
    let main_lib = work.dir.join("main.lib");
    assert!(
        archive(tools, &main_lib, &[&work.object("forced"), &work.object("forced2")]),
        "the library holding the forced names could not be built"
    );
    let chain_lib = work.dir.join("chain.lib");
    assert!(
        archive(tools, &chain_lib, &[&work.object("chain")]),
        "the library the directive asks for could not be built"
    );
    main_lib
}

/// Links with `/LIBPATH:` pointing at the temporary directory and without
/// `/NODEFAULTLIB`, which is what lets a member's own `/DEFAULTLIB:` work.
fn link_forcing(
    work: &Work,
    out: &Path,
    forced: &[&str],
    inputs: &[&Path],
) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{}-log", out.file_name().unwrap().to_string_lossy()));
    let libpath = format!("/LIBPATH:{}", work.dir.display());
    let mut args: Vec<String> =
        options(out).into_iter().filter(|arg| *arg != "/NODEFAULTLIB").collect();
    args.push(libpath);
    args.extend(forced.iter().map(|arg| (*arg).to_owned()));
    for input in inputs {
        args.push(input.to_string_lossy().into_owned());
    }
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &owned, &log)
}

/// The same link with `lld-link`, so the counts below are compared and not just
/// asserted.
fn link_forcing_with(
    program: &Path,
    work: &Work,
    out: &Path,
    forced: &[&str],
    inputs: &[&Path],
) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{}-log", out.file_name().unwrap().to_string_lossy()));
    let libpath = format!("/LIBPATH:{}", work.dir.display());
    let mut args: Vec<String> =
        options(out).into_iter().filter(|arg| *arg != "/NODEFAULTLIB").collect();
    args.push(libpath);
    args.extend(forced.iter().map(|arg| (*arg).to_owned()));
    for input in inputs {
        args.push(input.to_string_lossy().into_owned());
    }
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(program, &owned, &log)
}

/// Runs one linker's inclusion link and checks what ended up in the image.
#[allow(clippy::too_many_arguments)]
fn check(
    who: &str,
    program: &Path,
    work: &Work,
    name: &str,
    forced: &[&str],
    inputs: &[&Path],
    want: &[(&[u8], usize)],
) {
    let out = work.dir.join(format!("{name}-{who}.exe"));
    let (code, message) = link_forcing_with(program, work, &out, forced, inputs);
    assert_eq!(code, Some(0), "{who} failed the {name} link: {message}");
    let image = run_image(&out);
    assert_eq!(image, Some(42), "the {who} {name} image did not answer 42");
    let bytes = std::fs::read(&out).expect("the image could not be read back");
    for (pattern, times) in want {
        assert_eq!(
            count(&bytes, pattern),
            *times,
            "{who} put the wrong number of members in the {name} image"
        );
    }
}

/// Without any forcing, neither forced name is in the image, and one name
/// brings exactly its own member plus the library that member asks for.
#[test]
fn a_forced_name_pulls_its_member_and_the_library_that_member_asks_for() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "inclchain") else {
        eprintln!("skipped: the inclchain fixtures could not be assembled");
        return;
    };
    let main_lib = libraries(&tools, &work);
    let anchor = work.object("anchor");
    let inputs = [anchor.as_path(), main_lib.as_path()];

    // Nothing asked for: only the anchor is in the image, and the link runs.
    let out = work.dir.join("nothing-forced.exe");
    let (code, message) = link_forcing(&work, &out, &[], &inputs);
    assert_eq!(code, Some(0), "the plain link failed: {message}");
    assert_eq!(run_image(&out), Some(42), "the plain image did not answer 42");
    let bytes = std::fs::read(&out).expect("the image could not be read back");
    assert_eq!(count(&bytes, WANTED), 0, "the forced member arrived with no /INCLUDE:");
    assert_eq!(count(&bytes, WANTED2), 0, "the second member arrived with no /INCLUDE:");
    assert_eq!(count(&bytes, ANSWERED), 0, "the library asked for arrived with no /INCLUDE:");

    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        check(
            who,
            &program,
            &work,
            "one-name",
            &["/INCLUDE:wanted"],
            &inputs,
            &[(WANTED, 1), (ANSWERED, 1), (WANTED2, 0)],
        );
    }
}

/// Two forced names ask for two members, the way `-u foo --undefined=bar` does
/// upstream, and a name asked for twice still takes its member once.
#[test]
fn two_forced_names_take_two_members_and_one_name_twice_takes_one() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "inclchain") else {
        eprintln!("skipped: the inclchain fixtures could not be assembled");
        return;
    };
    let main_lib = libraries(&tools, &work);
    let anchor = work.object("anchor");
    let inputs = [anchor.as_path(), main_lib.as_path()];

    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        check(
            who,
            &program,
            &work,
            "two-names",
            &["/INCLUDE:wanted", "/INCLUDE:wanted2"],
            &inputs,
            &[(WANTED, 1), (ANSWERED, 1), (WANTED2, 1)],
        );
        check(
            who,
            &program,
            &work,
            "same-name-twice",
            &["/INCLUDE:wanted", "/INCLUDE:wanted"],
            &inputs,
            &[(WANTED, 1), (ANSWERED, 1), (WANTED2, 0)],
        );
        // A member that asks for nothing joins alone, without the chain.
        check(
            who,
            &program,
            &work,
            "quiet-name",
            &["/INCLUDE:wanted2"],
            &inputs,
            &[(WANTED, 0), (ANSWERED, 0), (WANTED2, 1)],
        );
    }
}

/// A forced name nobody answers fails, and both linkers say which name.
#[test]
fn a_forced_name_nobody_answers_is_named() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "inclchain") else {
        eprintln!("skipped: the inclchain fixtures could not be assembled");
        return;
    };
    let main_lib = libraries(&tools, &work);
    let anchor = work.object("anchor");
    let inputs = [anchor.as_path(), main_lib.as_path()];

    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        let out = work.dir.join(format!("nobody-{who}.exe"));
        let (code, message) =
            link_forcing_with(&program, &work, &out, &["/INCLUDE:nobody"], &inputs);
        assert_eq!(code, Some(1), "{who} linked a forced name nothing defines");
        assert!(message.contains("nobody"), "{who} did not name the forced symbol: {message}");
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
    }
}

/// `/NODEFAULTLIB` cuts the chain: the member is still forced in, but the
/// library it asks for is not searched, so the link fails on that name. Both
/// linkers fail this way, which is also what `defaultlib.rs` established for
/// libraries asked for by an object that is on the command line.
#[test]
fn suppressing_default_libraries_leaves_the_forced_member_unanswered() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "inclchain") else {
        eprintln!("skipped: the inclchain fixtures could not be assembled");
        return;
    };
    let main_lib = libraries(&tools, &work);
    let anchor = work.object("anchor");

    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        let log = work.dir.join(format!("suppressed-{who}-log"));
        let out = work.dir.join(format!("suppressed-{who}.exe"));
        let libpath = format!("/LIBPATH:{}", work.dir.display());
        let mut args = options(&out);
        args.push(libpath);
        args.push("/INCLUDE:wanted".to_owned());
        for input in [&anchor, &main_lib] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &args, &log);
        assert_eq!(code, Some(1), "{who} answered a forced member with its library suppressed");
        assert!(
            message.contains("answered"),
            "{who} did not name the unanswered symbol: {message}"
        );
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
    }
}

/// The form where the name is left out and the next argument holds it: neither
/// linker reads the following word as the value, and both fail. mold fails
/// because it treats the name as an input file. An empty `/INCLUDE:` with
/// nothing after it is the divergent case and is left for the report.
#[test]
fn a_forced_name_in_the_next_argument_is_not_read_as_the_value() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "inclchain") else {
        eprintln!("skipped: the inclchain fixtures could not be assembled");
        return;
    };
    let main_lib = libraries(&tools, &work);
    let anchor = work.object("anchor");
    let inputs = [anchor.as_path(), main_lib.as_path()];

    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        let out = work.dir.join(format!("split-{who}.exe"));
        let (code, message) =
            link_forcing_with(&program, &work, &out, &["/INCLUDE:", "wanted"], &inputs);
        assert_eq!(code, Some(1), "{who} read the next argument as the value of /INCLUDE:");
        assert!(
            message.contains("wanted"),
            "{who} did not say which file it could not open: {message}"
        );
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
    }
}
