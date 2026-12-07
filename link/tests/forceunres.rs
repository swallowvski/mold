//! Forced unresolved references leave zero fields and warn.

mod common;

use common::{load, options, run, tools, work};
use std::path::Path;

#[test]
fn force_unresolved_zeroes_references_and_keeps_multiple_separate() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let rel32 = work(&tools, "rel32").expect("assemble rel32 fixtures");
    let duplicates = work(&tools, "dupsym").expect("assemble dupsym fixtures");
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let entry = rel32.object("entry");
    let one = duplicates.object("one");
    let two = duplicates.object("two");
    let link = |program: &Path, name: &str, extra: &[&str], inputs: &[&Path]| {
        let out = rel32.dir.join(format!("{name}.exe"));
        let mut args = options(&out);
        args.extend(extra.iter().map(|s| (*s).to_owned()));
        args.extend(inputs.iter().map(|p| p.to_string_lossy().into_owned()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &rel32.dir.join(format!("{name}.log")));
        (out, code, message)
    };
    for (name, option) in [
        ("unresolved", "/FORCE:UNRESOLVED"),
        ("lowercase", "/FORCE:unresolved"),
        ("bare", "/FORCE"),
    ] {
        let (out, code, message) = link(ours, name, &[option], &[&entry]);
        assert_eq!(code, Some(0), "{option}: {message}");
        assert!(out.exists());
        assert!(
            message.contains("warning:") && message.contains("undefined symbol: answer"),
            "{message}"
        );
        let (loaded, bytes) = load(&out);
        let text = loaded.section_bytes(&bytes, b".text");
        assert_eq!(&text[..5], &[0xe9, 0, 0, 0, 0]);
    }
    if let Some(lld) = tools.lld_link.as_ref() {
        let (out, code, message) = link(lld, "reference", &["/FORCE:UNRESOLVED"], &[&entry]);
        assert_eq!(code, Some(0), "{message}");
        assert!(out.exists());
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
    let (out, code, message) = link(ours, "multiple-only", &["/FORCE:MULTIPLE"], &[&entry]);
    assert_eq!(code, Some(1), "{message}");
    assert!(message.contains("undefined symbol: answer"), "{message}");
    assert!(!out.exists());
    for (name, inputs) in [
        ("both-duplicates", vec![one.as_path(), two.as_path()]),
        ("both-unresolved", vec![entry.as_path()]),
    ] {
        let (out, code, message) =
            link(ours, name, &["/FORCE:UNRESOLVED", "/FORCE:MULTIPLE"], &inputs);
        assert_eq!(code, Some(0), "{message}");
        assert!(out.exists());
    }
    for (name, option, warning) in [
        ("entry", "/ENTRY:missing", "/ENTRY:missing: no input object or import defines it"),
        ("include", "/INCLUDE:missing", "undefined symbol: missing, asked for by /INCLUDE"),
        (
            "export",
            "/EXPORT:missing",
            "export missing: no input object or import defines it; its slot stays empty",
        ),
    ] {
        let (out, code, message) = link(ours, name, &["/FORCE:UNRESOLVED", option], &[&one]);
        assert_eq!(code, Some(0), "{message}");
        assert!(out.exists());
        assert!(message.contains("warning:") && message.contains(warning), "{message}");
        if name == "entry" {
            assert_eq!(load(&out).0.entry_rva, 0);
        }
    }
    let (out, code, message) = link(ours, "wx", &["/FORCE:UNRESOLVED", "/WX"], &[&entry]);
    assert_eq!(code, Some(1), "{message}");
    assert!(
        message.contains("error:") && message.contains("undefined symbol: answer"),
        "{message}"
    );
    assert!(!out.exists());
    for word in ["MAYBE", "UNRESOLVEDDEF"] {
        let option = format!("/FORCE:{word}");
        let (out, code, message) = link(ours, word, &[&option], &[&entry]);
        assert_eq!(code, Some(1), "{message}");
        assert!(message.contains(word), "{message}");
        assert!(!out.exists());
    }
}
