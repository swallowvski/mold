//! Stage 2's default-library check: a library can join a link without being
//! named as an input, because the command line, the object, or the archive
//! itself says where to find it.

mod common;

use std::fs;
use std::path::{Path, PathBuf};

use common::*;

/// The bytes of the member no test asks for.
const DECOY: &[u8] = &[0xbe, 0xba, 0xfe, 0xca, 0xef, 0xbe, 0xad, 0xde];

fn driver() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_mold-link"))
}

/// `provider.lib` holds the member that answers `answer` and one that
/// answers nothing anyone asked for.
fn provider_lib(tools: &Tools, work: &Work) -> PathBuf {
    let lib = work.dir.join("provider.lib");
    assert!(
        archive(tools, &lib, &[&work.object("provider"), &work.object("decoy")]),
        "the test library could not be built"
    );
    lib
}

/// Runs mold-link with extra options ahead of the inputs, and returns its
/// exit code with what it wrote to stderr.
fn link_with(work: &Work, out: &Path, extra: &[String], inputs: &[&Path]) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{}-log", out.file_name().unwrap().to_string_lossy()));
    let mut args = options(out);
    args.extend_from_slice(extra);
    for input in inputs {
        args.push(input.to_string_lossy().into_owned());
    }
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(&driver(), &owned, &log)
}

/// The same, with `/NODEFAULTLIB` taken out of the base options. That option
/// is what tells the linker not to take a library a file hints at, and
/// `lld-link` suppresses an object's `.drectve` libraries under it too, which
/// is the behaviour these tests follow.
fn link_asking(work: &Work, out: &Path, extra: &[String], input: &Path) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{}-log", out.file_name().unwrap().to_string_lossy()));
    let mut args: Vec<String> =
        options(out).into_iter().filter(|a| *a != "/NODEFAULTLIB").collect();
    args.extend_from_slice(extra);
    args.push(input.to_string_lossy().into_owned());
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(&driver(), &owned, &log)
}

#[test]
fn a_default_library_the_command_line_never_named_is_searched_for() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "defaultlib") else {
        eprintln!("skipped: the default-library fixtures could not be assembled");
        return;
    };
    provider_lib(&tools, &work);

    // The library is named without its extension and is not an input: it is
    // found in the `/LIBPATH:` directory, which is how a build system asks
    // for `libcmt` without spelling the path.
    let out = work.dir.join("default.exe");
    let extra = vec!["/DEFAULTLIB:provider".to_owned(), format!("/LIBPATH:{}", work.dir.display())];
    let (code, text) = link_with(&work, &out, &extra, &[&work.object("entry")]);
    assert_eq!(code, Some(0), "the default library did not answer: {text}");
    assert_eq!(run_image(&out), Some(42), "the linked program disagrees");

    // Being opened is not being used: only the member that answers a name
    // the link needs joins the image.
    let image = fs::read(&out).expect("read the image");
    assert!(!holds_pattern(&image, DECOY), "a member nobody asked for was linked in");
}

#[test]
fn a_drectve_section_asks_for_the_library_that_answers_it() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "defaultlib") else {
        eprintln!("skipped: the default-library fixtures could not be assembled");
        return;
    };
    provider_lib(&tools, &work);

    // No `/DEFAULTLIB:` here: the object's own `.drectve` section names the
    // library, as an object compiled by `cl.exe` does. `/NODEFAULTLIB` is
    // left out, because that option is what tells the linker not to take
    // such a hint -- see the next test.
    let out = work.dir.join("asking.exe");
    let extra = vec![format!("/LIBPATH:{}", work.dir.display())];
    let (code, text) = link_asking(&work, &out, &extra, &work.object("asking"));
    assert_eq!(code, Some(0), "the directive in the object was not honoured: {text}");
    assert_eq!(run_image(&out), Some(42));

    // The `.drectve` section is instructions, not data: it is read and then
    // left out of the image.
    let (loaded, _) = load(&out);
    assert!(
        !loaded.sections.iter().any(|s| s.0.starts_with(b".drectve")),
        "the directives were linked into the image: {:?}",
        loaded
            .sections
            .iter()
            .map(|s| String::from_utf8_lossy(&s.0).into_owned())
            .collect::<Vec<_>>()
    );

    // The same object and library through the reference linker: the same
    // reading of the directive.
    if let Some(lld_link) = &tools.lld_link {
        let reference = work.dir.join("asking-ref.exe");
        let asking = work.object("asking");
        let args = [
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:entry",
            "/FIXED",
            &format!("/OUT:{}", reference.display()),
            &format!("/LIBPATH:{}", work.dir.display()),
            asking.to_str().unwrap(),
        ];
        let log = work.dir.join("asking-ref-log");
        let (code, text) = run(lld_link.as_path(), &args, &log);
        assert_eq!(code, Some(0), "the reference linker disagrees: {text}");
        assert_eq!(run_image(&reference), Some(42));
    } else {
        eprintln!("skipped part of the test: no lld-link found (set MOLD_COFF_LLD_LINK)");
    }
}

#[test]
fn nodefaultlib_suppresses_what_an_object_asks_for() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "defaultlib") else {
        eprintln!("skipped: the default-library fixtures could not be assembled");
        return;
    };
    provider_lib(&tools, &work);

    // `/NODEFAULTLIB` asks the linker not to choose libraries on the
    // program's behalf, so the library the object asks for by itself is not
    // searched for, and the name stays unsatisfied -- named as unsatisfied.
    let out = work.dir.join("suppressed.exe");
    let extra = vec!["/NODEFAULTLIB".to_owned(), format!("/LIBPATH:{}", work.dir.display())];
    let (code, text) = link_with(&work, &out, &extra, &[&work.object("asking")]);
    assert!(!matches!(code, Some(0)), "the suppressed library answered anyway");
    assert!(text.contains("undefined symbol: answer"), "the message was: {text}");
    assert!(!out.exists(), "a failed link left an output file behind");
}

#[test]
fn a_default_library_that_is_not_there_says_where_it_look() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "defaultlib") else {
        eprintln!("skipped: the default-library fixtures could not be assembled");
        return;
    };

    // Nothing of that name exists in the search path. The message names the
    // library and says how far it looked, rather than only "not found".
    let out = work.dir.join("missing.exe");
    let extra = vec!["/DEFAULTLIB:nowhere".to_owned(), format!("/LIBPATH:{}", work.dir.display())];
    let (code, text) = link_with(&work, &out, &extra, &[&work.object("entry")]);
    assert!(!matches!(code, Some(0)), "a missing library was accepted");
    assert!(text.contains("nowhere"), "the message did not name the library: {text}");
    assert!(text.contains("/LIBPATH:"), "the message did not mention the search path: {text}");
    assert!(!out.exists(), "a failed link left an output file behind");
}
