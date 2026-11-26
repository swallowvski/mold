// Stage 2's acceptance in one place: a two-file C++ program that calls the
// SDK and the C runtime, linked against the real CRT libraries and run. The
// libraries are found where a build system would find them, so the test skips
// on a machine without Visual Studio and the SDK.

mod common;

use common::*;
use std::path::Path;

#[test]
fn a_c_program_with_the_static_crt_runs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some((msvc, ucrt, um)) = crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(work) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };

    // `helper.cpp` asks the CRT for memory and releases it; `main.cpp` holds
    // `main`, which the startup code calls. `/ENTRY:mainCRTStartup` is what a
    // console program links with, and the directives inside the objects ask
    // for the same libraries.
    // Measured: `lld-link` under `/NODEFAULTLIB` ignores a `/DEFAULTLIB:` from
    // the command line as well as the hints inside files, so a link that has
    // to work for both linkers names its libraries as inputs. That is also
    // what a build system does when it drives the linker directly.
    let extra = vec!["/ENTRY:mainCRTStartup"];
    let paths = [
        work.object("helper"),
        work.object("main"),
        msvc.join("libcmt.lib"),
        msvc.join("vcruntime.lib"),
        msvc.join("oldnames.lib"),
        ucrt.join("ucrt.lib"),
        um.join("kernel32.lib"),
    ];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    let out = work.dir.join("crt-mold.exe");
    let log = link_ours_extra(&work, &out, &extra, &inputs);
    assert!(out.exists(), "mold-link wrote no image; it said:\n{log}");
    assert!(
        run_image(&out) == Some(42),
        "the CRT program did not finish with 42; linker said:\n{log}"
    );

    // The header has to describe what the image holds: imports, unwind
    // tables, and the range the loader fills with function addresses.
    let (loaded, _) = load(&out);
    for index in [1, 3, 12] {
        assert!(
            loaded.directories.iter().any(|(at, _, _)| *at == index),
            "the image names no data directory {index}: {:?}",
            loaded.directories
        );
    }

    // The reference linker, same inputs and options.
    let reference = work.dir.join("crt-ref.exe");
    if link_reference_optioned(&tools, &work, &reference, &extra, &inputs) {
        assert_eq!(run_image(&reference), Some(42), "lld disagrees");
    }
}

#[test]
fn the_installed_libraries_are_found_without_anything_being_said() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some((_, _, _)) = crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(work) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };

    // What `cargo build` does: the libraries are named as bare stems, there is
    // no `/LIBPATH:` in sight, and the shell says nothing about where the
    // toolchain lives. The linker has to find the installed locations itself.
    let out = work.dir.join("installed.exe");
    let log = work.dir.join("installed.log");
    let args: Vec<String> = vec![
        "/MACHINE:X64".to_owned(),
        "/SUBSYSTEM:CONSOLE".to_owned(),
        "/ENTRY:mainCRTStartup".to_owned(),
        "/DEFAULTLIB:libcmt".to_owned(),
        "/DEFAULTLIB:oldnames".to_owned(),
        "/FIXED".to_owned(),
        format!("/OUT:{}", out.display()),
        work.object("helper").to_string_lossy().into_owned(),
        work.object("main").to_string_lossy().into_owned(),
    ];
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run_env(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        &args,
        &log,
        &work.dir,
        &[("LIB", None), ("LIBPATH", None)],
    );
    assert_eq!(code, Some(0), "the installed libraries were not found: {message}");
    assert_eq!(run_image(&out), Some(42), "the installed-library image did not run");
}
