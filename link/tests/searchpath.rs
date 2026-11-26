//! Where a library is looked for: `/LIBPATH:`, then `LIB`, and a bare name
//! given as an input goes through the same search. Measured against
//! `lld-link`: with `LIB` set to a directory holding nothing it cannot find the
//! CRT, with `LIB` set to the real ones it can without any `/LIBPATH:`, and a
//! positional `kernel32.lib` is found through the search too.

mod common;

use common::{archive, options, run_env, run_image, tools, work};
use std::path::Path;

#[test]
fn a_bare_library_name_is_found_through_the_search_path() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };

    // The library is written somewhere that is not the working directory.
    let dir = work.dir.join("somewhere");
    std::fs::create_dir_all(&dir).expect("a directory for the library");
    let library = dir.join("things.lib");
    if !archive(&tools, &library, &[&work.object("answer")]) {
        eprintln!("skipped: no archiver to make a .lib with");
        return;
    }

    let entry = work.object("entry");
    let out = work.dir.join("searched.exe");
    let log = work.dir.join("searched.log");
    let mut args = options(&out);
    args.extend([
        format!("/LIBPATH:{}", dir.display()),
        "things.lib".to_owned(),
        entry.to_string_lossy().into_owned(),
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run_env(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        &args,
        &log,
        &work.dir,
        &[("LIB", None)],
    );
    assert_eq!(code, Some(0), "a searched library was not found: {message}");
    assert_eq!(run_image(&out), Some(42), "the searched library did not answer");
}

#[test]
fn the_library_environment_variable_is_part_of_the_search() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let dir = work.dir.join("envpath");
    std::fs::create_dir_all(&dir).expect("a directory for the library");
    let library = dir.join("things.lib");
    if !archive(&tools, &library, &[&work.object("answer")]) {
        eprintln!("skipped: no archiver to make a .lib with");
        return;
    }

    let entry = work.object("entry");
    let out = work.dir.join("from-env.exe");
    let log = work.dir.join("from-env.log");
    let mut args = options(&out);
    args.extend(["things.lib".to_owned(), entry.to_string_lossy().into_owned()]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();

    // Named only through `LIB`, with no `/LIBPATH:` anywhere.
    let (code, message) = run_env(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        &args,
        &log,
        &work.dir,
        &[("LIB", Some(dir.as_path()))],
    );
    assert_eq!(code, Some(0), "LIB was not searched: {message}");
    assert_eq!(run_image(&out), Some(42), "the library found through LIB did not answer");

    // And with nothing named, the failure says what was searched.
    let missing = work.dir.join("missing.exe");
    let missing_log = work.dir.join("missing.log");
    let mut args = options(&missing);
    args.extend(["things.lib".to_owned(), entry.to_string_lossy().into_owned()]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run_env(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        &args,
        &missing_log,
        &work.dir,
        &[("LIB", None)],
    );
    assert_eq!(code, Some(1), "an unsearchable name was accepted");
    assert!(message.contains("things.lib"), "{message}");
    assert!(message.contains("current directory"), "{message}");
    assert!(!missing.exists(), "an image was written anyway");
}
