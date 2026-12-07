//! How an image is aligned in memory and in the file. `/ALIGN:` chooses both,
//! and the writer takes the pair internally; what is measured here is the
//! arrangement every linker produces without being told.
//!
//! Pinned below (agreed by `lld-link`): an image asks for the conventional pair
//! -- `SectionAlignment` 0x1000 and `FileAlignment` 0x200 -- and keeps to it,
//! every section address a multiple of the first, every file offset and the
//! header size a multiple of the second, the image size a multiple of the
//! first, and it runs; a DLL at that pair answers a later link.
//!
//! Verified fixed on 2026-11-29 and pinned in `postfix.rs`: `/ALIGN:<value>` is
//! honoured in hexadecimal and decimal, the second value of a `<sa>,<fa>` pair is
//! ignored the way both references ignore it, and a value a section cannot meet
//! is refused by naming the section and its own request -- the `link.exe` side,
//! since `lld-link` writes an image the OS cannot start for `/ALIGN:1`.

mod common;

use common::{Tools, run, run_image, tools, work};
use std::path::Path;

/// The two alignments and the sizes a reader checks them against.
struct Alignments {
    section: u32,
    file: u32,
    headers: u32,
    image: u32,
    sections: Vec<(String, u32, u32, u32)>,
}

fn read_alignments(path: &Path) -> Alignments {
    let bytes = std::fs::read(path).expect("the image could not be read back");
    let at =
        usize::try_from(u32::from_le_bytes(bytes[0x3C..0x40].try_into().expect("the PE pointer")))
            .expect("the PE pointer is out of range");
    let opt = at + 24;
    let u32_at = |offset: usize| u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    let sections_at = at
        + 24
        + usize::from(u16::from_le_bytes(
            bytes[at + 20..at + 22].try_into().expect("the header size"),
        ));
    let count = usize::from(u16::from_le_bytes(
        bytes[at + 6..at + 8].try_into().expect("the section count"),
    ));
    let mut sections = Vec::with_capacity(count);
    for index in 0..count {
        let head = sections_at + index * 40;
        let name = bytes[head..head + 8]
            .iter()
            .take_while(|byte| **byte != 0)
            .map(|byte| *byte as char)
            .collect::<String>();
        sections.push((name, u32_at(head + 12), u32_at(head + 16), u32_at(head + 20)));
    }
    Alignments {
        section: u32_at(opt + 32),
        file: u32_at(opt + 36),
        headers: u32_at(opt + 60),
        image: u32_at(opt + 56),
        sections,
    }
}

/// The arrangement the headers advertise and the one the bytes show have to be
/// the same story, or the loader tells a different one.
fn alignment_violations(who: &str, path: &Path, min_sections: usize) -> Vec<String> {
    let found = read_alignments(path);
    assert_eq!(found.section, 0x1000, "{who} did not use 0x1000 for SectionAlignment");
    assert_eq!(found.file, 0x200, "{who} did not use 0x200 for FileAlignment");
    assert!(
        found.sections.len() >= min_sections,
        "{who} placed {} sections where at least {min_sections} were expected",
        found.sections.len()
    );
    let mut bad = Vec::new();
    for (name, address, raw_size, raw_pointer) in &found.sections {
        if address % found.section != 0 {
            bad.push(format!("{name} sits at {address:#x}, not a multiple of SectionAlignment"));
        }
        if *raw_size != 0 && raw_pointer % found.file != 0 {
            bad.push(format!(
                "{name} has file bytes at {raw_pointer:#x}, not a multiple of FileAlignment"
            ));
        }
    }
    if found.headers % found.file != 0 {
        bad.push(format!("SizeOfHeaders {} is not a multiple of FileAlignment", found.headers));
    }
    if found.image % found.section != 0 {
        bad.push(format!("SizeOfImage {} is not a multiple of SectionAlignment", found.image));
    }
    bad
}

fn mold_and_lld(tools: &Tools) -> Vec<(&'static str, std::path::PathBuf)> {
    let mut out = vec![("mold", std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        out.push(("lld-link", lld));
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
    out
}

/// An executable keeps to the alignment pair it advertises, and runs.
#[test]
fn an_executable_keeps_to_the_alignment_pair_it_advertises() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let exe = work.dir.join(format!("align-{who}.exe"));
        let log = work.dir.join(format!("align-{who}-log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:entry".into(),
            "/NODEFAULTLIB".into(),
            "/FIXED".into(),
            format!("/OUT:{}", exe.to_string_lossy()),
            work.object("entry").to_string_lossy().into_owned(),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who} failed the link: {message}");
        assert_eq!(alignment_violations(who, &exe, 1), Vec::<String>::new());
        assert_eq!(run_image(&exe), Some(42), "the image does not run");
    }
}

/// A DLL aligned the same way answers a later link, so the arrangement holds
/// for the image a consumer reads as well.
#[test]
fn a_dll_at_the_conventional_alignment_answers_its_consumers() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "impliblink") else {
        eprintln!("skipped: the impliblink fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let dll = work.dir.join(format!("align-dll-{who}.dll"));
        let lib = work.dir.join(format!("align-dll-{who}.lib"));
        let log = work.dir.join(format!("align-dll-{who}-log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/NODEFAULTLIB".into(),
            "/DLL".into(),
            "/ENTRY:dllentry".into(),
            "/EXPORT:answer".into(),
            format!("/IMPLIB:{}", lib.to_string_lossy()),
            format!("/OUT:{}", dll.to_string_lossy()),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who} failed the DLL link: {message}");
        assert_eq!(alignment_violations(who, &dll, 2), Vec::<String>::new());

        let exe = work.dir.join(format!("align-use-{who}.exe"));
        let use_log = work.dir.join(format!("align-use-{who}-log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:entry".into(),
            "/NODEFAULTLIB".into(),
            format!("/OUT:{}", exe.to_string_lossy()),
            work.object("consumer").to_string_lossy().into_owned(),
            lib.to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) =
            run(&std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link")), &owned, &use_log);
        assert_eq!(code, Some(0), "the consumer could not link: {message}");
        assert_eq!(
            run_image(&exe),
            Some(42),
            "the program against {who}'s DLL did not reach the export"
        );
    }
}
