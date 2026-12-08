//! Guard tables, relocated CRT fields, and non-rebased constants.
mod common;
use common::*;
use std::fs;
use std::process::Command;

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}
fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

fn check(enabled: bool, longjmp: bool, ehcont: bool, guard_options: &[&str]) {
    let Some(tools) = tools() else {
        eprintln!("skipped: no assembler");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let source = work.dir.join("guard.s");
    fs::write(
        &source,
        r#"
.def @feat.00; .scl 3; .type 0; .endef
.set @feat.00, 0x4800
.text
.globl entry, helper_a, helper_b
entry:
 subq $40, %rsp
 call helper_a
 call helper_b
 addq $40, %rsp
 ret
 .p2align 4
helper_a:
 movl $21, %eax
 ret
 .p2align 4
helper_b:
 addl $21, %eax
 ret
.section .gfids$y,"dr"
.symidx entry
.symidx helper_b
.symidx helper_a
.symidx helper_b
.section .gljmp$y,"dr"
.symidx helper_a
.section .gehcont$y,"dr"
.symidx helper_b
.section .00cfg,"dr"
.p2align 3
.globl _load_config_used
_load_config_used:
.long 0x140
.zero 0x6c
.quad check_slot
.quad dispatch_slot
.quad __guard_fids_table
.quad __guard_fids_count
.long __guard_flags
.zero 0xc
.quad __guard_iat_table
.quad __guard_iat_count
.quad __guard_longjmp_table
.quad __guard_longjmp_count
.zero 0x38
.quad __enclave_config
.zero 0x8
.quad __guard_eh_cont_table
.quad __guard_eh_cont_count
.zero 0x28
.section .rdata,"dr"
check_slot:
.quad check_stub
dispatch_slot:
.quad dispatch_stub
.text
check_stub:
ret
dispatch_stub:
jmp *%rax
"#,
    )
    .unwrap();
    let object = work.dir.join("guard.obj");
    let assembled = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(&source)
        .arg("-o")
        .arg(&object)
        .output()
        .unwrap();
    assert!(assembled.status.success(), "{}", String::from_utf8_lossy(&assembled.stderr));
    let ours = std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    for (label, linker) in [("mold", Some(&ours)), ("lld", tools.lld_link.as_ref())] {
        let Some(linker) = linker else { continue };
        if !enabled && label == "lld" {
            continue;
        }
        let out = work.dir.join(format!("{label}-{enabled}-{longjmp}-{ehcont}.exe"));
        let result = Command::new(linker)
            .args([
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:entry",
                "/NODEFAULTLIB",
                "/WX",
                "/FIXED:NO",
            ])
            .args(guard_options)
            .arg(format!("/OUT:{}", out.display()))
            .arg(&object)
            .output()
            .unwrap();
        assert!(result.status.success(), "{label}: {}", String::from_utf8_lossy(&result.stderr));
        assert!(result.stderr.is_empty(), "{label}: {}", String::from_utf8_lossy(&result.stderr));
        let (image, bytes) = load(&out);
        assert_eq!(image.dll_characteristics & 0x4000 != 0, enabled);
        let cfg_rva = image.directories.iter().find(|d| d.0 == 10).unwrap().1;
        let at = image.offset_of(cfg_rva).unwrap();
        let table = u64_at(&bytes, at + 0x80);
        let count = u64_at(&bytes, at + 0x88);
        let flags = u32_at(&bytes, at + 0x90);
        let lj_table = u64_at(&bytes, at + 0xb0);
        let lj_count = u64_at(&bytes, at + 0xb8);
        let eh_table = u64_at(&bytes, at + 0x108);
        let eh_count = u64_at(&bytes, at + 0x110);
        assert_eq!(flags & 0x10000 != 0, longjmp, "{label}");
        assert_eq!(flags & 0x400000 != 0, ehcont, "{label}");
        if longjmp {
            assert_eq!(lj_count, 1, "{label}");
            let start = image.offset_of((lj_table - image.image_base) as u32).unwrap();
            let entry = image.offset_of(image.entry_rva).unwrap();
            let helper_a =
                image.entry_rva.wrapping_add(9).wrapping_add(u32_at(&bytes, entry + 5));
            assert_eq!(u32_at(&bytes, start), helper_a, "{label}");
        } else {
            assert_eq!((lj_table, lj_count), (0, 0), "{label}");
        }
        if ehcont {
            assert_eq!(eh_count, 1, "{label}");
            let start = image.offset_of((eh_table - image.image_base) as u32).unwrap();
            let entry = image.offset_of(image.entry_rva).unwrap();
            let helper_b =
                image.entry_rva.wrapping_add(14).wrapping_add(u32_at(&bytes, entry + 10));
            assert_eq!(u32_at(&bytes, start), helper_b, "{label}");
        } else {
            assert_eq!((eh_table, eh_count), (0, 0), "{label}");
        }
        if enabled {
            assert_eq!(flags & 0x500, 0x500);
            assert!(table >= image.image_base);
            assert!(count >= 2);
            let start = image.offset_of((table - image.image_base) as u32).unwrap();
            let rvas: Vec<_> = (0..count as usize).map(|i| u32_at(&bytes, start + i * 4)).collect();
            assert!(rvas.windows(2).all(|pair| pair[0] < pair[1]));
            // Decode the two calls, independently of symbol placement and linker padding.
            let entry = image.offset_of(image.entry_rva).unwrap();
            for off in [5usize, 10] {
                let target = (i64::from(image.entry_rva)
                    + off as i64
                    + 4
                    + i64::from(u32_at(&bytes, entry + off) as i32))
                    as u32;
                assert!(rvas.contains(&target), "{label}: helper absent from {rvas:?}");
            }
        } else {
            assert_eq!((table, count, flags), (0, 0, 0));
        }
        assert!(image.sections.iter().all(|s| {
            ![b".gfids".as_slice(), b".giats", b".gljmp", b".gehcont"]
                .iter()
                .any(|prefix| s.0.starts_with(prefix))
        }));
        let mut relocs = Vec::new();
        if let Some(&(_, rva, size)) = image.directories.iter().find(|d| d.0 == 5) {
            let start = image.offset_of(rva).unwrap();
            let mut pos = start;
            while pos < start + size as usize {
                let page = u32_at(&bytes, pos);
                let length = u32_at(&bytes, pos + 4) as usize;
                assert!(length >= 8);
                for pair in bytes[pos + 8..pos + length].as_chunks::<2>().0 {
                    let value = u16::from_le_bytes(*pair);
                    if value >> 12 != 0 {
                        relocs.push(page + u32::from(value & 0xfff));
                    }
                }
                pos += length;
            }
        }
        assert_eq!(relocs.contains(&(cfg_rva + 0x80)), enabled);
        assert!(!relocs.contains(&(cfg_rva + 0x88)));
        assert!(!relocs.contains(&(cfg_rva + 0x90)));
        assert_eq!(relocs.contains(&(cfg_rva + 0xb0)), longjmp);
        assert!(!relocs.contains(&(cfg_rva + 0xb8)));
        assert_eq!(relocs.contains(&(cfg_rva + 0x108)), ehcont);
        assert!(!relocs.contains(&(cfg_rva + 0x110)));
        assert_eq!(run_image(&out), Some(42), "{label}");
    }
}

#[test]
fn guard_cf_builds_sorted_fids_table_and_patches_load_config() {
    check(true, true, false, &["/GUARD:CF"]);
}
#[test]
fn guard_cf_nolongjmp_omits_longjmp_table_and_flag() {
    check(true, false, false, &["/GUARD:CF,NOLONGJMP"]);
}
#[test]
fn guard_cf_longjmp_after_nolongjmp_reenables_table() {
    check(true, true, false, &["/GUARD:CF,NOLONGJMP", "/GUARD:LONGJMP"]);
}
#[test]
fn guard_ehcont_builds_continuation_table() {
    check(true, true, true, &["/GUARD:CF,EHCONT"]);
}
#[test]
fn guard_no_resolves_guard_symbols_to_zero_without_base_relocs() {
    check(false, false, false, &["/GUARD:NO"]);
}
