//! Forced references must follow weak defaults and alternate names.
mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn compile(tools: &Tools, work: &Work, stem: &str, source: &str, extension: &str) -> PathBuf {
    let input = work.dir.join(format!("{stem}.{extension}"));
    let object = work.dir.join(format!("{stem}.obj"));
    fs::write(&input, source).unwrap();
    let output = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-ffunction-sections", "-c"])
        .arg(&input)
        .arg("-o")
        .arg(&object)
        .output()
        .expect("run clang");
    assert!(output.status.success(), "clang failed: {}", String::from_utf8_lossy(&output.stderr));
    object
}

fn setup() -> Option<(Tools, Work)> {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return None;
    };
    let work = work(&tools, "rel32").expect("assemble the existing rel32 fixtures");
    Some((tools, work))
}

fn check_both(tools: &Tools, work: &Work, extra: &[&str], inputs: &[&Path]) {
    let out = work.dir.join("ours.exe");
    link_ours_optioned(work, &out, extra, inputs);
    assert_eq!(run_image(&out), Some(42));
    let reference = work.dir.join("reference.exe");
    if link_reference_optioned(tools, work, &reference, extra, inputs) {
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn directive_include_of_weak_external_resolves_to_default_alias() {
    let Some((tools, work)) = setup() else { return };
    let weak = compile(
        &tools,
        &work,
        "weak",
        "__attribute__((weak)) int weak_helper(void) { return 17; }\n#pragma comment(linker, \"/INCLUDE:weak_helper\")\n",
        "c",
    );
    let bytes = fs::read(&weak).unwrap();
    let object = mold_coff::reader::parse("weak.obj", &bytes).unwrap();
    let aliases = object.weak_externals();
    let (_, target) =
        aliases.iter().find(|(name, _)| *name == b"weak_helper").expect("WeakExternal alias");
    assert!(target.starts_with(b".weak.weak_helper.default"));
    let symbol = object.symbols.iter().find(|symbol| symbol.name == *target).unwrap();
    assert!(symbol.record.section_number.get() > 0, "the fallback must be defined");
    let section = &object.sections[symbol.record.section_number.get() as usize - 1];
    assert_ne!(section.record.characteristics.get() & mold_coff::coff::IMAGE_SCN_LNK_COMDAT, 0);
    let weak_symbol = object.symbols.iter().find(|symbol| symbol.name == b"weak_helper").unwrap();
    assert_eq!(u32::from_le_bytes(weak_symbol.aux[4..8].try_into().unwrap()), 3, "Search: Alias");
    assert!(object.sections.iter().any(|section| {
        section.name == b".drectve" && holds_pattern(section.contents, b"/INCLUDE:weak_helper")
    }));
    check_both(
        &tools,
        &work,
        &["/OPT:REF"],
        &[&work.object("entry"), &work.object("answer"), &weak],
    );
}

#[test]
fn cli_include_with_alternatename_pulls_library_member() {
    let Some((tools, work)) = setup() else { return };
    let helper = compile(
        &tools,
        &work,
        "helper",
        ".text\n.globl real_helper\nreal_helper:\nmovl $19, %eax\nret\n",
        "s",
    );
    let lib = work.dir.join("helper.lib");
    assert!(archive(&tools, &lib, &[&helper]), "build the static library");
    check_both(
        &tools,
        &work,
        &["/INCLUDE:alias_helper", "/ALTERNATENAME:alias_helper=real_helper"],
        &[&work.object("entry"), &work.object("answer"), &lib],
    );
}

#[test]
fn include_of_alias_with_undefined_target_still_fails() {
    let Some((_tools, work)) = setup() else { return };
    let out = work.dir.join("missing.exe");
    let mut args = options(&out);
    args.extend([
        "/INCLUDE:alias_missing".to_owned(),
        "/ALTERNATENAME:alias_missing=still_missing".to_owned(),
        work.object("entry").to_string_lossy().into_owned(),
        work.object("answer").to_string_lossy().into_owned(),
    ]);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, text) =
        run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &work.dir.join("missing.log"));
    assert_ne!(code, Some(0), "an undefined forced alias succeeded");
    assert!(text.contains("alias_missing") && text.contains("/INCLUDE"), "{text}");
    assert!(!out.exists(), "a failed link wrote an executable");
}
