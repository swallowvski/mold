//! `/EXPORT:` ordinals (`COFF-TEST coff-exportspec.sh` items 1-5 and 7).
//! `,@n` pins the slot, `@0` and `@65536` are ordinal errors (not attribute
//! errors), a pinned pair colliding on one number names the number and both
//! sides, `,@n,NONAME` fills the function table without naming, automatic
//! numbers follow the sorted names and never fill a pinned hole, and a
//! `NONAME` without a number is refused. The reference is `lld-link` on the
//! same `answer.s`.

mod common;

use common::{options_without_entry, run, tools, work};
use std::path::Path;

/// The export directory as the loader reads it.
struct ExportDir {
    base: u32,
    functions: u32,
    names: Vec<(String, u32)>,
    /// One RVA per function slot, ordinal order starting at the base.
    slots: Vec<u32>,
}

fn export_dir(image: &Path) -> ExportDir {
    let bytes = std::fs::read(image).expect("the image could not be read");
    let lfanew = u32::from_le_bytes(bytes[0x3C..0x40].try_into().unwrap()) as usize;
    let opt_size = u16::from_le_bytes(bytes[lfanew + 20..lfanew + 22].try_into().unwrap()) as usize;
    let opt = lfanew + 24;
    let sections = u16::from_le_bytes(bytes[lfanew + 6..lfanew + 8].try_into().unwrap()) as usize;
    // Every pointer the directory holds is an RVA; the section table says
    // where that sits in the file.
    let to_off = |rva: u32| -> usize {
        for index in 0..sections {
            let sec = opt + opt_size + index * 40;
            let base = u32::from_le_bytes(bytes[sec + 12..sec + 16].try_into().unwrap());
            let size = u32::from_le_bytes(bytes[sec + 8..sec + 12].try_into().unwrap());
            let raw = u32::from_le_bytes(bytes[sec + 20..sec + 24].try_into().unwrap()) as usize;
            if base <= rva && rva < base + size {
                return raw + (rva - base) as usize;
            }
        }
        panic!("the RVA {rva:#x} points outside the sections");
    };
    let export_rva = u32::from_le_bytes(bytes[opt + 112..opt + 116].try_into().unwrap());
    assert_ne!(export_rva, 0, "the image carries no export directory");
    let table = to_off(export_rva);
    let word =
        |at: usize| u32::from_le_bytes(bytes[table + at..table + at + 4].try_into().unwrap());
    let (base, functions, names) = (word(16), word(20), word(24));
    let funcs_at = to_off(word(28));
    // A table with no names leaves the name and ordinal arrays pointing at
    // nothing at all (RVA 0), so resolve them only when there are names.
    let (names_at, ords_at) =
        ((names > 0).then(|| to_off(word(32))), (names > 0).then(|| to_off(word(36))));
    let slots = (0..functions as usize)
        .map(|i| {
            u32::from_le_bytes(bytes[funcs_at + 4 * i..funcs_at + 4 * i + 4].try_into().unwrap())
        })
        .collect();
    let mut listed = Vec::new();
    for row in 0..names as usize {
        let (names_at, ords_at) = (names_at.unwrap(), ords_at.unwrap());
        let ordinal0 =
            u16::from_le_bytes(bytes[ords_at + 2 * row..ords_at + 2 * row + 2].try_into().unwrap())
                as u32;
        let mut at = to_off(u32::from_le_bytes(
            bytes[names_at + 4 * row..names_at + 4 * row + 4].try_into().unwrap(),
        ));
        let mut name = Vec::new();
        while bytes[at] != 0 {
            name.push(bytes[at]);
            at += 1;
        }
        listed.push((String::from_utf8(name).unwrap(), base + ordinal0));
    }
    ExportDir { base, functions, names: listed, slots }
}

/// One probe: link with `extra`, then hand back (exit, message, image?).
fn probe(
    program: &Path,
    work_dir: &Path,
    answer: &Path,
    tag: &str,
    extra: &[&str],
) -> (Option<i32>, String, Option<ExportDir>) {
    let out = work_dir.join(format!("{tag}.dll"));
    let _ = std::fs::remove_file(&out);
    let mut args = options_without_entry(&out, false);
    args.push("/ENTRY:dllentry".to_owned());
    args.push("/DLL".to_owned());
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args.push(answer.to_string_lossy().into_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let log = work_dir.join(format!("{tag}.log"));
    let (code, message) = run(program, &args, &log);
    let table = out.exists().then(|| export_dir(&out));
    (code, message, table)
}

fn mold_and_lld(tools: &common::Tools) -> Vec<(&'static str, std::path::PathBuf)> {
    let mut cases = vec![("mold", std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        cases.push(("lld", lld));
    }
    cases
}

#[test]
fn a_pinned_ordinal_lands_where_it_points_and_spans_the_table() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "exportspec") else { return };
    let answer = work.object("answer");
    for (who, program) in mold_and_lld(&tools) {
        let (code, message, table) =
            probe(&program, &work.dir, &answer, &format!("ord3-{who}"), &["/EXPORT:answer,@3"]);
        assert_eq!(code, Some(0), "{who} refused /EXPORT:answer,@3: {message}");
        let table = table.expect("no export directory");
        // The base is the lowest answered number and the table spans from it:
        // a lone `@3` answers 3 with a single slot, in lld and MSVC alike.
        assert_eq!(table.base, 3, "{who}: the base is not the pinned number");
        assert_eq!(table.functions, 1, "{who}: the function table spans elsewhere");
        assert_eq!(table.names, vec![("answer".to_owned(), 3u32)], "{who}: answer sits wrong");
        assert_ne!(table.slots[0], 0, "{who}: the slot holds no RVA");
    }
}

#[test]
fn noname_fills_the_slot_and_keeps_its_name_out_of_the_table() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "exportspec") else { return };
    let answer = work.object("answer");
    for (who, program) in mold_and_lld(&tools) {
        let (code, message, table) = probe(
            &program,
            &work.dir,
            &answer,
            &format!("noname-{who}"),
            &["/EXPORT:answer,@1,NONAME", "/EXPORT:take=answer,@2,NONAME"],
        );
        assert_eq!(code, Some(0), "{who} refused NONAME with an ordinal: {message}");
        let table = table.expect("no export directory");
        assert!(
            table.names.is_empty(),
            "{who}: a NONAME export still named itself: {:?}",
            table.names
        );
        assert_ne!(table.slots[0], 0, "{who}: slot 1 holds no RVA");
        assert_ne!(table.slots[1], 0, "{who}: slot 2 holds no RVA");
    }
}

#[test]
fn automatic_ordinals_sort_with_the_names_and_keep_pinned_holes() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "exportspec") else { return };
    let answer = work.object("answer");
    for (who, program) in mold_and_lld(&tools) {
        // Asked in the order zed, abe: the numbers follow the sorted names.
        let (code, message, table) = probe(
            &program,
            &work.dir,
            &answer,
            &format!("autords-{who}"),
            &["/EXPORT:zed=answer", "/EXPORT:abe=other"],
        );
        assert_eq!(code, Some(0), "{who} refused two automatic exports: {message}");
        assert_eq!(
            table.expect("no export directory").names,
            vec![("abe".to_owned(), 1u32), ("zed".to_owned(), 2)],
            "{who}: the automatic numbers do not follow the names"
        );
        // With a pinned 2, the automatic name takes 3: the hole stays.
        let (code, message, table) = probe(
            &program,
            &work.dir,
            &answer,
            &format!("gap-{who}"),
            &["/EXPORT:other,@2", "/EXPORT:answer"],
        );
        assert_eq!(code, Some(0), "{who} refused a pinned hole: {message}");
        let table = table.expect("no export directory");
        assert_eq!(
            (table.base, table.functions),
            (2, 2),
            "{who}: the automatic number did not continue from the pinned base"
        );
        assert_eq!(
            table.names,
            vec![("answer".to_owned(), 3u32), ("other".to_owned(), 2)],
            "{who}: the automatic number filled or misread the hole"
        );
    }
}

#[test]
fn numbers_outside_the_table_are_refused_as_ordinal_errors() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "exportspec") else { return };
    let answer = work.object("answer");
    for (who, program) in mold_and_lld(&tools) {
        for (tag, spec, number) in
            [("ordzero", "/EXPORT:answer,@0", "0"), ("ordbig", "/EXPORT:answer,@65536", "65536")]
        {
            let (code, message, table) =
                probe(&program, &work.dir, &answer, &format!("{tag}-{who}"), &[spec]);
            assert_eq!(code, Some(1), "{who} linked {spec}");
            assert!(table.is_none(), "{who} wrote an image for {spec}");
            if who == "mold" {
                // lld says only `invalid /export: ...`; this linker names
                // the number it refused, as an ordinal error (item 2).
                assert!(
                    message.contains("ordinal") && message.contains(number),
                    "{who} did not blame the number for {spec}: {message}"
                );
                assert!(
                    !message.contains("attribute"),
                    "{who} called the number an attribute: {message}"
                );
            }
        }
    }
}

#[test]
fn two_exports_on_one_number_name_the_number_and_both_sides() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "exportspec") else { return };
    let answer = work.object("answer");
    for (who, program) in mold_and_lld(&tools) {
        let (code, message, table) = probe(
            &program,
            &work.dir,
            &answer,
            &format!("dupord-{who}"),
            &["/EXPORT:one=answer,@1", "/EXPORT:two=other,@1"],
        );
        assert_eq!(code, Some(1), "{who} linked a colliding ordinal");
        assert!(table.is_none(), "{who} wrote an image for a colliding ordinal");
        if who == "mold" {
            // lld names one side (`duplicate export ordinal: other`);
            // naming the number and both sides is this linker's choice.
            assert!(message.contains("ordinal 1"), "{who} did not name the number: {message}");
            assert!(
                message.contains("one") && message.contains("two"),
                "{who} did not name both exports: {message}"
            );
        }
    }
}

#[test]
fn a_noname_without_a_number_is_refused_by_name() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "exportspec") else { return };
    let answer = work.object("answer");
    for (who, program) in mold_and_lld(&tools) {
        let (code, message, table) =
            probe(&program, &work.dir, &answer, &format!("nono-{who}"), &["/EXPORT:answer,NONAME"]);
        assert_eq!(code, Some(1), "{who} accepted a numberless NONAME");
        assert!(table.is_none(), "{who} wrote an image for a numberless NONAME");
        assert!(message.contains("NONAME"), "{who} did not name the keyword: {message}");
    }
}
