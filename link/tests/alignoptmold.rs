//! `/ALIGN:<value>` — the option `coff-options-align.sh` found unsupported in
//! every spelling. Hex and decimal are accepted and land in
//! `SectionAlignment` with every virtual address, the image size, and the
//! run following them; the value after the comma is accepted and ignored as
//! both references ignore it; a non-number names itself; a power-of-two
//! mistake is refused by name; and a value under a section's own request is
//! refused naming the section, its request, and the value -- the MSVC side,
//! because the report asks for the refusing linker over the one that writes
//! an image the loader will not start. `alignopt.rs` keeps the default pair
//! and the DLL; this file pins the option, measured against `lld-link`.

mod common;

use common::{load, run, run_image, tools, work};
use std::path::{Path, PathBuf};

fn mold_and_lld(tools: &common::Tools) -> Vec<(&'static str, PathBuf)> {
    let mut cases = vec![("mold", PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        cases.push(("lld", lld));
    }
    cases
}

/// One EXE link over the fixture's base options plus the `/ALIGN:` under test.
fn link_exe(program: &Path, work: &common::Work, tag: &str, align: &str) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{tag}.log"));
    let args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        "/FIXED".into(),
        align.to_owned(),
        format!("/OUT:{}.exe", work.dir.join(tag).display()),
        work.object("entry").to_string_lossy().into_owned(),
        work.object("answer").to_string_lossy().into_owned(),
    ];
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(program, &owned, &log)
}

#[test]
fn an_align_value_moves_the_sections_it_promises() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    // The report's accepted spellings: hex, decimal, and pairs whose second
    // half both references ignore (file alignment stays 0x200).
    for (spec, want) in [
        ("/ALIGN:0x2000", 0x2000u32),
        ("/ALIGN:8192", 8192),
        ("/ALIGN:0x2000,0x400", 0x2000),
        ("/ALIGN:512,512", 512),
        ("/ALIGN:0x10000000", 0x1000_0000),
    ] {
        for (who, program) in mold_and_lld(&tools) {
            let tag = format!("align-{}", spec.replace('/', "_").replace(':', "_"));
            let (code, message) = link_exe(&program, &work, &tag, spec);
            assert_eq!(code, Some(0), "{who}: {spec} was refused: {message}");
            let image = work.dir.join(format!("{tag}.exe"));
            let loaded = load(&image).0;
            assert_eq!(loaded.section_alignment, want, "{who}: {spec} not in the header");
            assert_eq!(loaded.file_alignment, 512, "{who}: {spec} moved the file alignment");
            assert_eq!(loaded.size_of_image % want, 0, "{who}: {spec} left SizeOfImage unaligned");
            for (name, rva, offset, _ch, _vsize) in &loaded.sections {
                assert_eq!(
                    rva % want,
                    0,
                    "{who}: {spec} left {} unaligned",
                    String::from_utf8_lossy(name)
                );
                assert_eq!(
                    offset % 512,
                    0,
                    "{who}: raw data of {} off the file grid",
                    String::from_utf8_lossy(name)
                );
            }
            assert_eq!(run_image(&image), Some(42), "{who}: {spec} left an unrunnable image");
        }
    }
}

#[test]
fn a_value_under_a_sections_own_request_is_refused_by_name() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    // Condition 5, the MSVC side: `/ALIGN:1` cannot hold the fixture's
    // four-byte-aligned `.text`, so the link names the section, its request,
    // and the value. `lld-link` writes an image here that the OS refuses to
    // start; the report asks for the refusing side, so only mold is asserted.
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let (code, message) = link_exe(&mold, &work, "under", "/ALIGN:1");
    assert_eq!(code, Some(1), "the impossible alignment was accepted");
    assert!(message.contains(".text"), "the section was not named: {message}");
    assert!(message.contains("ALIGN:1"), "the value was not named: {message}");
    assert!(message.contains("4"), "the section's own request was not said: {message}");
    assert!(!work.dir.join("under.exe").exists(), "an image was written after all");
}

#[test]
fn values_that_are_not_numbers_or_not_powers_of_two_name_themselves() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    for (who, program) in mold_and_lld(&tools) {
        // A non-number and the empty value fail naming the value (the exit
        // code is the same as `lld-link`'s); so do a zero and a non-power.
        // Only mold is asked to name the value: `lld-link`'s own failures
        // say `invalid number` or `not a power of two` without the option.
        for (spec, said, tag) in [
            ("/ALIGN:abc", "abc", "letters"),
            ("/ALIGN:", "/ALIGN:", "empty"),
            ("/ALIGN:0", "0", "zero"),
            ("/ALIGN:100", "100", "not-power"),
        ] {
            let (code, message) = link_exe(&program, &work, &format!("bad-{tag}"), spec);
            assert_eq!(code, Some(1), "{who}: {spec} was accepted");
            if who == "mold" {
                assert!(message.contains(said), "{who}: {spec} did not name its value: {message}");
            }
            assert!(
                !work.dir.join(format!("bad-{tag}.exe")).exists(),
                "{who} wrote an image for {spec}"
            );
        }
    }
}

#[test]
fn a_dll_built_at_a_wider_page_answers_its_consumers() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "impliblink") else { return };
    let Some(lld) = tools.lld_link.clone() else { return };
    for (who, program) in mold_and_lld(&tools) {
        let tag = format!("dll-{who}");
        let log = work.dir.join(format!("{tag}.log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/NODEFAULTLIB".into(),
            "/ENTRY:dllentry".into(),
            "/DLL".into(),
            "/EXPORT:answer".into(),
            "/ALIGN:0x10000,0x1000".into(),
            format!("/IMPLIB:{}.lib", work.dir.join(&tag).display()),
            format!("/OUT:{}.dll", work.dir.join(&tag).display()),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who}: the aligned DLL failed: {message}");
        let dll = work.dir.join(format!("{tag}.dll"));
        let loaded = load(&dll).0;
        assert_eq!(loaded.section_alignment, 0x10000, "{who}: the DLL page is wrong");
        assert_eq!(loaded.size_of_image % 0x10000, 0, "{who}: the DLL size is off the page");
        // A consumer linked against the import library runs (42), which is
        // the loader agreeing the declared alignment matches the bytes.
        let exe = work.dir.join(format!("{tag}-use.exe"));
        let use_log = work.dir.join(format!("{tag}-use.log"));
        let cargs: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:entry".into(),
            "/NODEFAULTLIB".into(),
            format!("/OUT:{}", exe.display()),
            work.object("consumer").to_string_lossy().into_owned(),
            work.dir.join(format!("{tag}.lib")).to_string_lossy().into_owned(),
        ];
        let consumer: Vec<&str> = cargs.iter().map(String::as_str).collect();
        let (code, message) = run(&lld, &consumer, &use_log);
        assert_eq!(code, Some(0), "{who}: the consumer did not link: {message}");
        assert_eq!(run_image(&exe), Some(42), "{who}: the consumer did not run");
    }
}
