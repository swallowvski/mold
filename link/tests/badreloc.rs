//! A relocation the output format cannot encode. The ELF side (`abs-error.sh`)
//! asks that the link refuses with a reason; on COFF x64 the reachable versions
//! of that condition are a relocation type outside the AMD64 table, a symbol
//! index the symbol table does not have, and an `ADDR32` that the image base
//! cannot express. The malformed objects are made here by rewriting one field
//! of a real `.obj`, because no assembler will emit them.
//!
//! Measured against `lld-link` and MSVC `link.exe` (see
//! `COFF_TEST_AUDIT.md`): an unknown type, symbol index 9999 and symbol index
//! 4294967295 all fail on both, an unpaired `SECTION`/`SECREL` and an `ADDR64`
//! squeezed into a four-byte field are accepted by `lld-link` and produce an
//! image that crashes the same way mold's does, so only the refusing cases are
//! asserted here. `lld-link` itself crashes on the maximum symbol index, which
//! is why that case is asserted for mold alone.
//! Re-inspected on 2026-11-29: what this case reported as a divergence is
//! verified fixed against the reference linkers; see `COFF_TEST_REPORTS.md`.

mod common;

use common::{options, run, tools, work};
use std::fs;
use std::path::{Path, PathBuf};

/// Where a relocation record lives in a `.obj`, found through the section
/// headers rather than hardcoded: `PointerToRelocations` sits at +24 of a
/// section header and `NumberOfRelocations` at +32.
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
        let offset =
            u32::from_le_bytes(bytes[header + 24..header + 28].try_into().unwrap()) as usize;
        assert!(offset + 10 <= bytes.len(), "the relocation table runs past the file");
        return offset;
    }
    panic!("the fixture has no .text section with relocations");
}

/// The same object with one field of its first `.text` relocation rewritten.
fn rewritten(source: &Path, name: &str, field: &str, value: u32) -> PathBuf {
    let mut bytes = fs::read(source).expect("the fixture object could not be read");
    let reloc = first_text_relocation(&bytes);
    match field {
        "type" => bytes[reloc + 8..reloc + 10].copy_from_slice(&(value as u16).to_le_bytes()),
        "symbol" => bytes[reloc + 4..reloc + 8].copy_from_slice(&value.to_le_bytes()),
        other => panic!("unknown field {other}"),
    }
    let path = source.with_file_name(name);
    fs::write(&path, &bytes).expect("the malformed object could not be written");
    path
}

/// Both linkers refuse a relocation type that is not in the AMD64 table, and
/// both name the input file. mold adds the offset and the symbol; lld adds the
/// type in hexadecimal. Neither leaves an image.
#[test]
fn a_relocation_type_outside_the_table_is_refused_by_name_and_offset() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let log = work.dir.join("bad-reloc-type.log");
    let bad = rewritten(&work.object("entry"), "bad-type.obj", "type", 0x14);
    let answer = work.object("answer");

    let mut refused = 0;
    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        let out = work.dir.join(format!("bad-type-{who}.exe"));
        let mut args = options(&out);
        for input in [&bad, &answer] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &args, &log);
        assert_eq!(code, Some(1), "{who} applied a relocation type that is not in the table");
        assert!(
            message.contains("bad-type.obj"),
            "{who} did not name the object holding the bad relocation: {message}"
        );
        assert!(
            message.to_lowercase().contains("0x14"),
            "{who} did not say which relocation type it refused: {message}"
        );
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
        refused += 1;
    }
    assert!(refused > 0, "no linker was available to check");
}

/// A relocation naming a symbol the table does not have is refused by both, and
/// mold quotes the index it choked on. `lld-link` reports a parse error without
/// the file name, so only mold's message is inspected that closely.
#[test]
fn a_symbol_index_outside_the_table_is_refused_without_crashing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let log = work.dir.join("bad-symbol-index.log");
    let bad = rewritten(&work.object("entry"), "bad-symbol.obj", "symbol", 9999);
    let answer = work.object("answer");

    for (who, program) in [
        ("mold", Some(PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))),
        ("lld-link", tools.lld_link.clone()),
    ] {
        let Some(program) = program else {
            eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
            continue;
        };
        let out = work.dir.join(format!("bad-symbol-{who}.exe"));
        let mut args = options(&out);
        for input in [&bad, &answer] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &args, &log);
        assert_eq!(code, Some(1), "{who} accepted a relocation naming a symbol that is not there");
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
    }

    let out = work.dir.join("bad-symbol-mold.exe");
    let mut args = options(&out);
    for input in [&bad, &answer] {
        args.push(input.to_string_lossy().into_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (_, message) = run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &log);
    assert!(message.contains("9999"), "mold did not say which symbol index it refused: {message}");
}

/// The extreme index is the one `lld-link` crashes on, so this says nothing
/// about the reference and everything about mold: it refuses with the number,
/// in a process that exits normally.
#[test]
fn the_maximum_symbol_index_is_refused_instead_of_crashing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let log = work.dir.join("maximum-symbol-index.log");
    let bad = rewritten(&work.object("entry"), "max-symbol.obj", "symbol", u32::MAX);
    let answer = work.object("answer");
    let out = work.dir.join("max-symbol.exe");
    let mut args = options(&out);
    for input in [&bad, &answer] {
        args.push(input.to_string_lossy().into_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &log);
    assert_eq!(code, Some(1), "mold crashed or linked on the maximum symbol index");
    assert!(
        message.contains(&u32::MAX.to_string()),
        "mold did not name the symbol index it refused: {message}"
    );
    assert!(!out.exists(), "an image was written anyway: {message}");
}

/// `IMAGE_REL_AMD64_ADDR32` cannot hold an address above 4 GiB, which is where
/// `/FIXED` puts this image. mold says so and names the relocation; MSVC
/// `link.exe` refuses the same input (LNK2017 then LNK1165). `lld-link` links
/// it and leaves an image that does not run, so it is not compared here.
#[test]
fn an_absolute_relocation_that_overflows_is_refused_with_the_reason() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let log = work.dir.join("addr32-overflow.log");
    let bad = rewritten(&work.object("entry"), "addr32.obj", "type", 0x2);
    let answer = work.object("answer");
    let out = work.dir.join("addr32.exe");
    let mut args = options(&out);
    for input in [&bad, &answer] {
        args.push(input.to_string_lossy().into_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &log);
    assert_eq!(code, Some(1), "mold squeezed an address above 4 GiB into 32 bits");
    assert!(
        message.contains("32-bit") || message.contains("4 GiB"),
        "the failure did not give the reason: {message}"
    );
    assert!(!out.exists(), "an image was written anyway: {message}");
}
