mod common;

use common::{Tools, Work, load, options, run_image, tools, work};
use mold_coff::coff::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn assemble(tools: &Tools, work: &Work, section: &str, directive: &str) -> PathBuf {
    let source = work.dir.join("attributes.s");
    let object = work.dir.join("attributes.obj");
    fs::write(
        &source,
        format!(
            r#"
.section {section},"dw"
answer:
 .long 42
.text
.globl entry
entry:
 movl answer(%rip), %eax
 ret
.section .drectve,"yn"
.ascii " {directive} "
"#
        ),
    )
    .unwrap();
    let result = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(source)
        .arg("-o")
        .arg(&object)
        .output()
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    object
}

fn link(linker: &Path, object: &Path, exe: &Path, extra: &[&str]) {
    let result = Command::new(linker)
        .args(options(exe))
        .arg("/WX")
        .args(extra)
        .arg(object)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{}: {stdout}{stderr}", linker.display());
    assert!(stdout.is_empty() && stderr.is_empty(), "{}: {stdout}{stderr}", linker.display());
}

fn attributes(exe: &Path, name: &[u8]) -> u32 {
    let (image, _) = load(exe);
    let section = image.sections.iter().find(|section| section.0 == name).unwrap();
    section.3
}

#[test]
fn drectve_section_r_clears_write_flag() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let mold = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let object = assemble(&tools, &work, "prot$m", "/SECTION:prot$m,R");
    let exe = work.dir.join("mold.exe");
    link(mold, &object, &exe, &[]);
    let access = IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE | IMAGE_SCN_MEM_EXECUTE;
    assert_eq!(attributes(&exe, b"prot") & access, IMAGE_SCN_MEM_READ);

    if let Some(lld) = &tools.lld_link {
        // LLD matches the merged name literally, even for a directive.
        let object = assemble(&tools, &work, "prot$m", "/SECTION:prot,R");
        let exe = work.dir.join("lld.exe");
        link(lld, &object, &exe, &[]);
        assert_eq!(attributes(&exe, b"prot") & access, IMAGE_SCN_MEM_READ);
    }
}

#[test]
fn cli_section_option_sets_and_clears_flags() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let object = assemble(&tools, &work, "mydata", "-sEcTiOn:mydata,RW");
    let mold = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let read = IMAGE_SCN_MEM_READ;
    let write = IMAGE_SCN_MEM_WRITE;
    let shared = IMAGE_SCN_MEM_SHARED;
    let discard = IMAGE_SCN_MEM_DISCARDABLE;
    let paged = IMAGE_SCN_MEM_NOT_PAGED;
    let cached = IMAGE_SCN_MEM_NOT_CACHED;
    let mask = read | write | shared | discard | paged | cached | IMAGE_SCN_MEM_EXECUTE;
    for (option, expected) in [
        ("/SECTION:mydata,R", read),
        ("/SECTION:mydata,RWS", read | write | shared),
        ("-section:mydata,!wSdpk!D!P!K!Sr", read),
        ("/SECTION:mydata,RW!Ww", read | write),
        ("/SECTION:mydata,!W", read),
    ] {
        let exe = work.dir.join("cli.exe");
        link(mold, &object, &exe, &[option]);
        assert_eq!(attributes(&exe, b"mydata") & mask, expected, "{option}");
        assert_eq!(run_image(&exe), Some(42), "{option}");
    }
}
