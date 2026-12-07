//! Long COFF names remain distinct when serialized into PE and PDB sections.
mod common;

use common::{load, run_image, tools, work};
use std::fs;
use std::path::PathBuf;
use std::process::Command;

#[test]
fn long_section_names_truncate_to_eight_bytes_and_run() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let source = work.dir.join("longsecname.s");
    fs::write(
        &source,
        r#"
.section flags_help_cold,"xr"
cold_helper:
 movl $42, %eax
 ret
.section protected_memory,"dr"
first_data:
 .long 1
.section protected_other,"dr"
second_data:
 .long 2
.text
.globl entry
entry:
 subq $40, %rsp
 movl first_data(%rip), %eax
 movl second_data(%rip), %eax
 call cold_helper
 addq $40, %rsp
 ret
"#,
    )
    .unwrap();
    let object = work.dir.join("longsecname.obj");
    let assembled = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(&source)
        .arg("-o")
        .arg(&object)
        .output()
        .unwrap();
    assert!(assembled.status.success(), "{}", String::from_utf8_lossy(&assembled.stderr));

    let ours = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    for (label, linker) in [("mold", Some(&ours)), ("lld", tools.lld_link.as_ref())] {
        let Some(linker) = linker else { continue };
        let exe = work.dir.join(format!("{label}.exe"));
        let pdb = work.dir.join(format!("{label}.pdb"));
        let result = Command::new(linker)
            .args([
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:entry",
                "/NODEFAULTLIB",
                "/DEBUG",
                "/OPT:NOREF",
            ])
            .arg(format!("/OUT:{}", exe.display()))
            .arg(format!("/PDB:{}", pdb.display()))
            .arg(&object)
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(0),
            "{label}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        let (image, _) = load(&exe);
        assert_eq!(image.sections.iter().filter(|s| s.0 == b"flags_he").count(), 1, "{label}");
        assert_eq!(image.sections.iter().filter(|s| s.0 == b"protecte").count(), 2, "{label}");
        assert!(fs::metadata(&pdb).unwrap().len() > 0, "{label}: empty PDB");
        assert_eq!(run_image(&exe), Some(42), "{label}");
    }
}
