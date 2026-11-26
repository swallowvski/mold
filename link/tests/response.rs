//! A response file, the way a build system hands the linker a long command
//! line: everything, including the output name, written into one `@file`.

mod common;

use common::{link_ours, load, run, run_image, tools, work};
use std::path::Path;

#[test]
fn a_response_file_links_to_the_same_image_as_the_command_line() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let entry = work.object("entry");
    let answer = work.object("answer");

    // The same link spelled out on the command line, to compare against.
    let direct = work.dir.join("direct.exe");
    link_ours(&work, &direct, &[&entry, &answer]);

    // Written as a build system writes it: one option per line, and names
    // quoted in case the path holds a space.
    let out = work.dir.join("from-rsp.exe");
    let rsp = work.dir.join("link.rsp");
    let text = format!(
        "/MACHINE:X64\r\n/SUBSYSTEM:CONSOLE\r\n/ENTRY:entry\r\n/NODEFAULTLIB\r\n/FIXED\r\n\
         /OUT:\"{}\"\r\n\"{}\"\r\n\"{}\"\r\n",
        out.display(),
        entry.display(),
        answer.display()
    );
    std::fs::write(&rsp, text).expect("a response file");

    let log = work.dir.join("rsp.log");
    let only = format!("@{}", rsp.display());
    let (code, message) =
        run(Path::new(env!("CARGO_BIN_EXE_mold-link")), std::slice::from_ref(&only.as_str()), &log);
    assert_eq!(code, Some(0), "a link from a response file: {message}");
    assert_eq!(run_image(&out), Some(42), "the response-file image did not run");

    // Nothing about the link changed because the arguments came from a file.
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&direct).unwrap(),
        "the same link written as a response file came out different"
    );

    // `lld-link` reads the same file and agrees about the outcome.
    let reference = work.dir.join("lld-rsp.exe");
    let reference_rsp = work.dir.join("lld.rsp");
    std::fs::write(
        &reference_rsp,
        format!(
            "/MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:entry /NODEFAULTLIB /FIXED \
             /OUT:\"{}\" \"{}\" \"{}\"",
            reference.display(),
            entry.display(),
            answer.display()
        ),
    )
    .expect("a response file");
    let only = format!("@{}", reference_rsp.display());
    let code = match tools.lld_link.as_ref() {
        Some(lld) => run(lld, std::slice::from_ref(&only.as_str()), &log).0,
        None => None,
    };
    if code == Some(0) {
        assert_eq!(run_image(&reference), Some(42));
        let (ours, _) = load(&out);
        let (theirs, _) = load(&reference);
        common::assert_loader_fields(&ours, &theirs);
    }
}

#[test]
fn a_response_file_that_cannot_be_read_names_itself() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let out = work.dir.join("missing.exe");
    let log = work.dir.join("missing.log");
    let args: Vec<&str> = vec![
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:entry",
        "/NODEFAULTLIB",
        "/FIXED",
        "/OUT:missing.exe",
        "@nowhere.rsp",
    ];
    let (code, message) = run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &log);
    assert_eq!(code, Some(1), "a missing response file was accepted");
    assert!(message.contains("nowhere.rsp"), "{message}");
    assert!(!out.exists(), "an output image was written anyway");
}
