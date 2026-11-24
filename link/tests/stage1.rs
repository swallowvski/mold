//! Stage 1's integrated check: the same inputs through mold-link and
//! through `lld-link`, then the two images put side by side and run.
//!
//! The comparison is field by field rather than byte by byte, as the plan
//! requires: two correct linkers may place the same chunk at different
//! addresses, so the images differ while both are right. What must agree is
//! what the loader reads -- machine, magic, subsystem, alignments, the size
//! of the headers -- and what must hold in each image on its own is that the
//! branch the object asked for lands on the code it was meant to reach.

mod common;

use std::path::{Path, PathBuf};

use common::*;
use mold_coff::coff::*;

/// Follows the `jmp` the object asked for and returns the bytes it lands
/// on: the check that a relocation reached its symbol, whatever address the
/// linker happened to choose for it.
fn branch_target(bytes: &[u8], text_rva: u32, text_offset: u32) -> Vec<u8> {
    let at = text_offset as usize;
    assert_eq!(bytes[at], 0xe9, "the link did not keep the jmp opcode");
    let displacement =
        i32::from_le_bytes([bytes[at + 1], bytes[at + 2], bytes[at + 3], bytes[at + 4]]) as i64;
    // Relative to the byte after the field, in RVA space, then back to the
    // file for the same section.
    let target_rva = text_rva as i64 + 5 + displacement;
    let at = text_offset as usize + (target_rva - text_rva as i64) as usize;
    bytes[at..at + 6].to_vec()
}

/// The `.text` of an image: its address, its place in the file, its flags.
fn text(loaded: &Loaded) -> (u32, u32, u32) {
    let section = loaded
        .sections
        .iter()
        .find(|section| section.0 == b".text".as_slice())
        .expect("the image has no .text");
    (section.1, section.2, section.3)
}

#[test]
fn stage_one_links_where_lld_links() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the stage-1 fixtures could not be assembled");
        return;
    };
    let inputs = [work.object("entry"), work.object("answer")];
    let inputs: Vec<&Path> = inputs.iter().map(PathBuf::as_path).collect();

    let ours = work.dir.join("mold.exe");
    link_ours(&work, &ours, &inputs);

    let (ours_loaded, ours_bytes) = load(&ours);
    assert_eq!(ours_loaded.machine, IMAGE_FILE_MACHINE_AMD64);
    assert_eq!(ours_loaded.magic, 0x20b, "the output is not PE32+");
    assert_eq!(ours_loaded.subsystem, IMAGE_SUBSYSTEM_WINDOWS_CUI);
    let (text_rva, text_offset, text_flags) = text(&ours_loaded);
    assert_ne!(text_flags & IMAGE_SCN_MEM_EXECUTE, 0, ".text is not executable");
    assert_eq!(
        branch_target(&ours_bytes, text_rva, text_offset),
        vec![0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3],
        "the jmp did not land on answer"
    );

    let reference = work.dir.join("ref.exe");
    if link_reference(&tools, &work, &reference, &inputs) {
        let (reference_loaded, reference_bytes) = load(&reference);
        assert_loader_fields(&ours_loaded, &reference_loaded);
        // The reference may place the chunk elsewhere; the branch still has
        // to reach the same code there.
        let (ref_rva, ref_offset, _) = text(&reference_loaded);
        assert_eq!(
            branch_target(&reference_bytes, ref_rva, ref_offset),
            vec![0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3],
            "the reference link disagrees with this check"
        );
    }

    if let Some(readobj) = &tools.readobj {
        let report = work.dir.join("readobj.txt");
        let status = std::process::Command::new(readobj)
            .args(["--file-headers", "--section-headers"])
            .arg(&ours)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(
                std::fs::File::create(&report).expect("create the readobj report"),
            ))
            .stderr(std::process::Stdio::null())
            .status()
            .expect("llvm-readobj started");
        if status.success() {
            let text = std::fs::read_to_string(&report).unwrap_or_default();
            for expected in
                ["IMAGE_FILE_MACHINE_AMD64", "Magic: 0x20B", "IMAGE_SUBSYSTEM_WINDOWS_CUI"]
            {
                assert!(text.contains(expected), "llvm-readobj did not report {expected}");
            }
        } else {
            eprintln!("skipped: llvm-readobj could not inspect the image");
        }
    }

    // Running the image needs a Windows host: the test builds a PE for any
    // host, but only this one can execute it.
    assert_eq!(run_image(&ours), Some(42), "the image did not exit with 42");
}

#[test]
fn a_missing_object_names_the_symbol_it_leaves_undefined() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the stage-1 fixtures could not be assembled");
        return;
    };

    let out = work.dir.join("missing.exe");
    let log = work.dir.join("missing.log");
    let (code, log) = run(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        &[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:entry",
            "/NODEFAULTLIB",
            "/FIXED",
            &format!("/OUT:{}", out.display()),
            work.object("entry").to_str().unwrap(),
        ],
        &log,
    );
    assert!(!matches!(code, Some(0)), "an unresolved link succeeded");
    assert!(log.contains("undefined symbol: answer"), "the message was: {log}");
    // The file that was asked for is not left behind half-written.
    assert!(!out.exists(), "a failed link left an output file behind");
}
