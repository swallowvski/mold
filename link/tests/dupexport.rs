//! One name promised by two `/EXPORT:` directives
//! (`COFF-TEST coff-exportspec.sh` item 6). The references let the first
//! specification stand -- `lld-link` quietly, MSVC `link.exe` with
//! `LNK4197` -- and a refusal here stopped real builds. The table then holds
//! the name once, on the first free number, and the symbol the *first*
//! specification points at is the one the link has to define: dropping the
//! later specification must not quietly change what resolves.

mod common;

use common::{options_without_entry, run, tools, work};
use std::path::Path;

/// (NumberOfFunctions, NumberOfNames) read from the image's export
/// directory the way the loader does: the first data directory entry gives
/// the RVA, the section table walks it to a file offset.
fn export_counts(image: &Path) -> (u32, u32) {
    let bytes = std::fs::read(image).expect("the image could not be read");
    let lfanew = u32::from_le_bytes(bytes[0x3C..0x40].try_into().unwrap()) as usize;
    let sections = u16::from_le_bytes(bytes[lfanew + 6..lfanew + 8].try_into().unwrap()) as usize;
    let opt_size = u16::from_le_bytes(bytes[lfanew + 20..lfanew + 22].try_into().unwrap()) as usize;
    let opt = lfanew + 24;
    assert_eq!(
        u16::from_le_bytes(bytes[opt..opt + 2].try_into().unwrap()),
        0x20b,
        "the image is not PE32+"
    );
    let export_rva = u32::from_le_bytes(bytes[opt + 112..opt + 116].try_into().unwrap());
    assert_ne!(export_rva, 0, "the image carries no export directory");
    let mut table = None;
    for index in 0..sections {
        let at = opt + opt_size + index * 40;
        let rva = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().unwrap());
        let size = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().unwrap());
        let raw = u32::from_le_bytes(bytes[at + 20..at + 24].try_into().unwrap()) as usize;
        if rva <= export_rva && export_rva < rva + size {
            table = Some(raw + (export_rva - rva) as usize);
            break;
        }
    }
    let table = table.expect("the export directory points outside the sections");
    (
        u32::from_le_bytes(bytes[table + 20..table + 24].try_into().unwrap()),
        u32::from_le_bytes(bytes[table + 24..table + 28].try_into().unwrap()),
    )
}

/// The exportspec fixture answers through `dllentry`, so the entry is said.
fn base_args(out: &Path) -> Vec<String> {
    let mut args = options_without_entry(out, false);
    args.push("/ENTRY:dllentry".to_owned());
    args.push("/DLL".to_owned());
    args
}

#[test]
fn a_name_promised_twice_keeps_the_first_specification() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };
    let log = work.dir.join("dup-export.log");
    let answer = work.object("answer");

    let mut cases: Vec<(&str, &Path, Option<i32>)> =
        vec![("mold", Path::new(env!("CARGO_BIN_EXE_mold-link")), Some(0))];
    if let Some(lld) = tools.lld_link.as_ref() {
        cases.push(("lld", lld, Some(0)));
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }

    for (who, program, want) in cases {
        let out = work.dir.join(format!("dup-{who}.dll"));
        let mut args = base_args(&out);
        args.push("/EXPORT:answer".to_owned());
        args.push("/EXPORT:answer=other".to_owned());
        args.push(answer.to_string_lossy().into_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, want, "{who} refused a name exported twice: {message}");
        if who == "lld" {
            // The reference is silent where MSVC warns `LNK4197`; its verdict
            // is the parity being asserted. mold's own words follow below.
            continue;
        }
        assert!(
            message.contains("answer is exported twice"),
            "mold did not say which name was promised twice: {message}"
        );
        assert!(
            message.contains("first specification"),
            "mold did not say which specification won: {message}"
        );
        assert_eq!(export_counts(&out), (1, 1), "the duplicated name took more than one slot");
    }
}

#[test]
fn the_first_specification_decides_which_symbol_the_export_needs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };
    let log = work.dir.join("dup-export-first.log");
    let answer = work.object("answer");

    let mut cases: Vec<(&str, &Path)> = vec![("mold", Path::new(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.as_ref() {
        cases.push(("lld", lld));
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }

    for (who, program) in cases {
        // The first specification points the name at a symbol that is not
        // there. Keeping the first means the link needs `nosuch` and fails;
        // keeping the last would link quietly and hide the mistake.
        let out = work.dir.join(format!("first-{who}.dll"));
        let mut args = base_args(&out);
        args.push("/EXPORT:answer=nosuch".to_owned());
        args.push("/EXPORT:answer".to_owned());
        args.push(answer.to_string_lossy().into_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} linked an export the first spec cannot define");
        assert!(message.contains("nosuch"), "{who} did not name the missing symbol: {message}");
        assert!(!out.exists(), "{who} wrote an image anyway");
    }
}
