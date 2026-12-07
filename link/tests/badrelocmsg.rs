//! The reason a refused relocation type carries (`COFF-TEST abs-error.sh`).
//! A number the AMD64 table does not hold is a broken object: the diagnosis
//! must say the table has no type of that number and promise no later stage.
//! A type the table does name -- ABSOLUTE and the section-relative family --
//! is genuinely still to come and keeps the stage-2 sentence. The malformed
//! objects are made by rewriting one field of a real `.obj`, as the report
//! does; no assembler emits them.

mod common;

use common::{options, run, tools, work};
use std::path::Path;

/// The first `.text` relocation record, found through the section headers.
fn first_text_relocation(bytes: &[u8]) -> usize {
    let sections = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
    let optional = u16::from_le_bytes([bytes[16], bytes[17]]) as usize;
    let start = 20 + optional;
    for index in 0..sections {
        let header = start + index * 40;
        if &bytes[header..header + 5] != b".text" {
            continue;
        }
        let count = u16::from_le_bytes([bytes[header + 32], bytes[header + 33]]);
        assert!(count > 0, "the fixture's .text carries no relocations");
        return u32::from_le_bytes(bytes[header + 24..header + 28].try_into().unwrap()) as usize;
    }
    panic!("the fixture has no .text section with relocations");
}

/// The same object with the first `.text` relocation's type rewritten.
fn retyped(source: &Path, name: &str, value: u16) -> std::path::PathBuf {
    let mut bytes = std::fs::read(source).expect("the fixture object could not be read");
    let reloc = first_text_relocation(&bytes);
    bytes[reloc + 8..reloc + 10].copy_from_slice(&value.to_le_bytes());
    let path = source.with_file_name(name);
    std::fs::write(&path, &bytes).expect("the malformed object could not be written");
    path
}

#[test]
fn outside_the_table_blames_the_object_and_named_types_keep_their_promise() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let answer = work.object("answer");
    let log = work.dir.join("bad-type-message.log");

    let link = |bad: &Path, out_name: &str| -> (Option<i32>, String) {
        let out = work.dir.join(out_name);
        let mut args = options(&out);
        for input in [bad, &answer] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run(ours, &args, &log)
    };

    // 0x14 and 0xFFFF: outside the table. The object is to blame, not a
    // missing stage -- and neither the stage sentence nor "not applied yet"
    // may show.
    for (name, value) in [("out14.obj", 0x14u16), ("outffff.obj", 0xFFFF)] {
        let bad = retyped(&work.object("entry"), name, value);
        let exe = format!("{}.exe", name.strip_suffix(".obj").unwrap());
        let (code, message) = link(&bad, &exe);
        assert_eq!(code, Some(1), "mold applied the outside-table type {value:#x}");
        assert!(message.contains(name), "the message did not name the object: {message}");
        assert!(
            message.to_lowercase().contains(&format!("{value:#x}")),
            "the message did not name the type: {message}"
        );
        assert!(
            message.contains("no type of that number"),
            "the message did not blame the table: {message}"
        );
        assert!(
            !message.contains("stage 2") && !message.contains("not applied yet"),
            "the message promised a stage for a number the table does not hold: {message}"
        );
        assert!(!work.dir.join(&exe).exists(), "an image was written anyway");
    }

    // 0x00 ABSOLUTE: named by the table, genuinely still to come. The
    // stage-2 sentence stays, and the words differ from the outside-table
    // case the pass condition asks to tell apart.
    let bad = retyped(&work.object("entry"), "absolute.obj", 0x00);
    let (code, message) = link(&bad, "absolute.exe");
    assert_eq!(code, Some(1), "mold applied ABSOLUTE");
    assert!(message.contains("ABSOLUTE"), "the named type lost its name: {message}");
    assert!(
        message.contains("not applied yet") && message.contains("stage 2"),
        "the named type lost its promise: {message}"
    );
    assert!(!message.contains("no type of that number"), "the two diagnoses merged: {message}");

    // The reference's side, recorded: `lld-link` also refuses 0x14.
    if let Some(lld) = tools.lld_link.as_ref() {
        let bad = retyped(&work.object("entry"), "out14-lld.obj", 0x14);
        let out = work.dir.join("out14-lld.exe");
        let mut args = options(&out);
        for input in [&bad, &answer] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, _) = run(lld, &args, &log);
        assert_eq!(code, Some(1), "the reference accepted the outside-table type");
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}
