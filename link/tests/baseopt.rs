//! The requested base itself (`COFF-TEST coff-options-base.sh`). The
//! inspector's `imgbase.rs` pins the conventional base of a link that asks
//! for nothing and the space form of a module definition `BASE` statement;
//! this file pins the asked-for addresses: `/BASE:` lands in the header in
//! both spellings, the image still runs, a DLL at a requested base still
//! answers a consumer linked against its library, the size after a comma is
//! ignored, and bases no loader can start an image at -- which `lld-link`
//! writes or silently drops -- are refused naming the value, the way
//! `link.exe` does.

mod common;

use common::{Tools, Work, run, run_image, tools, work};
use std::path::Path;

/// `OptionalHeader.ImageBase`: the optional header begins at `e_lfanew` + 24
/// and the base sits 24 bytes into it, 64 bits wide.
fn image_base(image: &Path) -> u64 {
    let bytes = std::fs::read(image).expect("the image could not be read back");
    let at = u32::from_le_bytes(bytes[0x3C..0x40].try_into().expect("mz header")) as usize;
    u64::from_le_bytes(bytes[at + 48..at + 56].try_into().expect("pe header"))
}

/// Links the `rel32` fixtures with extra options ahead of the inputs.
#[allow(clippy::type_complexity)]
fn linked(
    program: &Path,
    work: &Work,
    name: &str,
    extra: &[&str],
) -> (Option<i32>, Option<u64>, String) {
    let out = work.dir.join(format!("{name}.exe"));
    let log = work.dir.join(format!("{name}-log"));
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        "/FIXED".into(),
    ];
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args.push(format!("/OUT:{}", out.to_string_lossy()));
    args.push(work.object("entry").to_string_lossy().into_owned());
    args.push(work.object("answer").to_string_lossy().into_owned());
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &args, &log);
    let base = out.is_file().then(|| image_base(&out));
    (code, base, message)
}

/// Our link asks for the address and the image still answers 42. The
/// reference asks for the same address with the same spelling; both
/// images carry it.
#[track_caller]
fn both_ask_for(tools: &Tools, work: &Work, name: &str, extra: &[&str], want: u64) {
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let (code, base, message) = linked(ours, work, &format!("{name}-ours"), extra);
    assert_eq!(code, Some(0), "our link of {name} failed: {message}");
    assert_eq!(base, Some(want), "{name}: our header says otherwise");
    assert_eq!(
        run_image(&work.dir.join(format!("{name}-ours.exe"))),
        Some(42),
        "{name}: the image at the asked base does not run"
    );
    if let Some(lld) = tools.lld_link.clone() {
        let (code, theirs, message) = linked(&lld, work, &format!("{name}-ref"), extra);
        assert_eq!(code, Some(0), "the reference link of {name} failed: {message}");
        assert_eq!(theirs, Some(want), "{name}: the reference says otherwise");
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}

/// Hexadecimal, decimal, a `,size` nobody reads, and an address high in the
/// range all reach the header, and the image runs from where it asks.
#[test]
fn an_asked_base_lands_in_the_header_and_the_image_runs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    both_ask_for(&tools, &work, "hex", &["/BASE:0x20000000"], 0x2000_0000);
    both_ask_for(&tools, &work, "decimal", &["/BASE:536870912"], 0x2000_0000);
    both_ask_for(&tools, &work, "withsize", &["/BASE:0x20000000,0x100000"], 0x2000_0000);
    both_ask_for(&tools, &work, "high", &["/BASE:0x7FF00000000"], 0x7FF_0000_0000);
}

/// A DLL built at an asked base: the header carries it, and a consumer
/// linked against the library the same link wrote still runs to 42
/// (`COFF-TEST coff-options-base.sh`, the `dll-base` probe).
#[test]
fn a_dll_at_the_asked_base_still_answers_its_consumer() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "impliblink") else {
        eprintln!("skipped: the impliblink fixtures could not be assembled");
        return;
    };
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let dll = work.dir.join("base.dll");
    let lib = work.dir.join("base.lib");
    let log = work.dir.join("base-dll-log");
    let dll_args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/NODEFAULTLIB".into(),
        "/DLL".into(),
        "/ENTRY:dllentry".into(),
        "/EXPORT:answer".into(),
        "/BASE:0x280000000".into(),
        format!("/IMPLIB:{}", lib.to_string_lossy()),
        format!("/OUT:{}", dll.to_string_lossy()),
        work.object("answer").to_string_lossy().into_owned(),
    ];
    let owned: Vec<&str> = dll_args.iter().map(String::as_str).collect();
    let (code, message) = run(ours, &owned, &log);
    assert_eq!(code, Some(0), "the DLL link failed: {message}");
    assert_eq!(image_base(&dll), 0x2_8000_0000, "the DLL base did not land");

    // The consumer: the reference linker reads our library, and what comes
    // out runs against the DLL.
    let Some(lld) = tools.lld_link.clone() else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
        return;
    };
    let exe = work.dir.join("base-use.exe");
    let log = work.dir.join("base-use-log");
    let use_args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        format!("/OUT:{}", exe.to_string_lossy()),
        work.object("consumer").to_string_lossy().into_owned(),
        lib.to_string_lossy().into_owned(),
    ];
    let owned: Vec<&str> = use_args.iter().map(String::as_str).collect();
    let (code, message) = run(&lld, &owned, &log);
    assert_eq!(code, Some(0), "the consumer link failed: {message}");
    assert_eq!(run_image(&exe), Some(42), "the consumer does not run");
}

/// A value that is not a plain unsigned number: both linkers refuse, naming
/// it, and nothing is written.
#[test]
fn a_base_that_is_not_a_number_refuses_the_link_like_the_reference() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    for option in ["/BASE:abc", "/BASE:", "/BASE:-1"] {
        let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
        let (code, base, message) = linked(ours, &work, "notanumber-ours", &[option]);
        assert_eq!(code, Some(1), "{option}: {message}");
        assert_eq!(base, None, "{option}: an image was written anyway");
        assert!(message.contains("invalid number"), "{option}: {message}");
        if let Some(lld) = tools.lld_link.clone() {
            let (code, base, message) = linked(&lld, &work, "notanumber-ref", &[option]);
            assert_eq!(code, Some(1), "{option}: the reference linked it: {message}");
            assert_eq!(base, None, "{option}: the reference wrote an image anyway");
        }
    }
}

/// A number the loader cannot start an image at: `lld-link` writes `0` and
/// `0x1000` as asked and silently drops the 64-bit maximum to its default,
/// while `link.exe` refuses all three. This linker keeps the `link.exe`
/// side -- refusing names the value (the deliberate, reported divergence
/// from `lld-link`).
#[test]
fn a_base_the_loader_cannot_start_is_refused_naming_the_value() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    for option in ["/BASE:0", "/BASE:0x1000", "/BASE:0xFFFFFFFFFFFFFFFF"] {
        let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
        let (code, base, message) = linked(ours, &work, "unloadable-ours", &[option]);
        assert_eq!(code, Some(1), "{option}: {message}");
        assert_eq!(base, None, "{option}: an image was written anyway");
        assert!(
            message.contains(&option["/BASE:".len()..]),
            "{option}: the value is not named: {message}"
        );
    }
    // The reference's own line, recorded so the divergence stays measured:
    // `0` and `0x1000` produce images it cannot run and the maximum a
    // silently-defaulted base. Only the exit codes are asserted -- the
    // broken images are not something this test runs.
    if let Some(lld) = tools.lld_link.clone() {
        for option in ["/BASE:0", "/BASE:0x1000", "/BASE:0xFFFFFFFFFFFFFFFF"] {
            let (code, _, _) = linked(&lld, &work, "unloadable-ref", &[option]);
            assert_eq!(code, Some(0), "{option}: the reference refused what we record");
        }
    }
}

/// A module definition statement written with an `=` reads as the two-word
/// statement this linker already takes: accepted, ignored, the base left at
/// the conventional address, and the image still runs. (`lld-link` refuses
/// both spellings; the reference for this behaviour is `link.exe`.)
#[test]
fn a_module_definition_statement_written_with_an_equals_is_taken_and_moves_nothing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let def = work.dir.join("equals-form.def");
    std::fs::write(&def, "BASE=0x20000000\nEXPORTS\n").expect("the module definition file");
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let (code, base, message) =
        linked(ours, &work, "equals-form", &[&format!("/DEF:{}", def.to_string_lossy())]);
    assert_eq!(code, Some(0), "the `=` spelling was refused: {message}");
    assert_eq!(base, Some(0x0001_4000_0000), "a taken-and-ignored statement moved the base");
    assert_eq!(run_image(&work.dir.join("equals-form.exe")), Some(42), "the image does not run");
}
