//! Locally defined symbols referenced through `__imp_` (LNK4217):
//! - `/OPT:REF` keeps the local COMDAT target alive when only `__imp_<sym>` is referenced.
//! - Dead COMDAT sections do not cause dead local `__imp_` slots to be emitted.
//! - `/MERGE:.bss=.rdata` does not alias synthesized slots over zero-initialized BSS data.
//! - `IMAGE_SYM_ABSOLUTE` local targets write their constant value without a `DIR64` base reloc.
mod common;

use common::{link_ours_optioned, link_reference_optioned, load, run_image, tools, work};
use mold_coff::coff::IMAGE_DIRECTORY_ENTRY_BASERELOC;
use std::{fs, process::Command};

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn base_reloc_rvas(image: &common::Loaded, bytes: &[u8]) -> Vec<u32> {
    let mut relocs = Vec::new();
    if let Some(&(_, rva, size)) =
        image.directories.iter().find(|d| d.0 == IMAGE_DIRECTORY_ENTRY_BASERELOC)
    {
        let start = image.offset_of(rva).expect("base reloc directory mapped");
        let mut pos = start;
        while pos < start + size as usize {
            let page = u32_at(bytes, pos);
            let len = u32_at(bytes, pos + 4) as usize;
            assert!(len >= 8 && len % 2 == 0);
            for pair in bytes[pos + 8..pos + len].as_chunks::<2>().0 {
                let entry = u16::from_le_bytes(*pair);
                if entry >> 12 != 0 {
                    relocs.push(page + u32::from(entry & 0xfff));
                }
            }
            pos += len;
        }
    }
    relocs
}

#[test]
fn local_imp_slot_survives_opt_ref_and_respects_bss_merge() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let src = work.dir.join("localimp.s");
    let obj = work.dir.join("localimp.obj");
    // `local_fn` is ONLY reached via `__imp_local_fn`; under `/OPT:REF`, GC
    // must keep `local_fn` alive. `dead_caller` references `__imp_dead_fn`,
    // which must be discarded along with `dead_fn`. `bss_guard` sits in `.bss`
    // merged into `.rdata` and must remain zero (never overwritten by the
    // synthesized `__imp_local_fn` slot).
    fs::write(
        &src,
        r#"
.section .rdata,"dr"
.p2align 3
rdata_head:
    .quad 0

.section .mybss,"bw"
.p2align 3
bss_guard:
    .space 16

.section .text,"xr",discard,local_fn
.globl local_fn
local_fn:
    movl $42, %eax
    ret

.section .text,"xr",discard,dead_fn
.globl dead_fn
dead_fn:
    movabsq $0x1122334455667788, %rax
    ret

.section .text,"xr",discard,dead_caller
.globl dead_caller
dead_caller:
    movq __imp_dead_fn(%rip), %rax
    jmp *%rax

.text
.globl entry
entry:
    subq $40, %rsp
    movq __imp_local_fn(%rip), %rax
    callq *%rax
    movl bss_guard(%rip), %ecx
    addl %ecx, %eax
    movl bss_guard+8(%rip), %ecx
    addl %ecx, %eax
    addq $40, %rsp
    ret
"#,
    )
    .unwrap();
    let assembled = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(&src)
        .arg("-o")
        .arg(&obj)
        .output()
        .unwrap();
    assert!(assembled.status.success(), "{}", String::from_utf8_lossy(&assembled.stderr));

    let options = ["/OPT:REF", "/FIXED:NO", "/MERGE:.mybss=.rdata"];
    let ours = work.dir.join("mold.exe");
    link_ours_optioned(&work, &ours, &options, &[obj.as_path()]);
    let (image, bytes) = load(&ours);

    // Dead COMDAT (`dead_fn`) must have been garbage-collected.
    let dead_marker = 0x1122_3344_5566_7788u64.to_le_bytes();
    assert!(
        !bytes.windows(dead_marker.len()).any(|w| w == dead_marker),
        "dead_fn survived /OPT:REF"
    );

    // Exactly one DIR64 base reloc for the single live `__imp_local_fn` slot.
    let relocs = base_reloc_rvas(&image, &bytes);
    assert_eq!(relocs.len(), 1, "expected exactly 1 DIR64 reloc for live __imp_ slot: {relocs:?}");

    // The slot must sit AFTER `rdata_head` (8 B) + merged `.mybss` (16 B).
    let rdata_rva = image.sections.iter().find(|s| s.0 == b".rdata").unwrap().1;
    let slot_rva = relocs[0];
    assert!(
        slot_rva >= rdata_rva + 24,
        "local __imp_ slot at {slot_rva:#x} aliased merged .mybss at {:#x}..{:#x}",
        rdata_rva + 8,
        rdata_rva + 24
    );
    let rdata_off = image.offset_of(rdata_rva).unwrap();
    assert_eq!(
        &bytes[rdata_off + 8..rdata_off + 24],
        &[0u8; 16],
        "merged .mybss bytes were overwritten"
    );

    if cfg!(windows) {
        assert_eq!(run_image(&ours), Some(42));
    }

    // Note: `lld-link` drops COMDAT `local_fn` under `/OPT:REF` when only
    // `__imp_local_fn` references it; verify `lld-link` parity with `/OPT:NOREF`.
    let reference = work.dir.join("lld.exe");
    let ref_options = ["/OPT:NOREF", "/FIXED:NO", "/MERGE:.mybss=.rdata"];
    if link_reference_optioned(&tools, &work, &reference, &ref_options, &[obj.as_path()])
        && cfg!(windows)
    {
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn local_imp_slot_to_absolute_symbol_emits_constant_without_base_reloc() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let src = work.dir.join("abs_imp.s");
    let obj = work.dir.join("abs_imp.obj");
    fs::write(
        &src,
        r#"
.globl abs_val
.set abs_val, 42
.text
.globl entry
entry:
    movq __imp_abs_val(%rip), %rax
    ret
"#,
    )
    .unwrap();
    let assembled = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(&src)
        .arg("-o")
        .arg(&obj)
        .output()
        .unwrap();
    assert!(assembled.status.success(), "{}", String::from_utf8_lossy(&assembled.stderr));

    let ours = work.dir.join("abs_imp.exe");
    link_ours_optioned(&work, &ours, &["/OPT:REF", "/FIXED:NO"], &[obj.as_path()]);
    let (image, bytes) = load(&ours);

    // An absolute symbol's synthesized `__imp_` slot holds the constant 42
    // with NO base relocation (rebasing must not alter a constant value).
    let relocs = base_reloc_rvas(&image, &bytes);
    assert!(relocs.is_empty(), "absolute __imp_ slot must not get a base reloc: {relocs:?}");

    let rdata_rva = image.sections.iter().find(|s| s.0 == b".rdata").unwrap().1;
    let rdata_off = image.offset_of(rdata_rva).unwrap();
    assert_eq!(u64_at(&bytes, rdata_off), 42);

    if cfg!(windows) {
        assert_eq!(run_image(&ours), Some(42));
    }
}
