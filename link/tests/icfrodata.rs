//! `/OPT:ICF` must preserve distinct addresses for read-only data COMDATs
//! (such as `static constexpr int kTypeId = 0` type-identity tokens used by
//! Chromium's `performance_manager::GraphRegisteredImpl`), while still folding
//! executable COMDATs and C++ vtables (`??_7`) just like `lld-link` and MSVC.

mod common;

use common::{link_ours_optioned, link_reference_optioned, run_image, tools, work};
use std::fs;

#[test]
fn readonly_data_comdats_keep_distinct_addresses_under_icf() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: initial fixture could not be assembled");
        return;
    };

    let tu1_src = r#"
struct TagA { static constexpr int kTypeId = 0; };
const int* get_tag_a() { return &TagA::kTypeId; }
struct Base { virtual int value() const = 0; };
struct V1 : Base { int value() const override { return 7; } };
const void* get_vtable_a() { static V1 v; return *reinterpret_cast<const void* const*>(&v); }
inline int twin_a(int x) { return x + 13; }
int (*get_fn_a())(int) { return &twin_a; }
"#;
    let tu2_src = r#"
typedef unsigned long long u64;
struct TagB { static constexpr int kTypeId = 0; };
const int* get_tag_b() { return &TagB::kTypeId; }
struct Base { virtual int value() const = 0; };
struct V2 : Base { int value() const override { return 7; } };
const void* get_vtable_b() { static V2 v; return *reinterpret_cast<const void* const*>(&v); }
inline int twin_b(int x) { return x + 13; }
int (*get_fn_b())(int) { return &twin_b; }

const int* get_tag_a();
const void* get_vtable_a();
int (*get_fn_a())(int);

__attribute__((noinline)) static bool same_addr(const void* a, const void* b) {
    volatile u64 x = reinterpret_cast<u64>(a);
    volatile u64 y = reinterpret_cast<u64>(b);
    return x == y;
}

extern "C" int entry() {
    // Bit 0: `.rdata` `kTypeId` must NOT fold (0).
    // Bit 1: `??_7` vtables MUST fold (2).
    // Bit 2: `.text` inline twins MUST fold (4).
    int bits = 0;
    if (same_addr(get_tag_a(), get_tag_b())) bits |= 1;
    if (same_addr(get_vtable_a(), get_vtable_b())) bits |= 2;
    if (same_addr(reinterpret_cast<const void*>(get_fn_a()),
                  reinterpret_cast<const void*>(get_fn_b()))) bits |= 4;
    return bits == 6 ? 42 : bits;
}
"#;

    let mut objs = Vec::new();
    for (stem, src) in [("tu1", tu1_src), ("tu2", tu2_src)] {
        let src_path = work.dir.join(format!("{stem}.cpp"));
        let obj_path = work.dir.join(format!("{stem}.obj"));
        let log_path = work.dir.join(format!("{stem}.log"));
        fs::write(&src_path, src).unwrap();
        let (code, text) = common::run(
            &tools.clang,
            &[
                "--target=x86_64-pc-windows-msvc",
                "-c",
                "-O2",
                "-std=c++20",
                "-fno-rtti",
                "-ffunction-sections",
                "-fdata-sections",
                "-fno-addrsig",
                src_path.to_str().unwrap(),
                "-o",
                obj_path.to_str().unwrap(),
            ],
            &log_path,
        );
        assert_eq!(code, Some(0), "compile {stem}.cpp failed: {text}");
        objs.push(obj_path);
    }

    let inputs: Vec<&std::path::Path> = objs.iter().map(|p| p.as_path()).collect();
    let options = ["/OPT:REF", "/OPT:ICF"];
    let ours = work.dir.join("icfrodata-mold.exe");
    link_ours_optioned(&work, &ours, &options, &inputs);
    if cfg!(windows) {
        assert_eq!(
            run_image(&ours),
            Some(42),
            "mold-link /OPT:ICF must keep .rdata kTypeId distinct while folding vtables and code"
        );
    }
    if tools.lld_link.is_some() {
        let reference = work.dir.join("icfrodata-lld.exe");
        assert!(link_reference_optioned(&tools, &work, &reference, &options, &inputs));
        if cfg!(windows) {
            assert_eq!(run_image(&reference), Some(42), "lld-link reference check failed");
        }
    }
}
