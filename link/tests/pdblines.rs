//! 段階4-B-xxxv's line information: what the PDB of a CodeView compiland has to
//! hold so a reader can name each source, bind its checksum, and walk the lines
//! without falling over. The defect this pins down was a `/names` table opening
//! with a signature a reader refuses: every name lookup then dangled, and
//! `llvm-pdbutil` died with an access violation as soon as lines were written.

mod common;

use common::{link_ours_optioned, link_reference_optioned, pdb_dump, run_image, tools, work};
use std::path::Path;

/// The digests `llvm-pdbutil` prints for files, as `(MD5: <hex>)`.
fn digests(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        if let Some(at) = line.find("(MD5: ") {
            let rest = &line[at + 6..];
            if let Some(end) = rest.find(')') {
                out.push(rest[..end].to_string());
            }
        }
    }
    out
}

fn link_with_pdb(job: &common::Work, out: &Path, pdb: &Path, extra: &[&str], inputs: &[&Path]) {
    let option = format!("/PDB:{}", pdb.to_string_lossy());
    let mut options = vec!["/DEBUG", option.as_str()];
    options.extend_from_slice(extra);
    link_ours_optioned(job, out, &options, inputs);
}

#[test]
fn a_module_with_two_procedures_names_its_source_and_binds_the_checksum() {
    let Some(tools) = tools() else {
        return;
    };
    let Some(job) = work(&tools, "codeview2") else {
        eprintln!("skipped: the two-function fixtures could not be assembled");
        return;
    };
    if tools.pdbutil.is_none() {
        eprintln!("skipped: no llvm-pdbutil found (set MOLD_COFF_PDBUTIL)");
        return;
    }

    let two = job.object("two");
    let inputs = [two.as_path()];
    let out = job.dir.join("lines.exe");
    let pdb = job.dir.join("lines.pdb");
    link_with_pdb(&job, &out, &pdb, &["/ENTRY:answer"], &inputs);
    assert_eq!(run_image(&out), Some(42), "the image does not run");

    // Every reader that walks a module has to survive the line information.
    for option in ["--modules", "--files", "--symbols", "--sym-stats", "--xmi", "--xme"] {
        assert!(
            pdb_dump(&tools, &["dump", option], &pdb).is_some(),
            "llvm-pdbutil could not read {option} of a PDB that carries lines"
        );
    }

    let modules = pdb_dump(&tools, &["dump", "--modules"], &pdb).expect("modules of our PDB");
    assert!(modules.contains("two.obj"), "our PDB names no module: {modules}");
    assert!(modules.contains("# files: 1"), "our module declares no source file: {modules}");

    let files = pdb_dump(&tools, &["dump", "--files"], &pdb).expect("files of our PDB");
    assert!(files.contains("two.c"), "the source file is not listed: {files}");
    assert_eq!(digests(&files).len(), 1, "the source has no checksum bound to it: {files}");

    // The reference linker binds the same digest to the same source.
    let reference = job.dir.join("lines-ref.exe");
    let rpdb = job.dir.join("lines-ref.pdb");
    let option = format!("/PDB:{}", rpdb.to_string_lossy());
    if link_reference_optioned(
        &tools,
        &job,
        &reference,
        &["/DEBUG", option.as_str(), "/ENTRY:answer"],
        &inputs,
    ) {
        let rfiles = pdb_dump(&tools, &["dump", "--files"], &rpdb).expect("files of the reference");
        assert_eq!(digests(&files), digests(&rfiles), "our digest differs from the reference's");
    }
}

#[test]
fn the_image_resolves_an_instruction_address_to_a_source_line() {
    let Some(tools) = tools() else {
        return;
    };
    let Some(job) = work(&tools, "codeview2") else {
        eprintln!("skipped: the two-function fixtures could not be assembled");
        return;
    };

    // A debugger's question, asked of the real tool: which line is this address?
    // `llvm-symbolizer` reads the PDB the same way, and the address has to be a
    // virtual address, not the section-relative one the headers carry.
    let probe = std::process::Command::new("llvm-symbolizer")
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .output();
    let Ok(output) = probe else {
        eprintln!("skipped: no llvm-symbolizer on PATH");
        return;
    };
    if !output.status.success() {
        eprintln!("skipped: llvm-symbolizer refused to run");
        return;
    }

    let two = job.object("two");
    let inputs = [two.as_path()];
    let out = job.dir.join("addr.exe");
    let pdb = job.dir.join("addr.pdb");
    link_with_pdb(&job, &out, &pdb, &["/ENTRY:answer"], &inputs);
    assert_eq!(run_image(&out), Some(42), "the image does not run");

    let (loaded, _) = common::load(&out);
    let text = match std::process::Command::new("llvm-symbolizer")
        .arg("--obj")
        .arg(&out)
        .arg((loaded.image_base + loaded.entry_rva as u64).to_string())
        .stdin(std::process::Stdio::null())
        .output()
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).into_owned()
        }
        _ => panic!("llvm-symbolizer could not read our image"),
    };
    assert!(text.contains("answer"), "the entry address names no function: {text}");
    assert!(text.contains("two.c:"), "the entry address resolves to no source line: {text}");
}

#[test]
fn each_of_two_compilands_binds_its_own_source() {
    let Some(tools) = tools() else {
        return;
    };
    let Some(job) = work(&tools, "codeviewab") else {
        eprintln!("skipped: the two-compiland fixtures could not be assembled");
        return;
    };
    if tools.pdbutil.is_none() {
        eprintln!("skipped: no llvm-pdbutil found (set MOLD_COFF_PDBUTIL)");
        return;
    }

    let a = job.object("a");
    let b = job.object("b");
    let inputs = [a.as_path(), b.as_path()];
    let out = job.dir.join("pair.exe");
    let pdb = job.dir.join("pair.pdb");
    link_with_pdb(&job, &out, &pdb, &["/ENTRY:answer"], &inputs);
    assert_eq!(run_image(&out), Some(42), "the pair does not run");

    for option in ["--modules", "--files", "--symbols", "--sym-stats"] {
        assert!(
            pdb_dump(&tools, &["dump", option], &pdb).is_some(),
            "llvm-pdbutil could not read {option} of a two-module PDB"
        );
    }

    let modules = pdb_dump(&tools, &["dump", "--modules"], &pdb).expect("modules of our PDB");
    assert!(modules.contains("Mod 0001"), "the second module is missing: {modules}");
    let refs = pdb_dump(&tools, &["dump", "--gsi-records"], &pdb).expect("shared symbol records");
    let symbols = pdb_dump(&tools, &["dump", "--symbols"], &pdb).expect("module symbols");
    for (module, name) in [(1, "add"), (2, "answer")] {
        let named = format!("`{name}`");
        let lookup =
            pdb_dump(&tools, &["dump", "--globals", &format!("--global-name={name}")], &pdb)
                .expect("global symbol lookup");
        assert!(
            lookup.lines().any(|line| line.contains("S_PROCREF ") && line.ends_with(&named)),
            "{lookup}"
        );
        let procedure = symbols
            .lines()
            .find(|l| l.contains("S_GPROC32 ") && l.ends_with(&named))
            .expect("procedure in module stream");
        let offset = procedure.split_once('|').unwrap().0.trim();
        let mut records = refs.lines();
        records
            .find(|l| l.contains("S_PROCREF ") && l.ends_with(&named))
            .unwrap_or_else(|| panic!("missing reference to {name}: {refs}"));
        assert_eq!(
            records.next().unwrap().trim(),
            format!("module = {module}, sum name = 0, offset = {offset}")
        );
    }
    assert_eq!(
        modules.lines().filter(|line| line.contains("# files: 1")).count(),
        2,
        "neither module declares its source: {modules}"
    );

    let files = pdb_dump(&tools, &["dump", "--files"], &pdb).expect("files of our PDB");
    assert!(files.contains("a.c"), "the first source is not listed: {files}");
    assert!(files.contains("b.c"), "the second source is not listed: {files}");
    assert_eq!(digests(&files).len(), 2, "a source has no checksum bound to it: {files}");
}
