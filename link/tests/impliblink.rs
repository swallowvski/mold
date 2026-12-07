//! The import library a `/DLL` link hands to its consumers: a later link reads
//! it, and the program that comes out runs against the DLL. `coff/implib.rs`
//! unit-tests the bytes; this walks the file a build system passes to the next
//! target.
//!
//! Pinned below (agreed by `lld-link` and MSVC `link.exe`): a library written
//! through `/IMPLIB:` answers a later link in both directions -- `lld-link`
//! consumes ours and we consume `lld-link`'s -- the library is a COFF archive
//! naming the DLL and the exported name, `/IMPLIB:` on an executable link
//! writes nothing, and a path that cannot be written fails the link.
//!
//! Not asserted, and reported in `COFF_TEST_REPORTS.md`: the name the library
//! gets when `/IMPLIB:` is absent (both references write `<output>.lib`, we
//! write nothing), the default image base a `/DLL` link chooses (both
//! references use `0x180000000`, we use the executable's `0x140000000`, which
//! with `/FIXED` leaves a library a fixed executable cannot load), and the
//! DLL left behind when the library could not be written.
//! Re-inspected on 2026-11-29: what this case reported as a divergence is
//! verified fixed against the reference linkers; see `COFF_TEST_REPORTS.md`.

mod common;

use common::{Tools, Work, run, run_image, tools, work};
use std::path::{Path, PathBuf};

fn linkers(tools: &Tools) -> Vec<(&'static str, PathBuf)> {
    let mut out = vec![("mold", PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        out.push(("lld-link", lld));
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
    out
}

/// Links the DLL, answering with the image and the library it wrote.
fn link_dll(
    program: &Path,
    work: &Work,
    stem: &str,
    implib: Option<&Path>,
    extra: &[&str],
) -> (Option<i32>, PathBuf, Option<PathBuf>, String) {
    let dll = work.dir.join(format!("{stem}.dll"));
    let log = work.dir.join(format!("{stem}-log"));
    let default_lib = work.dir.join(format!("{stem}.lib"));
    let lib = implib.unwrap_or(&default_lib).to_path_buf();
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/NODEFAULTLIB".into(),
        "/DLL".into(),
        "/ENTRY:dllentry".into(),
        "/EXPORT:answer".into(),
    ];
    for value in extra {
        args.push((*value).to_string());
    }
    if let Some(given) = implib {
        args.push(format!("/IMPLIB:{}", given.display()));
    }
    args.push(format!("/OUT:{}", dll.to_string_lossy()));
    args.push(work.object("answer").to_string_lossy().into_owned());
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &owned, &log);
    (code, dll, lib.exists().then_some(lib), message)
}

/// Links a program against `library`.
fn link_consumer(
    program: &Path,
    work: &Work,
    stem: &str,
    library: &Path,
) -> (Option<i32>, PathBuf, String) {
    let exe = work.dir.join(format!("{stem}.exe"));
    let log = work.dir.join(format!("{stem}-log"));
    let args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        format!("/OUT:{}", exe.to_string_lossy()),
        work.object("consumer").to_string_lossy().into_owned(),
        library.to_string_lossy().into_owned(),
    ];
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &owned, &log);
    (code, exe, message)
}

/// A library written by our `/DLL` link answers a later link, and the other way
/// round: whichever linker made the library, whichever linker reads it, the
/// program runs and the exported body answers (段階 FIELD-1B, both directions).
#[test]
fn an_import_library_answers_a_later_link() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "impliblink") else {
        eprintln!("skipped: the impliblink fixtures could not be assembled");
        return;
    };

    let makers = linkers(&tools);
    let mut libraries = Vec::new();
    for (who, program) in &makers {
        let lib = work.dir.join(format!("made-by-{who}.lib"));
        let (code, dll, written, message) =
            link_dll(program, &work, &format!("made-by-{who}"), Some(&lib), &[]);
        assert_eq!(code, Some(0), "{who} failed its DLL link: {message}");
        assert!(dll.exists(), "{who} wrote no DLL: {message}");
        assert!(written.is_some(), "{who} wrote no library at {lib:?}: {message}");
        libraries.push((*who, lib));
    }

    for (maker, lib) in &libraries {
        for (reader, program) in &makers {
            let stem = format!("read-by-{reader}-of-{maker}");
            let (code, exe, message) = link_consumer(program, &work, &stem, lib);
            assert_eq!(
                code,
                Some(0),
                "{reader} could not link against the library {maker} wrote: {message}"
            );
            assert_eq!(
                run_image(&exe),
                Some(42),
                "the program {reader} linked against {maker}'s library did not reach the export"
            );
        }
    }
}

/// The library is a COFF archive that names the DLL it stands for and the name
/// the DLL gives out -- the two things a linker looks for.
#[test]
fn the_library_is_an_archive_naming_the_dll_and_the_export() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "impliblink") else {
        eprintln!("skipped: the impliblink fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        // The path is named here on purpose: the name the library gets when
        // `/IMPLIB:` is absent is the reported divergence, not this test.
        let given = work.dir.join(format!("shape-{who}.lib"));
        let (code, dll, lib, message) =
            link_dll(&program, &work, &format!("shape-{who}"), Some(&given), &[]);
        assert_eq!(code, Some(0), "{who} failed its DLL link: {message}");
        let lib = lib.expect("the library was written");
        let bytes = std::fs::read(&lib).expect("the library could not be read back");
        assert_eq!(&bytes[..8], b"!<arch>\n", "{who} wrote something other than a COFF archive");
        let dll_name =
            dll.file_name().expect("the DLL has a file name").to_string_lossy().into_owned();
        let contains =
            |needle: &str| bytes.windows(needle.len()).any(|window| window == needle.as_bytes());
        assert!(contains(&dll_name), "{who} wrote a library that does not name {dll_name}");
        assert!(contains("answer"), "{who} wrote a library without the exported name");
    }
}

/// `/IMPLIB:` on a link that produces an executable writes no library: the
/// option is taken, and nothing is invented.
#[test]
fn an_implib_option_on_an_executable_link_writes_no_library() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "impliblink") else {
        eprintln!("skipped: the impliblink fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let exe = work.dir.join(format!("exe-{who}.exe"));
        let lib = work.dir.join(format!("exe-{who}.lib"));
        let log = work.dir.join(format!("exe-{who}-log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:answer".into(),
            "/NODEFAULTLIB".into(),
            format!("/IMPLIB:{}", lib.display()),
            format!("/OUT:{}", exe.display()),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who} refused `/IMPLIB:` on an executable: {message}");
        assert!(exe.exists(), "{who} wrote no executable: {message}");
        assert!(!lib.exists(), "{who} wrote a library for an executable");
    }
}

/// A library path that cannot be written fails the link instead of being
/// dropped.
#[test]
fn an_implib_path_that_cannot_be_written_fails_the_link() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "impliblink") else {
        eprintln!("skipped: the impliblink fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let nowhere = work.dir.join("no-such-directory").join("out.lib");
        let (code, _dll, _lib, message) =
            link_dll(&program, &work, &format!("nowhere-{who}"), Some(&nowhere), &[]);
        assert_eq!(code, Some(1), "{who} accepted a library path it could not write: {message}");
        assert!(!nowhere.exists(), "{who} wrote the library after all");
    }
}
