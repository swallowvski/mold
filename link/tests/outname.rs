//! Where the image goes when the command line does not say (`COFF-TEST
//! option-without-argument.sh`). Both references derive the output name from
//! the first input -- its file name, last extension dropped, `.exe` (`.dll`
//! for a `/DLL`) into the directory the linker runs from -- because `link.exe`
//! has always done it and Cargo's linker call may omit `/OUT` entirely.
//! Pinned below: the default name of an unsaid `/OUT` matches the reference
//! and the image runs, a `/DLL` answers `.dll`, and the *written* empty
//! `/OUT:` stays refused here (the references disagree: `link.exe` calls it a
//! missing argument, `lld-link` falls back to the default name -- the
//! refusal side was kept and reported).

mod common;

use common::{Work, run_image, tools, work};
use std::path::Path;
use std::process::{Command, Stdio};

/// Runs a linker from `cwd` -- the default name lands in the running
/// directory, so the process must start in the case directory. The confined
/// test process may not open pipes, so the output rides in a file, the same
/// way the shared `run` keeps it.
fn run_from(cwd: &Path, program: &Path, args: &[String], log: &Path) -> (Option<i32>, String) {
    let status = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(log).expect("create the stderr log")))
        .status()
        .expect("the tool ran");
    (status.code(), std::fs::read_to_string(log).unwrap_or_default())
}

/// The link's options up to the inputs, exactly as the report spells them,
/// with no `/OUT` anywhere.
fn base_opts() -> Vec<String> {
    vec![
        "/MACHINE:X64".to_owned(),
        "/SUBSYSTEM:CONSOLE".to_owned(),
        "/ENTRY:entry".to_owned(),
        "/NODEFAULTLIB".to_owned(),
        "/FIXED".to_owned(),
    ]
}

/// The three `rspinputs` objects as absolute paths (the report passes them
/// resolved; the default name must still be the bare file name).
fn inputs(work: &Work) -> Vec<String> {
    ["caller", "first", "second"]
        .iter()
        .map(|n| work.object(n).to_string_lossy().into_owned())
        .collect()
}

/// `/OUT` unsaid: the first input names the image, in the running directory,
/// and the program answers 42 -- the reference does the same on the same
/// command line.
#[test]
fn an_unsaid_out_writes_the_default_name_and_the_image_runs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the rspinputs fixtures could not be assembled");
        return;
    };
    let programs: Vec<(&str, std::path::PathBuf)> =
        std::iter::once(("ours", std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"))))
            .chain(tools.lld_link.clone().map(|lld| ("reference", lld)))
            .collect();
    for (who, program) in programs {
        let case = work.dir.join(format!("unsaid-{who}"));
        std::fs::create_dir_all(&case).expect("the case directory");
        let mut args = base_opts();
        args.extend(inputs(&work));
        let (code, message) = run_from(&case, &program, &args, &case.join("link-log"));
        assert_eq!(code, Some(0), "{who}: the unsaid `/OUT` was refused: {message}");
        let exe = case.join("caller.exe");
        assert!(exe.is_file(), "{who}: `caller.exe` did not appear in the running directory");
        assert_eq!(run_image(&exe), Some(42), "{who}: the default-named image does not run");
    }
}

/// A `/DLL` whose output was never said answers `.dll`, the way the
/// reference does on the same command line.
#[test]
fn an_unsaid_dll_names_itself_after_its_first_input_with_dll() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "impliblink") else {
        eprintln!("skipped: the impliblink fixtures could not be assembled");
        return;
    };
    let programs: Vec<(&str, std::path::PathBuf)> =
        std::iter::once(("ours", std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"))))
            .chain(tools.lld_link.clone().map(|lld| ("reference", lld)))
            .collect();
    for (who, program) in programs {
        let case = work.dir.join(format!("unsaid-dll-{who}"));
        std::fs::create_dir_all(&case).expect("the case directory");
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/NODEFAULTLIB".into(),
            "/DLL".into(),
            "/ENTRY:dllentry".into(),
            "/EXPORT:answer".into(),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let (code, message) = run_from(&case, &program, &args, &case.join("link-log"));
        assert_eq!(code, Some(0), "{who}: the unsaid `/OUT` on a `/DLL` was refused: {message}");
        assert!(
            case.join("answer.dll").is_file(),
            "{who}: `answer.dll` did not appear in the running directory"
        );
    }
}

/// `/OUT:` written with no name is the mistake `link.exe` calls it: refused,
/// nothing written. `lld-link` answers the default name here instead -- the
/// references disagree, and this linker keeps the refusal (reported with the
/// measurement).
#[test]
fn an_out_option_written_without_a_name_is_refused_and_writes_nothing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the rspinputs fixtures could not be assembled");
        return;
    };
    let ours = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let case = work.dir.join("empty-out");
    std::fs::create_dir_all(&case).expect("the case directory");
    let mut args = base_opts();
    args.push("/OUT:".to_owned());
    args.extend(inputs(&work));
    let (code, message) = run_from(&case, &ours, &args, &case.join("link-log"));
    assert_eq!(code, Some(1), "the empty `/OUT:` was accepted: {message}");
    assert!(message.contains("/OUT"), "the option is not named: {message}");
    assert!(!case.join("caller.exe").exists(), "an image was written anyway");
    // The reference's own line, recorded so the divergence stays measured.
    if let Some(lld) = tools.lld_link.clone() {
        let case = work.dir.join("empty-out-reference");
        std::fs::create_dir_all(&case).expect("the case directory");
        let (code, _) = run_from(&case, &lld, &args, &case.join("link-log"));
        assert_eq!(code, Some(0), "the reference refused what we record");
        assert!(case.join("caller.exe").is_file(), "the reference did not default the name");
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}
