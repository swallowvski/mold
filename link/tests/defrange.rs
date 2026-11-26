//! A def-range record names a place in a section, so the copy into the PDB has
//! to move with that section. `lld-link` adds the section's placement to the word
//! the object holds; writing the placement over it, or leaving the word alone,
//! both make Visual Studio answer "variable has been optimized out" for every
//! local variable of a Rust build (段階4-B-DEFRANGE: the object held 0x12 and lld
//! wrote 0x364 for a section placed at 0x352).
//!
//! The fixtures hold the def-ranges in `a.c`, so `b.obj` is linked first: the
//! move of a's `.text` is then non-zero, and a zero move cannot tell the three
//! rules apart (measured with `one.obj`, where the placement is 0 and the object
//! word 1, which is why an earlier round read this as "lld leaves it alone").

mod common;

use common::{
    crt_libs, link_ours_optioned, link_reference_optioned, pdb_dump, run_image, tools, work,
};

/// The `range = [...]` pieces of an `llvm-pdbutil dump --symbols` listing.
fn ranges(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|line| {
            let rest = line.split("range = ").nth(1)?;
            let end = rest.find(')')?;
            Some(rest[..=end].to_owned())
        })
        .collect()
}

#[test]
fn a_def_range_offset_moves_with_its_section() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(job) = work(&tools, "codeviewab") else {
        eprintln!("skipped: the two-compiland fixtures could not be assembled");
        return;
    };

    let ours = job.dir.join("moved.exe");
    let our_pdb = job.dir.join("moved.pdb");
    let our_option = format!("/PDB:{}", our_pdb.display());
    link_ours_optioned(
        &job,
        &ours,
        &["/ENTRY:answer", "/DEBUG", our_option.as_str()],
        &[&job.object("b"), &job.object("a")],
    );
    assert_eq!(run_image(&ours), Some(42), "the image stopped running");

    let ours =
        pdb_dump(&tools, &["dump", "--symbols"], &our_pdb).expect("our symbols did not walk");
    let moved = ranges(&ours);
    assert!(!moved.is_empty(), "no def-range record reached the PDB");
    // The section that carries the def-ranges now starts past the first one, so
    // at least one range has to name a non-zero address inside `.text`.
    assert!(
        moved.iter().any(|range| !range.contains(":0000,")),
        "every def-range still names the start of its section: {moved:?}"
    );

    let reference = job.dir.join("moved-ref.exe");
    let ref_pdb = job.dir.join("moved-ref.pdb");
    let ref_option = format!("/PDB:{}", ref_pdb.display());
    if !link_reference_optioned(
        &tools,
        &job,
        &reference,
        &["/ENTRY:answer", "/DEBUG", ref_option.as_str()],
        &[&job.object("b"), &job.object("a")],
    ) {
        eprintln!("skipped: no reference linker, the moved offsets are only checked to move");
        return;
    }
    let reference =
        pdb_dump(&tools, &["dump", "--symbols"], &ref_pdb).expect("lld's symbols did not walk");
    assert_eq!(
        ranges(&ours),
        ranges(&reference),
        "the def-range addresses differ from `lld-link` for the same inputs"
    );
}

/// A procedure whose code lost a COMDAT fold is not in the image, and keeping
/// its record group leaves every address inside unreadable: `lld-link` omits the
/// group (段階4-B-DEFRANGE5, measured on a Cargo build where `msvcrt.lib`
/// contributes `gs_support.obj`: lld's PDB has `__security_init_cookie` and no
/// `__get_entropy`, where ours had both and every address read as `0000:0000`).
#[test]
fn a_link_with_comdat_winners_names_no_unresolvable_addresses() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some((msvc, ucrt, um)) = crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(job) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };
    let mut paths: Vec<std::path::PathBuf> = vec![job.object("helper"), job.object("main")];
    paths.extend([
        msvc.join("libcmt.lib"),
        msvc.join("vcruntime.lib"),
        msvc.join("oldnames.lib"),
        ucrt.join("ucrt.lib"),
        um.join("kernel32.lib"),
    ]);
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    let out = job.dir.join("folded.exe");
    let pdb = job.dir.join("folded.pdb");
    let option = format!("/PDB:{}", pdb.display());
    link_ours_optioned(&job, &out, &["/ENTRY:mainCRTStartup", "/DEBUG", option.as_str()], &inputs);
    assert_eq!(run_image(&out), Some(42), "the image stopped running");
    let symbols = pdb_dump(&tools, &["dump", "--symbols"], &pdb).expect("our symbols did not walk");
    let procedures = symbols
        .lines()
        .filter(|line| line.contains("| S_GPROC32 ") || line.contains("| S_LPROC32 "))
        .count();
    assert!(procedures > 0, "the CRT link produced no procedures to judge");
    for marker in ["range = [0000:", "range start = 0000:"] {
        let bad: Vec<&str> = symbols
            .lines()
            .filter(|line| line.trim_start().contains(marker))
            .map(str::trim)
            .collect();
        assert!(bad.is_empty(), "{marker} names no contribution in our PDB: {bad:?}");
    }

    let reference = job.dir.join("folded-ref.exe");
    let ref_pdb = job.dir.join("folded-ref.pdb");
    let ref_option = format!("/PDB:{}", ref_pdb.display());
    if !link_reference_optioned(
        &tools,
        &job,
        &reference,
        &["/ENTRY:mainCRTStartup", "/DEBUG", ref_option.as_str()],
        &inputs,
    ) {
        eprintln!("skipped: no reference linker, our own walk is what was checked");
        return;
    }
    let reference =
        pdb_dump(&tools, &["dump", "--symbols"], &ref_pdb).expect("lld's symbols did not walk");
    for marker in ["range = [0000:", "range start = 0000:"] {
        let bad: Vec<&str> = reference
            .lines()
            .filter(|line| line.trim_start().contains(marker))
            .map(str::trim)
            .collect();
        assert!(
            bad.is_empty(),
            "{marker} appears in `lld-link`'s PDB too, so the comparison says nothing: {bad:?}"
        );
    }
    // The procedures we keep have to be the ones `lld-link` keeps: the extra ten
    // came from archive members we pulled for names that were already defined as
    // commons (段階2-DUPLIB3/5).
    let ours = symbols
        .lines()
        .filter(|line| line.contains("| S_GPROC32 ") || line.contains("| S_LPROC32 "))
        .count();
    let theirs = reference
        .lines()
        .filter(|line| line.contains("| S_GPROC32 ") || line.contains("| S_LPROC32 "))
        .count();
    assert_eq!(
        ours, theirs,
        "the procedures we keep differ in number from `lld-link` for the same inputs"
    );
}
