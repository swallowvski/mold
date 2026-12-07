//! A name two inputs both define. `tests/elf/duplicate-error.sh` asks that the
//! link fails and that the diagnostic names the symbol and both files that
//! clash. The other half of the same story -- the same file handed over twice,
//! `/FORCE:MULTIPLE` (verified fixed on 2026-11-29), and `/FORCE:UNRESOLVED`
//! (case-insensitively, alone or combined with `/FORCE:MULTIPLE`, bare `/FORCE`,
//! `/WX` failure, and refusal of `/FORCE:UNRESOLVEDDEF` / unknown sub-values;
//! verified fixed on 2026-12-07 and pinned in `postfix.rs`) -- now match the
//! reference linkers' accept/reject behavior; see `COFF_TEST_REPORTS.md`.

mod common;

use common::{archive, options, run, run_image, tools, work};
use std::path::Path;

/// Two objects, one name. `lld-link` says `duplicate symbol: dup` followed by
/// a `>>> defined at` line for each input; mold says `dup is defined by both
/// <one> and <two>`. Both fail, both name the symbol, both name both files,
/// neither leaves an image.
#[test]
fn two_objects_defining_the_same_name_are_reported_by_name_and_by_file() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "dupsym") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let one = work.object("one");
    let two = work.object("two");
    let log = work.dir.join("duplicate-name.log");

    let check = |program: &Path, out: std::path::PathBuf, who: &str| {
        let mut args = options(&out);
        for input in [&one, &two] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} linked two definitions of the same name");
        assert!(message.contains("dup"), "{who} did not name the clashing symbol: {message}");
        assert!(message.contains("one.obj"), "{who} did not name the first file: {message}");
        assert!(message.contains("two.obj"), "{who} did not name the second file: {message}");
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
    };
    check(Path::new(env!("CARGO_BIN_EXE_mold-link")), work.dir.join("dup-mold.exe"), "mold");
    match tools.lld_link.as_ref() {
        Some(lld) => {
            let reference = work.dir.join("dup-lld.exe");
            check(lld, reference, "lld-link");
        }
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// A library that happens to hold a name some object already defines is not a
/// clash: a member is only pulled out for a name nothing else answers, so the
/// second definition never enters the link. `lld-link` and mold both link this,
/// measured, and both still fail when the library is all there is.
#[test]
fn a_name_a_library_holds_but_nothing_asks_for_is_not_a_clash() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "dupsym") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let one = work.object("one");
    let two = work.object("two");
    let log = work.dir.join("library-not-searched.log");

    let lib = work.dir.join("second.lib");
    assert!(archive(&tools, &lib, &[&two]), "the archive could not be written");

    for who in ["mold", "lld"] {
        let Some(program) = (|| match who {
            "mold" => Some(std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"))),
            _ => tools.lld_link.clone(),
        })() else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        let program = program.as_path();

        // The object defines `dup`; the library holds another definition of it.
        // Either order links, because the member is never searched.
        for (name, inputs) in [("object-first", [&one, &lib]), ("library-first", [&lib, &one])] {
            let out = work.dir.join(format!("not-searched-{who}-{name}.exe"));
            let mut args = options(&out);
            for input in inputs {
                args.push(input.to_string_lossy().into_owned());
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (code, message) = run(program, &args, &log);
            assert_eq!(
                code,
                Some(0),
                "{who} saw a clash with a library searched in the order {name}: {message}"
            );
            assert_eq!(run_image(&out), Some(42), "the {who} {name} image did not run");
        }

        // The library on its own answers nothing, so the entry stays unresolved.
        let out = work.dir.join(format!("library-alone-{who}.exe"));
        let mut args = options(&out);
        args.push(lib.to_string_lossy().into_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} took a library member nothing asked for: {message}");
        assert!(!out.exists(), "{who} wrote an image with no entry: {message}");
    }
}

/// The same library named twice is not a clash: a member is pulled out once, so
/// nothing is defined twice. `lld-link` and mold both link this, measured,
/// because the search takes a member at most once.
#[test]
fn the_same_library_named_twice_is_not_a_clash() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "dupsym") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let lib = work.dir.join("answer.lib");
    assert!(archive(&tools, &lib, &[&work.object("one")]), "the archive could not be written");
    let log = work.dir.join("library-twice.log");
    let libpath = lib.to_string_lossy().into_owned();

    let check = |program: &Path, out: std::path::PathBuf, who: &str| {
        let mut args = options(&out);
        args.push(libpath.clone());
        args.push(libpath.clone());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(0), "{who} refused the same library named twice: {message}");
        assert_eq!(
            run_image(&out),
            Some(42),
            "the {who} image from the twice-named library did not run"
        );
    };
    check(Path::new(env!("CARGO_BIN_EXE_mold-link")), work.dir.join("lib-twice-mold.exe"), "mold");
    match tools.lld_link.as_ref() {
        Some(lld) => {
            let reference = work.dir.join("lib-twice-lld.exe");
            check(lld, reference, "lld-link");
        }
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}
