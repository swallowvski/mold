//! 段階 FIELD-2's acceptance in one place: a static of a size-zero type.
//! `rustc` files `pub static NOP: LogNop = LogNop;` in a COMDAT that holds
//! no bytes at all, and other units point at its address from their type
//! metadata. A linker that only lays out sections with bytes leaves the
//! name without an address and every relocation asking it dies; `lld-link`
//! places the empty section as a point of size zero, and so do we. The
//! second case is the same shape built by hand, where the point lands in a
//! group that holds nothing else: an image section with no bytes and no
//! zero-filled extent gets no table row at all -- a `VirtualSize` of zero
//! is a header the loader refuses (measured: the image fails to start) --
//! while the symbol still answers to the address that group would have had.
//!
//! Skipped, with the reason printed, where there is no rustc or no clang.

mod common;

use common::{crt_libs, run_image};
use std::path::Path;
use std::process::Command;

fn rustc() -> Option<std::path::PathBuf> {
    let found = common::cargo()?.parent()?.join("rustc.exe");
    found.is_file().then_some(found)
}

#[test]
fn a_size_zero_static_from_rustc_links_and_runs() {
    let Some(rustc) = rustc() else {
        eprintln!("skipped: no rustc beside the cargo on PATH");
        return;
    };
    if crt_libs().is_none() {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries to link against");
        return;
    }
    let dir = std::env::temp_dir().join(format!("mold-coff-zst-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    std::fs::write(dir.join("a.rs"), "pub struct Nop;\npub static NOP: Nop = Nop;\n")
        .expect("the library source");
    std::fs::write(
        dir.join("b.rs"),
        "use a::NOP;\n\n\
         fn main() {\n    \
         let p = std::hint::black_box(&NOP) as *const a::Nop;\n    \
         std::process::exit(if !p.is_null() { 42 } else { 7 });\n}\n",
    )
    .expect("the program source");
    let out = Command::new(&rustc)
        .current_dir(&dir)
        .args(["--edition", "2021", "--crate-type=rlib", "a.rs", "-o", "liba.rlib"])
        .output()
        .expect("rustc builds the rlib");
    assert!(out.status.success(), "rustc rlib: {}", String::from_utf8_lossy(&out.stderr));
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link")).display().to_string().replace('\\', "/");
    let out = Command::new(&rustc)
        .current_dir(&dir)
        .args(["--edition", "2021", "b.rs", "--extern", "a=liba.rlib", "-C", "debuginfo=0"])
        .args(["-C", &format!("linker={ours}")])
        .arg("-o")
        .arg("b.exe")
        .output()
        .expect("rustc links the program with our linker");
    assert!(out.status.success(), "the link failed: {}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(run_image(&dir.join("b.exe")), Some(42), "the program did not answer 42");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_named_section_answers_its_address_and_adds_no_header() {
    if crt_libs().is_none() {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries to link against");
        return;
    }
    let dir = std::env::temp_dir().join(format!("mold-coff-zst-synth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch directory");
    // The name sits at the start of a section that holds nothing; the
    // consumer only ever computes its address, exactly as a `rustc` type
    // metadata pointer does.
    std::fs::write(dir.join("zst.s"), "    .section .rdata,\"dr\"\n    .globl _ZST\n_ZST:\n")
        .expect("the definition source");
    std::fs::write(
        dir.join("use.s"),
        "    .text\n    .globl answer\nanswer:\n    leaq _ZST(%rip), %rax\n    \
         xorl %ecx, %ecx\n    cmpq %rcx, %rax\n    jz zero\n    movl $42, %eax\n    \
         ret\nzero:\n    movl $7, %eax\n    ret\n",
    )
    .expect("the consumer source");
    let assemble = |name: &str| {
        let out = Command::new("clang")
            .current_dir(&dir)
            .args(["--target=x86_64-pc-windows-msvc", "-c", name, "-o"])
            .arg(name.replace(".s", ".obj"))
            .output()
            .expect("clang assembles");
        assert!(
            out.status.success(),
            "assembling {name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    assemble("zst.s");
    assemble("use.s");
    let exe = dir.join("zst_exe.exe");
    let out = Command::new(env!("CARGO_BIN_EXE_mold-link"))
        .current_dir(&dir)
        .args([
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:answer",
            "/NODEFAULTLIB",
            "use.obj",
            "zst.obj",
        ])
        .arg(format!("/OUT:{}", exe.display()))
        .output()
        .expect("our linker runs");
    assert!(out.status.success(), "the link failed: {}", String::from_utf8_lossy(&out.stderr));
    // The only image section is `.text`: a group with no bytes and no
    // uninitialized extent earns no table row, and the address the
    // consumer compares against null sits where `.rdata` would have begun.
    let bytes = std::fs::read(&exe).expect("the image");
    let lfanew = i32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
    let table = lfanew + 4 + 20 + 240;
    let rows = u16::from_le_bytes(bytes[lfanew + 6..lfanew + 8].try_into().unwrap());
    assert_eq!(rows, 1, "an empty group wrote a header row");
    assert_eq!(&bytes[table..table + 6], b".text\0", "the one row is not .text");
    assert_eq!(run_image(&exe), Some(42), "the program did not answer 42");
    let _ = std::fs::remove_dir_all(&dir);
}
