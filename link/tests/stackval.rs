//! The asked-for `/STACK:` and `/HEAP:` values themselves
//! (`COFF-TEST coff-headers.sh`). The inspector's `stackheap.rs` pins the
//! defaults an unsaid link advertises; this file pins the requested values:
//! a lone reserve leaves the commit at the default page, a comma sets both,
//! the fields hold the whole 64-bit value, the `0x` and leading-zero spellings
//! read as the reference reads them, the last mention recomputes the pair,
//! and a value that is not a plain number refuses the link by name and
//! writes no image.

mod common;

use common::{Tools, Work, options, run, run_image, tools, work};
use std::path::Path;

/// The four sizes read straight out of the image: the optional header begins
/// at `e_lfanew` + 24, and within it `SizeOfStackReserve` sits at +72,
/// `SizeOfStackCommit` at +80, `SizeOfHeapReserve` at +88 and
/// `SizeOfHeapCommit` at +96 -- 64-bit fields in PE32+.
fn sizes(image: &[u8]) -> (u64, u64, u64, u64) {
    let lfanew = u32::from_le_bytes(image[0x3C..0x40].try_into().expect("mz header")) as usize;
    let opt = lfanew + 24;
    let field = |offset: usize| {
        u64::from_le_bytes(image[opt + offset..opt + offset + 8].try_into().expect("pe header"))
    };
    (field(72), field(80), field(88), field(96))
}

/// Links the `rel32` fixtures with extra options ahead of the inputs and
/// reads the four sizes back. A refused link hands back no sizes, and the
/// linker's own words.
#[allow(clippy::type_complexity)]
fn linked(
    program: &Path,
    work: &Work,
    name: &str,
    extra: &[&str],
) -> (Option<i32>, Option<(u64, u64, u64, u64)>, String) {
    let out = work.dir.join(format!("{name}.exe"));
    let log = work.dir.join(format!("{name}-log"));
    let mut args = options(&out);
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args.push(work.object("entry").to_string_lossy().into_owned());
    args.push(work.object("answer").to_string_lossy().into_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &args, &log);
    let sizes = std::fs::read(&out).ok().map(|bytes| sizes(&bytes));
    (code, sizes, message)
}

/// Our link and `lld-link`'s on the same spelling, with the sizes compared
/// and the value asserted outright: the reference is the expectation, and
/// the number is written here too so a silent change in either shows up.
#[track_caller]
fn same_as_reference(
    tools: &Tools,
    work: &Work,
    name: &str,
    extra: &[&str],
    want: (u64, u64, u64, u64),
) {
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let (code, got, message) = linked(ours, work, &format!("{name}-ours"), extra);
    assert_eq!(code, Some(0), "our link of {name} failed: {message}");
    assert_eq!(got, Some(want), "{name}: our header says something else");
    if let Some(lld) = tools.lld_link.clone() {
        let (code, theirs, message) = linked(&lld, work, &format!("{name}-ref"), extra);
        assert_eq!(code, Some(0), "the reference link of {name} failed: {message}");
        assert_eq!(theirs, Some(want), "{name}: the reference says something else");
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}

/// A lone reserve moves only `SizeOfStackReserve`; the image still runs.
#[test]
fn an_asked_stack_reserve_lands_in_the_header_and_the_commit_stays_default() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    same_as_reference(
        &tools,
        &work,
        "reserve",
        &["/STACK:2097152"],
        (2097152, 4096, 1048576, 4096),
    );
    // The asked size does not break the image: it still runs to 42.
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let (code, _, _) = linked(ours, &work, "reserve-run", &["/STACK:2097152"]);
    assert_eq!(code, Some(0));
    let run = run_image(&work.dir.join("reserve-run.exe"));
    assert_eq!(run, Some(42), "an image that advertises a 2 MiB stack stopped answering");
}

/// The comma sets both halves, and `/HEAP:` moves the heap pair alone.
#[test]
fn a_comma_pair_sets_both_sizes_of_the_option_it_belongs_to() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    same_as_reference(
        &tools,
        &work,
        "both",
        &["/STACK:2097152,65536", "/HEAP:4194304,8192"],
        (2097152, 65536, 4194304, 8192),
    );
    same_as_reference(
        &tools,
        &work,
        "heappair",
        &["/HEAP:2097152,65536"],
        (1048576, 4096, 2097152, 65536),
    );
}

/// `0x200000` is 2097152, a leading zero reads as octal, and 2^32 survives
/// the trip through a 64-bit field -- none of it truncated, none of it
/// rounded to a page (the reference stores `1` and `0` whole as well).
#[test]
fn the_number_spellings_the_reference_reads_reach_the_header_whole() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    same_as_reference(&tools, &work, "hex", &["/STACK:0x200000"], (2097152, 4096, 1048576, 4096));
    same_as_reference(&tools, &work, "octal", &["/STACK:010"], (8, 4096, 1048576, 4096));
    same_as_reference(
        &tools,
        &work,
        "sixtyfour",
        &["/STACK:4294967296", "/HEAP:4294967296"],
        (4294967296, 4096, 4294967296, 4096),
    );
    same_as_reference(&tools, &work, "tiny", &["/STACK:1"], (1, 4096, 1048576, 4096));
    same_as_reference(&tools, &work, "zero", &["/STACK:0"], (0, 4096, 1048576, 4096));
    same_as_reference(
        &tools,
        &work,
        "commitzero",
        &["/STACK:2097152,0"],
        (2097152, 0, 1048576, 4096),
    );
    same_as_reference(
        &tools,
        &work,
        "bigcommit",
        &["/STACK:4096,65536"],
        (4096, 65536, 1048576, 4096),
    );
}

/// The last mention wins, and it recomputes the pair: a lone reserve drops a
/// commit an earlier mention had asked for back to the default page.
#[test]
fn the_last_mention_of_an_option_wins_and_recomputes_both_sizes() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    same_as_reference(
        &tools,
        &work,
        "repeat",
        &["/STACK:2097152,65536", "/STACK:4194304"],
        (4194304, 4096, 1048576, 4096),
    );
    same_as_reference(
        &tools,
        &work,
        "trailcomma",
        &["/STACK:2097152,65536", "/STACK:4194304,"],
        (4194304, 4096, 1048576, 4096),
    );
}

/// A size that is not a plain unsigned number: the link refuses, naming the
/// option and the value, and nothing is written. The reference exits 1 on
/// every one of these spellings too.
#[test]
fn a_refused_size_names_the_value_and_writes_no_image() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    for (option, bad) in [
        ("/STACK:", ""),
        ("/STACK:abc", "abc"),
        ("/STACK:08", "08"),
        ("/STACK:2097152x", "2097152x"),
        ("/STACK:1,2,3", "2,3"),
        ("/STACK:18446744073709551616", "18446744073709551616"),
        ("/HEAP:abc", "abc"),
    ] {
        let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
        let (code, sizes, message) = linked(ours, &work, "refused-ours", &[option]);
        assert_eq!(code, Some(1), "{option}: {message}");
        assert!(sizes.is_none(), "{option}: an image was written anyway");
        assert!(message.contains("invalid number"), "{option}: {message}");
        assert!(message.contains(bad), "{option}: the value {bad} is not named: {message}");
        if let Some(lld) = tools.lld_link.clone() {
            let (code, sizes, message) = linked(&lld, &work, "refused-ref", &[option]);
            assert_eq!(code, Some(1), "{option}: the reference linked it: {message}");
            assert!(sizes.is_none(), "{option}: the reference wrote an image anyway");
        }
    }
}

/// The same values in an image that keeps its base relocations: the sizes
/// land in the header whether the link is fixed or moveable.
#[test]
fn a_relocatable_image_carries_the_asked_sizes() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let ours = Some(Path::new(env!("CARGO_BIN_EXE_mold-link")).to_path_buf());
    for program in [ours, tools.lld_link.clone()].into_iter().flatten() {
        let name = if program.file_name().is_some_and(|n| n == "mold-link.exe") {
            "reloc-ours"
        } else {
            "reloc-ref"
        };
        let out = work.dir.join(format!("{name}.exe"));
        let log = work.dir.join(format!("{name}-log"));
        let mut args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:entry".into(),
            "/NODEFAULTLIB".into(),
            // No `/FIXED` here: relocations and ASLR stay in.
            "/STACK:2097152,65536".into(),
            "/HEAP:4194304,8192".into(),
            format!("/OUT:{}", out.to_string_lossy()),
        ];
        args.push(work.object("entry").to_string_lossy().into_owned());
        args.push(work.object("answer").to_string_lossy().into_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &args, &log);
        assert_eq!(code, Some(0), "{name}: {message}");
        let bytes = std::fs::read(&out).expect("the image could not be read back");
        assert_eq!(
            sizes(&bytes),
            (2097152, 65536, 4194304, 8192),
            "{name}: the asked sizes are not what the header says"
        );
    }
}
