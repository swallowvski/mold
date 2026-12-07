//! Command-line `/EXPORT:` specs: what lands in the export directory, and what
//! a refused spec says. `link/tests/dlle.rs` walks the `/DEF:` path with a real
//! loader; this one walks the spelling a build passes on the command line.
//!
//! Pinned below (agreed by `lld-link` and MSVC `link.exe`): a named export at
//! ordinal 1, an `alias=real` spec exporting only under the alias, several
//! names kept in the alphabetical order the loader binary-searches on, `,DATA`
//! taken like a plain export, an export naming a symbol nothing defines failing
//! with that symbol named, an empty spec failing with the option named, an
//! export in a plain executable, and no export directory at all otherwise.
//!
//! Not asserted, and reported in `COFF_TEST_REPORTS.md`: the `,@ordinal` part
//! of a spec (our linker refuses every spec that carries one, while both
//! references honour it -- which also takes `,NONAME` with it, since NONAME is
//! only spelled with an ordinal), a name exported twice (both references keep
//! the first and warn), `,NONAME` without an ordinal (both references refuse),
//! and the order automatic ordinals are handed out in.
//! Re-inspected on 2026-11-29: what this case reported as a divergence is
//! verified fixed against the reference linkers; see `COFF_TEST_REPORTS.md`.

mod common;

use common::{Tools, Work, load, run, tools, work};
use std::path::{Path, PathBuf};

/// One named export as the table spells it: name, the ordinal its slot sits at,
/// and the RVA the slot holds.
type Named = (String, u16, u32);

/// The export directory as the loader reads it.
struct Exports {
    /// `IMAGE_FILE_DLL`, from the file header's characteristics.
    dll: bool,
    ordinal_base: u32,
    functions: u32,
    names: u32,
    /// The named exports, in the order the name table holds them.
    named: Vec<Named>,
}

impl Exports {
    /// Just the names, in table order.
    fn name_list(&self) -> Vec<&str> {
        self.named.iter().map(|(name, ..)| name.as_str()).collect()
    }
}

/// The export directory of `path`, or `None` when the image names no export
/// directory at all. The bytes are parsed here rather than asked of a tool
/// because they are what a loader trusts.
fn exports(path: &Path) -> Option<Exports> {
    let (loaded, bytes) = load(path);
    let lfanew = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    let characteristics = u16::from_le_bytes([bytes[lfanew + 22], bytes[lfanew + 23]]);
    let dll = characteristics & 0x2000 != 0;
    let Some(&(_, dir_rva, dir_size)) = loaded.directories.iter().find(|(index, ..)| *index == 0)
    else {
        return None;
    };
    assert!(dir_size >= 40, "the export directory is shorter than the format");
    let at = loaded.offset_of(dir_rva).expect("the directory sits in a section");
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"));
    let string = |rva: u32| {
        let at = loaded.offset_of(rva).expect("a name sits in a section");
        let end = bytes[at..].iter().position(|byte| *byte == 0).expect("a NUL-terminated name");
        String::from_utf8_lossy(&bytes[at..at + end]).into_owned()
    };
    let ordinal_base = u32_at(at + 16);
    let functions = u32_at(at + 20);
    let names = u32_at(at + 24) as usize;
    let (funcs_at, names_at, ords_at) = (
        loaded.offset_of(u32_at(at + 28)).expect("the function table"),
        loaded.offset_of(u32_at(at + 32)).expect("the name table"),
        loaded.offset_of(u32_at(at + 36)).expect("the name-ordinal table"),
    );
    let mut named = Vec::new();
    for i in 0..names {
        let name = string(u32_at(names_at + 4 * i));
        let index = u16::from_le_bytes(
            bytes[ords_at + 2 * i..ords_at + 2 * i + 2].try_into().expect("two bytes"),
        );
        let slot = u32_at(funcs_at + 4 * usize::from(index));
        named.push((name, index + 1, slot));
    }
    Some(Exports { dll, ordinal_base, functions, names: names as u32, named })
}

fn linkers(tools: &Tools) -> Vec<(&'static str, PathBuf)> {
    let mut out = vec![("mold", PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        out.push(("lld-link", lld));
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
    out
}

/// Links the export fixture with these extra arguments. `/DLL` is part of the
/// extras so that the executable-with-exports shape can be asked for too.
fn link(
    program: &Path,
    work: &Work,
    name: &str,
    extra: &[&str],
) -> (Option<i32>, Option<PathBuf>, String) {
    let out = work.dir.join(format!("{name}.dll"));
    let log = work.dir.join(format!("{name}-log"));
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/NODEFAULTLIB".into(),
        "/FIXED".into(),
        "/ENTRY:dllentry".into(),
    ];
    for value in extra {
        args.push((*value).to_string());
    }
    args.push(format!("/OUT:{}", out.to_string_lossy()));
    args.push(work.object("answer").to_string_lossy().into_owned());
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &owned, &log);
    (code, out.exists().then_some(out), message)
}

/// A `/DLL` link with one named export gives the loader a DLL, one name, and
/// the first ordinal.
#[test]
fn a_named_export_lands_in_the_table() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };

    let mut tables = Vec::new();
    for (who, program) in linkers(&tools) {
        let (code, image, message) =
            link(&program, &work, &format!("one-{who}"), &["/DLL", "/EXPORT:answer"]);
        assert_eq!(code, Some(0), "{who} refused a plain export: {message}");
        let image = image.expect("an image was written");
        let table = exports(&image).expect("the image names an export directory");
        assert!(table.dll, "{who} did not mark the image as a DLL");
        assert_eq!(table.name_list(), ["answer"], "{who} exported something else");
        assert_eq!(table.named[0].1, 1, "{who} did not start the ordinals at 1");
        assert_eq!((table.ordinal_base, table.names), (1, 1), "{who} miscounted the directory");
        assert!(table.functions >= 1, "{who} left no room for the export in the function table");
        assert_ne!(table.named[0].2, 0, "{who} left the export's address empty");
        tables.push((table.functions, table.named));
    }
    if tables.len() == 2 {
        assert_eq!(tables[0], tables[1], "our export table differs from `lld-link`'s");
    }
}

/// `alias=real` exports under the alias only, pointing at the same body as a
/// plain export of the real name.
#[test]
fn an_alias_exports_under_the_new_name_only() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let (_, plain, _) =
            link(&program, &work, &format!("alias-plain-{who}"), &["/DLL", "/EXPORT:answer"]);
        let (code, aliased, message) =
            link(&program, &work, &format!("alias-{who}"), &["/DLL", "/EXPORT:take=answer"]);
        assert_eq!(code, Some(0), "{who} refused an alias export: {message}");
        let table = exports(&aliased.expect("an image was written")).expect("an export directory");
        assert_eq!(
            table.name_list(),
            ["take"],
            "{who} leaked the implementation name into the table"
        );
        let plain = exports(&plain.expect("an image was written")).expect("an export directory");
        assert_eq!(
            table.named[0].2, plain.named[0].2,
            "{who} pointed the alias somewhere other than the body it names"
        );
    }
}

/// Several exports are all answered, and the name table is in the alphabetical
/// order the loader binary-searches -- whatever order they were asked for in.
/// The ordinals automatic assignment hands out are not compared here; see the
/// report.
#[test]
fn several_names_are_kept_and_sorted() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let (code, image, message) = link(
            &program,
            &work,
            &format!("two-{who}"),
            &["/DLL", "/EXPORT:zed=other", "/EXPORT:abe=answer"],
        );
        assert_eq!(code, Some(0), "{who} refused two exports: {message}");
        let table = exports(&image.expect("an image was written")).expect("an export directory");
        assert_eq!(table.names, 2, "{who} lost one of the two names");
        assert_eq!(
            table.name_list(),
            ["abe", "zed"],
            "{who} left the name table unsorted, which breaks the loader's search"
        );
        let (_, _, first) = table.named[0];
        let (_, _, second) = table.named[1];
        assert_ne!(first, second, "{who} sent both names to the same address");
    }
}

/// `,DATA` is taken like a plain export: same name, same address.
#[test]
fn a_data_export_is_taken_like_a_plain_one() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let (_, plain, _) =
            link(&program, &work, &format!("data-plain-{who}"), &["/DLL", "/EXPORT:answer"]);
        let (code, data, message) =
            link(&program, &work, &format!("data-{who}"), &["/DLL", "/EXPORT:answer,DATA"]);
        assert_eq!(code, Some(0), "{who} refused a `,DATA` export: {message}");
        let table = exports(&data.expect("an image was written")).expect("an export directory");
        assert_eq!(table.name_list(), ["answer"], "{who} lost the name");
        assert_eq!(
            table.named[0].2,
            exports(&plain.expect("an image was written")).expect("an export directory").named[0].2,
            "{who} moved the export for the `,DATA` attribute"
        );
    }
}

/// An export whose entry point nothing defines fails, naming the symbol that
/// is missing, and writes no image.
#[test]
fn an_export_naming_a_missing_symbol_names_that_symbol() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let (code, image, message) =
            link(&program, &work, &format!("missing-{who}"), &["/DLL", "/EXPORT:take=nothere"]);
        assert_eq!(code, Some(1), "{who} accepted an export of a missing symbol: {message}");
        assert!(image.is_none(), "{who} wrote an image anyway");
        assert!(message.contains("nothere"), "{who} did not name the missing symbol: {message}");
    }
}

/// An empty `/EXPORT:` is refused with the option named and no image.
#[test]
fn an_empty_export_spec_is_refused() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let (code, image, message) =
            link(&program, &work, &format!("empty-{who}"), &["/DLL", "/EXPORT:"]);
        assert_eq!(code, Some(1), "{who} accepted an empty export spec: {message}");
        assert!(image.is_none(), "{who} wrote an image anyway");
        assert!(
            message.to_lowercase().contains("/export"),
            "{who} did not name the option: {message}"
        );
    }
}

/// An export asked for without `/DLL` is kept in the executable, and the image
/// stays an executable.
#[test]
fn an_export_in_an_executable_is_kept_too() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let (code, image, message) =
            link(&program, &work, &format!("exe-{who}"), &["/EXPORT:answer"]);
        assert_eq!(code, Some(0), "{who} refused an export in an executable: {message}");
        let table = exports(&image.expect("an image was written")).expect("an export directory");
        assert!(!table.dll, "{who} marked an executable as a DLL");
        assert_eq!(table.name_list(), ["answer"], "{who} lost the export");
    }
}

/// Without any export asked for, nothing is exported: no directory at all.
#[test]
fn a_plain_image_has_no_export_directory() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "exportspec") else {
        eprintln!("skipped: the exportspec fixtures could not be assembled");
        return;
    };

    for (who, program) in linkers(&tools) {
        let (code, image, message) = link(&program, &work, &format!("bare-{who}"), &[]);
        assert_eq!(code, Some(0), "{who} failed the plain link: {message}");
        assert!(
            exports(&image.expect("an image was written")).is_none(),
            "{who} exported something nobody asked for"
        );
    }
}
