//! NUL bytes in response files (`COFF-TEST response-file-nul.sh`). The
//! reference reads them as the terminators and separators the Windows string
//! world makes them: a trailing one falls away, one between two words divides
//! them, one inside a quotation drops out of the name -- and only a fragment
//! no file answers for fails, by that fragment's own name. The linker's own
//! tokenizer took NUL into the name before, and the Win32-conversion
//! complaint (`strings passed to WinAPI cannot contain NULs`) is never what a
//! user should read. Byte forms are written exactly, so UTF-16LE + BOM and
//! UTF-8 + BOM variants join the plain-ASCII ones.

mod common;

use common::{run_image, tools, work};
use std::path::Path;

/// The link up to the response file, with `/OUT` aimed at `exe`.
fn opts(exe: &str, caller: &Path) -> Vec<String> {
    vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        "/FIXED".into(),
        format!("/OUT:{exe}"),
        caller.to_string_lossy().into_owned(),
    ]
}

/// The two real inputs quoted, as the report spells them.
fn quoted_pair(first: &str, second: &str) -> Vec<u8> {
    format!("\"{first}\" \"{second}\"").into_bytes()
}

/// Each spelling that must link: write the bytes, run mold from a directory
/// holding only the response file, and check the image runs 42. The reference
/// is asked the same line so the two stay measured against each other.
#[test]
fn nul_bytes_that_are_not_part_of_a_name_do_not_stop_the_link() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first").to_string_lossy().into_owned();
    let second = work.object("second").to_string_lossy().into_owned();
    let mut pairs: Vec<(&str, Vec<u8>)> = vec![
        ("tail-one", quoted_pair(&first, &second)),
        ("tail-two", quoted_pair(&first, &second)),
        ("between", format!("\"{first}\"\u{0}\"{second}\"").into_bytes()),
        ("in-quote", format!("\"{first}\u{0}\" \"{second}\"").into_bytes()),
    ];
    pairs[0].1.push(0);
    pairs[1].1.extend([0, 0]);
    let mut u16: Vec<u8> = vec![0xff, 0xfe];
    for unit in format!("\"{first}\" \"{second}\"").encode_utf16() {
        u16.extend(unit.to_le_bytes());
    }
    u16.extend([0, 0]);
    pairs.push(("utf16-bom-terminated", u16));
    let mut u8: Vec<u8> = vec![0xef, 0xbb, 0xbf];
    u8.extend(quoted_pair(&first, &second));
    u8.push(0);
    pairs.push(("utf8-bom-terminated", u8));

    for (name, bytes) in &pairs {
        let case = work.dir.join(format!("ok-{name}"));
        std::fs::create_dir_all(&case).expect("the case directory");
        std::fs::write(case.join("case.rsp"), bytes).expect("a response file");
        let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
        let mut args = opts("nul.exe", &caller);
        args.push("@case.rsp".to_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run_in(&case, ours, &args, &case.join("mold.log"));
        assert_eq!(code, Some(0), "mold refused the {name} spelling: {message}");
        assert_eq!(run_image(&case.join("nul.exe")), Some(42), "the {name} image does not run");
        if let Some(lld) = tools.lld_link.as_ref() {
            let case2 = work.dir.join(format!("ok-{name}-lld"));
            std::fs::create_dir_all(&case2).expect("the reference directory");
            std::fs::write(case2.join("case.rsp"), bytes).expect("a response file");
            let (code, message) = run_in(&case2, lld, &args, &case2.join("lld.log"));
            assert_eq!(code, Some(0), "the reference refused the {name} spelling: {message}");
        }
    }
}

/// The spellings that must fail carry failure the ordinary way: exit 1, no
/// image, and no leak of the Win32-conversion complaint about NULs.
#[test]
fn a_fragment_no_file_answers_for_fails_by_its_own_name() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first").to_string_lossy().into_owned();
    let second = work.object("second").to_string_lossy().into_owned();
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));

    // A NUL cutting a name open: the first half opens, the `x` behind it
    // does not exist -- `lld-link` fails the same way on the same bytes.
    let cases: Vec<(&str, Vec<u8>)> =
        vec![("mid-name", format!("{first}\u{0}x {second}").into_bytes()), ("nul-only", vec![0])];
    for (name, bytes) in &cases {
        let case = work.dir.join(format!("fail-{name}"));
        std::fs::create_dir_all(&case).expect("the case directory");
        std::fs::write(case.join("case.rsp"), bytes).expect("a response file");
        let mut args = opts("nul.exe", &caller);
        args.push("@case.rsp".to_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run_in(&case, ours, &args, &case.join("mold.log"));
        assert_eq!(code, Some(1), "mold linked the {name} spelling anyway");
        assert!(!case.join("nul.exe").exists(), "{name} wrote an image anyway");
        assert!(
            !message.contains("WinAPI") && !message.contains("NUL"),
            "mold answered {name} with the Win32-conversion complaint: {message}"
        );
    }
}

/// Runs from `cwd` with the outputs kept in files, the way the confined test
/// process needs (the shared `run` inherits the harness directory).
fn run_in(cwd: &Path, program: &Path, args: &[&str], log: &Path) -> (Option<i32>, String) {
    let status = std::process::Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(
            std::fs::File::create(log).expect("create the stderr log"),
        ))
        .status()
        .expect("the tool ran");
    (status.code(), std::fs::read_to_string(log).unwrap_or_default())
}
