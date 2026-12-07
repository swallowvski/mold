//! The stack and heap sizes a PE image advertises: `/STACK:<reserve>[,<commit>]`
//! and `/HEAP:<reserve>[,<commit>]` land in the four optional-header fields
//! `SizeOfStackReserve`, `SizeOfStackCommit`, `SizeOfHeapReserve` and
//! `SizeOfHeapCommit` (the ELF analogue is `tests/elf/stack-size.sh`, which
//! reads `-z stack-size=` out of the program header).
//!
//! What both reference linkers do was measured first: the defaults are
//! 1 MiB reserve / 4 KiB commit for both stack and heap; `reserve` alone leaves
//! `commit` alone; `0x…` is read as hex; a repeated option lets the last
//! occurrence win; an empty or non-numeric value fails naming the option. All
//! of that was measured against `lld-link` again on 2026-11-29, the requested
//! sizes included, and agrees option by option -- the refusing cases included.
//! The implementation side keeps the values pinned, so this file pins only the
//! defaults, which the implementation must keep matching afterwards.

mod common;

use common::{Work, options, run, tools, work};
use std::path::Path;

/// The four sizes, read straight from the PE header: `e_lfanew` at 0x3C, the
/// optional header at +24, and within it `SizeOfStackReserve` at +72,
/// `SizeOfStackCommit` at +80, `SizeOfHeapReserve` at +88 and
/// `SizeOfHeapCommit` at +96. All four are 64-bit fields in PE32+.
fn sizes(image: &[u8]) -> (u64, u64, u64, u64) {
    let lfanew = u32::from_le_bytes(image[0x3C..0x40].try_into().expect("mz header")) as usize;
    let opt = lfanew + 24;
    let field = |offset: usize| {
        u64::from_le_bytes(image[opt + offset..opt + offset + 8].try_into().expect("pe header"))
    };
    // A wrong offset shows up here: every one of these is a page multiple in a
    // default image.
    let stack_reserve = field(72);
    let stack_commit = field(80);
    let heap_reserve = field(88);
    let heap_commit = field(96);
    assert_eq!(stack_reserve % 4096, 0, "stack reserve {stack_reserve} is not page aligned");
    assert_eq!(heap_reserve % 4096, 0, "heap reserve {heap_reserve} is not page aligned");
    (stack_reserve, stack_commit, heap_reserve, heap_commit)
}

fn link_plain(
    program: &Path,
    work: &Work,
    name: &str,
    extra: &[&str],
) -> (Option<i32>, Vec<u8>, String) {
    let out = work.dir.join(format!("{name}.exe"));
    let log = work.dir.join(format!("{name}-log"));
    let mut args = options(&out);
    for value in extra {
        args.push((*value).to_string());
    }
    let answer = work.object("answer");
    args.push(work.object("entry").to_string_lossy().into_owned());
    args.push(answer.to_string_lossy().into_owned());
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &owned, &log);
    let bytes = std::fs::read(&out).unwrap_or_default();
    (code, bytes, message)
}

/// An image built without asking links the default sizes into the header, and
/// they are the same four numbers `lld-link` writes.
#[test]
fn a_default_image_advertises_the_default_stack_and_heap() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let (code, bytes, message) = link_plain(ours, &work, "default-ours", &[]);
    assert_eq!(code, Some(0), "the default link failed: {message}");
    let mine = sizes(&bytes);

    if let Some(lld) = tools.lld_link.clone() {
        let (code, bytes, message) = link_plain(&lld, &work, "default-ref", &[]);
        assert_eq!(code, Some(0), "the reference default link failed: {message}");
        assert_eq!(sizes(&bytes), mine, "the default sizes in our image differ from `lld-link`'s");
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
    assert_eq!(
        mine,
        (1048576, 4096, 1048576, 4096),
        "the documented defaults (1 MiB reserve, 4 KiB commit) are not what the image says"
    );
}

/// The same four numbers in an image that keeps its relocations, since a
/// relocatable image is what a real build produces.
#[test]
fn a_relocatable_image_advertises_the_same_defaults() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let out = work.dir.join("relocatable-ours.exe");
    let log = work.dir.join("relocatable-ours-log");
    // No `/FIXED` here: this is the shape a real build produces, with base
    // relocations and ASLR left in place.
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
    ];
    args.push(format!("/OUT:{}", out.to_string_lossy()));
    args.push(work.object("entry").to_string_lossy().into_owned());
    args.push(work.object("answer").to_string_lossy().into_owned());
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(ours, &owned, &log);
    assert_eq!(code, Some(0), "the relocatable link failed: {message}");
    let mine = sizes(&std::fs::read(&out).expect("the image could not be read back"));
    assert_eq!(
        mine,
        (1048576, 4096, 1048576, 4096),
        "an image that keeps its relocations lost the default stack and heap sizes"
    );

    if let Some(lld) = tools.lld_link.clone() {
        let ref_out = work.dir.join("relocatable-ref.exe");
        let mut ref_args: Vec<String> = args.clone();
        ref_args[args.iter().position(|a| a.starts_with("/OUT:")).expect("an /OUT: argument")] =
            format!("/OUT:{}", ref_out.to_string_lossy());
        let ref_owned: Vec<&str> = ref_args.iter().map(String::as_str).collect();
        let (code, message) = run(&lld, &ref_owned, &work.dir.join("relocatable-ref-log"));
        assert_eq!(code, Some(0), "the reference relocatable link failed: {message}");
        assert_eq!(
            sizes(&std::fs::read(&ref_out).expect("the reference image could not be read back")),
            mine,
            "the defaults in our relocatable image differ from `lld-link`'s"
        );
    }
}
