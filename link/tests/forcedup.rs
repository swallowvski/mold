//! The same object listed twice, and `/FORCE` (`COFF-TEST duplicate-error.sh`).
//! CMake and MSBuild write one object into a link twice now and then -- twice
//! relatively, relatively and absolutely, in different cases, behind a `.\`,
//! in two lines of one response file or through nested ones -- and
//! `lld-link` reads the file once and links. The clash of two real
//! definitions is another matter: it stays a failure unless `/FORCE` stands,
//! which turns it into a warning and keeps the first definition.

mod common;

use common::{run_image, tools, work};
use std::path::Path;

fn run_from(cwd: &Path, program: &Path, args: &[&str], log: &Path) -> (Option<i32>, String) {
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

#[test]
fn the_same_object_listed_twice_is_read_once() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "dupsym") else {
        eprintln!("skipped: the dupsym fixtures could not be assembled");
        return;
    };
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let abs = work.object("one");
    let abs = abs.to_string_lossy().into_owned();

    // One response file holding the name twice, and a nested pair, the way
    // the report spells them.
    std::fs::write(work.dir.join("dup.rsp"), format!("\"{abs}\" \"{abs}\"\n")).expect("a rsp");
    std::fs::write(work.dir.join("inner.rsp"), "one.obj\n").expect("an inner rsp");
    std::fs::write(work.dir.join("nest.rsp"), "@inner.rsp \"one.obj\"\n").expect("a nested rsp");

    let spellings: [(&str, &[&str]); 6] = [
        ("rel-twice", &["one.obj", "one.obj"]),
        ("rel-abs", &["one.obj", abs.as_str()]),
        ("case", &["one.obj", "ONE.OBJ"]),
        ("dot", &[".\\one.obj", "one.obj"]),
        ("rsp-two-lines", &["@dup.rsp"]),
        ("rsp-nested", &["@nest.rsp"]),
    ];
    for (name, extra) in spellings {
        let out = format!("dup-{name}.exe");
        let mut args: Vec<&str> =
            vec!["/MACHINE:X64", "/SUBSYSTEM:CONSOLE", "/ENTRY:entry", "/NODEFAULTLIB", "/FIXED"];
        args.push(Box::leak(format!("/OUT:{out}").into_boxed_str()));
        args.extend_from_slice(extra);
        let (code, message) = run_from(&work.dir, ours, &args, &work.dir.join("mold.log"));
        assert_eq!(code, Some(0), "mold refused the {name} spelling: {message}");
        assert_eq!(run_image(&work.dir.join(&out)), Some(42), "the {name} image does not run");
    }

    // The reference's side of the same line.
    if let Some(lld) = tools.lld_link.as_ref() {
        for (name, extra) in [("rel-twice", spellings[0].1), ("rsp-two-lines", spellings[4].1)] {
            let out = format!("dup-{name}-lld.exe");
            let mut args: Vec<&str> = vec![
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:entry",
                "/NODEFAULTLIB",
                "/FIXED",
            ];
            args.push(Box::leak(format!("/OUT:{out}").into_boxed_str()));
            args.extend_from_slice(extra);
            let (code, message) = run_from(&work.dir, lld, &args, &work.dir.join("lld.log"));
            assert_eq!(code, Some(0), "the reference refused the {name} spelling: {message}");
        }
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}

#[test]
fn force_links_two_definitions_with_a_warning() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "dupsym") else {
        eprintln!("skipped: the dupsym fixtures could not be assembled");
        return;
    };
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let one = work.object("one");
    let one = one.to_string_lossy().into_owned();
    let two = work.object("two");
    let two = two.to_string_lossy().into_owned();

    let link = |extra: &str, out: &str, log: &str| -> (Option<i32>, String) {
        let mut args: Vec<&str> =
            vec!["/MACHINE:X64", "/SUBSYSTEM:CONSOLE", "/ENTRY:entry", "/NODEFAULTLIB", "/FIXED"];
        args.push(Box::leak(format!("/OUT:{out}").into_boxed_str()));
        args.push(extra);
        args.push(one.as_str());
        args.push(two.as_str());
        run_from(&work.dir, ours, &args, &work.dir.join(log))
    };

    // Asked, twice over: the clash warns and the link stands on the first
    // definition.
    for (option, out, log) in [
        ("/FORCE", "force-bare.exe", "force-bare.log"),
        ("/FORCE:MULTIPLE", "force.exe", "force.log"),
    ] {
        let (code, message) = link(option, out, log);
        assert_eq!(code, Some(0), "mold refused `{option}`: {message}");
        assert!(
            message.contains("dup is defined by both") && message.contains("kept"),
            "`{option}` linked without naming the clash: {message}"
        );
        assert_eq!(run_image(&work.dir.join(out)), Some(42), "the `{option}` image does not run");
    }

    // Unresolved references and duplicate definitions are forced separately.
    let (code, message) = link("/FORCE:UNRESOLVED", "force-unres.exe", "force-unres.log");
    assert_eq!(code, Some(1), "UNRESOLVED allowed the clash through: {message}");
    assert!(!work.dir.join("force-unres.exe").exists());
    let (code, message) = link("/FORCE:UNRESOLVEDDEF", "force-invalid.exe", "force-invalid.log");
    assert_eq!(code, Some(1), "UNRESOLVEDDEF was accepted: {message}");
    assert!(message.contains("/FORCE:UNRESOLVEDDEF"), "{message}");
    assert!(!work.dir.join("force-invalid.exe").exists());

    // The reference's side: warning, exit 0, image runs.
    if let Some(lld) = tools.lld_link.as_ref() {
        let out = work.dir.join("force-lld.exe");
        let mut args: Vec<&str> =
            vec!["/MACHINE:X64", "/SUBSYSTEM:CONSOLE", "/ENTRY:entry", "/NODEFAULTLIB", "/FIXED"];
        args.push(Box::leak(format!("/OUT:{}", out.to_string_lossy()).into_boxed_str()));
        args.push("/FORCE:MULTIPLE");
        args.push(one.as_str());
        args.push(two.as_str());
        let (code, message) = run_from(&work.dir, lld, &args, &work.dir.join("force-lld.log"));
        assert_eq!(code, Some(0), "the reference refused `/FORCE:MULTIPLE`: {message}");
        assert!(message.contains("duplicate symbol"), "the reference kept quiet: {message}");
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}
