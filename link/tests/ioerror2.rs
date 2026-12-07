//! The reason half of `COFF-TEST io-error.sh`: a diagnostic for an input the
//! link cannot open carries what the operating system answered, right behind
//! the path -- `tests/elf/io-error.sh` ("An I/O error is reported with the
//! text strerror gives for it"), and `lld-link` puts `no such file or
//! directory` on its own line. The message text speaks the machine's locale,
//! so what the tests pin is the path, the `(os error N)` number that needs no
//! translating, and the fact that a different failure answers a different
//! number.

mod common;

use common::{options, run, run_image, tools, work};
use std::path::Path;

#[test]
fn a_missing_input_reports_the_os_reason_behind_its_path() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let log = work.dir.join("reason.log");

    // An object a clean build has not made yet: ERROR_FILE_NOT_FOUND (2).
    let out = work.dir.join("reason-missing.exe");
    let gone = work.dir.join("not-built-yet.obj");
    let mut args = options(&out);
    args.push(gone.to_string_lossy().into_owned());
    for name in ["caller", "first", "second"] {
        args.push(work.object(name).to_string_lossy().into_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(ours, &args, &log);
    assert_eq!(code, Some(1), "a missing input was linked anyway: {message}");
    assert!(message.contains("not-built-yet.obj"), "the input is not named: {message}");
    assert!(message.contains("(os error 2)"), "the OS reason did not ride along: {message}");
    assert!(!out.exists(), "an image was written anyway: {message}");

    // The same name hanging under a directory that was never made answers
    // ERROR_PATH_NOT_FOUND (3): the number follows the failure, not the word.
    let out = work.dir.join("reason-nodir.exe");
    let deep = work.dir.join("no-such-directory").join("gone.obj");
    let mut args = options(&out);
    args.push(deep.to_string_lossy().into_owned());
    for name in ["caller", "first", "second"] {
        args.push(work.object(name).to_string_lossy().into_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(ours, &args, &log);
    assert_eq!(code, Some(1), "an input under a missing directory was linked anyway");
    assert!(message.contains("gone.obj"), "the input is not named: {message}");
    assert!(message.contains("(os error 3)"), "the OS reason did not ride along: {message}");
    assert!(!out.exists(), "an image was written anyway: {message}");

    // The reference line, for the record: `lld-link` answers the same miss
    // with words instead of the number, and both fail the same way.
    if let Some(lld) = tools.lld_link.as_ref() {
        let out = work.dir.join("reason-lld.exe");
        let mut args = options(&out);
        args.push(gone.to_string_lossy().into_owned());
        for name in ["caller", "first", "second"] {
            args.push(work.object(name).to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(lld, &args, &log);
        assert_eq!(code, Some(1), "the reference linked a missing input: {message}");
        assert!(
            message.contains("no such file or directory"),
            "the reference did not give its reason: {message}"
        );
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}

/// A link that opens all its inputs keeps working exactly as before: the
/// reason rides only on the failure path.
#[test]
fn the_reason_change_leaves_the_plain_link_running() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let out = work.dir.join("plain-after-reason.exe");
    let mut args = options(&out);
    for name in ["caller", "first", "second"] {
        args.push(work.object(name).to_string_lossy().into_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(ours, &args, &work.dir.join("plain.log"));
    assert_eq!(code, Some(0), "the plain link broke: {message}");
    assert_eq!(run_image(&out), Some(42), "the plain image does not run");
}
