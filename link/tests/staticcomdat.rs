//! Static COMDAT names are local to each input object, including after ICF.
mod common;

use common::{link_ours_optioned, link_reference_optioned, run_image, tools, work};
use mold_coff::{coff::IMAGE_SYM_CLASS_STATIC, comdat, reader};
use std::{fs, process::Command};

fn check_static_comdats(a: u64, b: u64) {
    let tools = tools().expect("COFF clang is required");
    assert!(tools.lld_link.is_some(), "lld-link is required");
    let work = work(&tools, "rel32").expect("assemble initial fixtures");
    // ANY on a static vtable (`??_7`) permits the identical case to exercise
    // per-section ICF redirection in both `mold-link` and `lld-link`;
    // NoDuplicates on `__unnamed_7` matches Chromium's object-local static
    // storage.
    let (selection, leader) =
        if a == b { ("discard", "??_7__unnamed_7") } else { ("one_only", "__unnamed_7") };
    for (name, value) in [("a", a), ("b", b)] {
        let source = format!(
            ".section .rdata,\"dr\",{selection},\"{leader}\"\n\
             \"{leader}\":\n .quad 0\nlocal_vtable:\n .quad {value}\n\
             .section .text,\"xr\",discard,get_{name}\n\
             .globl get_{name}\nget_{name}:\n movl local_vtable(%rip), %eax\n ret\n"
        );
        let input = work.dir.join(format!("{name}.s"));
        let object_path = work.dir.join(format!("{name}.obj"));
        fs::write(&input, source).unwrap();
        let output = Command::new(&tools.clang)
            .args(["--target=x86_64-pc-windows-msvc", "-c"])
            .arg(&input)
            .arg("-o")
            .arg(&object_path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let bytes = fs::read(&object_path).unwrap();
        let object = reader::parse("static.obj", &bytes).unwrap();
        let groups = comdat::all(&object, 8);
        let si = groups
            .iter()
            .position(|g| g.as_ref().is_some_and(|g| g.key == leader.as_bytes()))
            .expect("static leader");
        assert!(!groups[si].as_ref().unwrap().is_external);
        for (name, value) in [(leader.as_bytes(), 0), (b"local_vtable".as_slice(), 8)] {
            let sym = object.symbols.iter().find(|s| s.name == name).unwrap();
            assert_eq!(sym.record.storage_class, IMAGE_SYM_CLASS_STATIC);
            assert_eq!(sym.record.value.get(), value);
            assert_eq!(sym.record.section_number.get() as usize, si + 1);
        }
    }
    let entry = work.dir.join("entry.s");
    fs::write(&entry, ".text\n.globl entry\nentry:\n subq $40, %rsp\n call get_a\n movl %eax, 32(%rsp)\n call get_b\n addl 32(%rsp), %eax\n addq $40, %rsp\n ret\n").unwrap();
    let entry_obj = work.dir.join("entry.obj");
    let output = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(entry)
        .arg("-o")
        .arg(&entry_obj)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let a_obj = work.dir.join("a.obj");
    let b_obj = work.dir.join("b.obj");
    let inputs = [entry_obj.as_path(), a_obj.as_path(), b_obj.as_path()];
    let options = ["/OPT:REF", "/OPT:ICF"];
    let ours = work.dir.join("mold.exe");
    link_ours_optioned(&work, &ours, &options, &inputs);
    let reference = work.dir.join("lld.exe");
    assert!(link_reference_optioned(&tools, &work, &reference, &options, &inputs));
    if a == b {
        // Prove this case actually folded the static storage, rather than
        // merely executing two surviving copies with identical values.
        let value = a.to_le_bytes();
        let bytes = fs::read(&ours).unwrap();
        assert_eq!(bytes.windows(value.len()).filter(|w| *w == value).count(), 1);
    }
    if cfg!(windows) {
        assert_eq!(run_image(&ours), Some(42));
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn distinct_static_comdats_with_same_name_do_not_collide() {
    check_static_comdats(20, 22);
}

#[test]
fn identical_static_comdats_with_same_name_fold_safely_under_icf() {
    check_static_comdats(21, 21);
}

#[test]
fn external_comdat_loser_whose_winner_folds_under_icf_resolves() {
    let tools = tools().expect("COFF clang is required");
    assert!(tools.lld_link.is_some(), "lld-link is required");
    let work = work(&tools, "rel32").expect("assemble initial fixtures");
    let mut inputs = Vec::new();
    for (name, symbol, caller) in [
        (
            "survivor",
            "survivor_fn",
            ".text\n.globl call_survivor\ncall_survivor:\n jmp survivor_fn\n",
        ),
        ("winner", "dup_fn", ""),
        (
            "loser",
            "dup_fn",
            ".text\n.globl entry\nentry:\n subq $40, %rsp\n call dup_fn\n movl %eax, 32(%rsp)\n call call_survivor\n addl 32(%rsp), %eax\n addq $40, %rsp\n ret\n",
        ),
    ] {
        let source = work.dir.join(format!("{name}.s"));
        let object = work.dir.join(format!("{name}.obj"));
        fs::write(
            &source,
            format!(".section .text,\"xr\",discard,{symbol}\n.globl {symbol}\n{symbol}:\n movl $21, %eax\n ret\n{caller}"),
        )
        .unwrap();
        let output = Command::new(&tools.clang)
            .args(["--target=x86_64-pc-windows-msvc", "-c"])
            .arg(source)
            .arg("-o")
            .arg(&object)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        // In particular, the loser's call names its own defined COMDAT,
        // rather than an undefined external resolved directly by name.
        let bytes = fs::read(&object).unwrap();
        let parsed = reader::parse(name, &bytes).unwrap();
        let sym = parsed.symbols.iter().find(|s| s.name == symbol.as_bytes()).unwrap();
        assert!(reader::is_defined(sym));
        let groups = comdat::all(&parsed, 8);
        let group = groups[sym.record.section_number.get() as usize - 1].as_ref().unwrap();
        assert!(group.is_external);
        inputs.push(object);
    }
    let inputs: Vec<_> = inputs.iter().map(|p| p.as_path()).collect();
    let options = ["/OPT:REF", "/OPT:ICF"];
    let ours = work.dir.join("mold.exe");
    link_ours_optioned(&work, &ours, &options, &inputs);
    let reference = work.dir.join("lld.exe");
    assert!(link_reference_optioned(&tools, &work, &reference, &options, &inputs));
    // Only one copy of the identical function must remain after ICF.
    let bytes = fs::read(&ours).unwrap();
    assert_eq!(bytes.windows(6).filter(|w| *w == [0xb8, 21, 0, 0, 0, 0xc3]).count(), 1);
    if cfg!(windows) {
        assert_eq!(run_image(&ours), Some(42));
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn discarded_external_comdat_static_and_associative_symbols_resolve_precisely() {
    let tools = tools().expect("COFF clang is required");
    let work = work(&tools, "rel32").expect("assemble initial fixtures");

    // Winner defines external COMDAT `shared_fn` at a non-zero offset (4 bytes
    // into its `.text` section) and has TWO associative `.rdata$*` sections
    // (`.rdata$a` holding 111, `.rdata$b` holding 40).
    let winner_src = work.dir.join("winner.s");
    let winner_obj = work.dir.join("winner.obj");
    fs::write(
        &winner_src,
        r#"
.section .text,"xr",discard,shared_fn
.globl shared_fn
    movl $2, %eax
    ret
.p2align 2
shared_fn:
    movl $2, %eax
    ret

.section .rdata$a,"dr",associative,shared_fn
    .long 111

.section .rdata$b,"dr",associative,shared_fn
    .long 40
"#,
    )
    .unwrap();

    // Loser has `shared_fn` at offset 0 (different key offset from winner!) plus
    // both associative `.rdata$a` and `.rdata$b`. A live caller in `loser.obj`
    // references BOTH a static label inside loser's `.text` (which also collides
    // in name with an unrelated external `local_label` in `decoy.obj`!) AND a
    // static label inside loser's associative `.rdata$b`.
    let loser_src = work.dir.join("loser.s");
    let loser_obj = work.dir.join("loser.obj");
    fs::write(
        &loser_src,
        r#"
.section .text,"xr",discard,shared_fn
.globl shared_fn
shared_fn:
local_label:
    movl $99, %eax
    ret

.section .rdata$a,"dr",associative,shared_fn
    .long 999

.section .rdata$b,"dr",associative,shared_fn
assoc_b_val:
    .long 40

.text
.globl entry
entry:
    subq $40, %rsp
    call local_label
    addl assoc_b_val(%rip), %eax
    addq $40, %rsp
    ret
"#,
    )
    .unwrap();

    // Unrelated external symbol named `local_label` returning 77: loser's static
    // `local_label` inside the discarded external COMDAT must resolve to the
    // COMDAT winner's `.text` (returning 2), NEVER to this unrelated external!
    let decoy_src = work.dir.join("decoy.s");
    let decoy_obj = work.dir.join("decoy.obj");
    fs::write(
        &decoy_src,
        r#"
.text
.globl local_label
local_label:
    movl $77, %eax
    ret
"#,
    )
    .unwrap();

    for (src, obj) in [(&winner_src, &winner_obj), (&loser_src, &loser_obj), (&decoy_src, &decoy_obj)]
    {
        let out = Command::new(&tools.clang)
            .args(["--target=x86_64-pc-windows-msvc", "-c"])
            .arg(src)
            .arg("-o")
            .arg(obj)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    let ours = work.dir.join("comdat_static_assoc.exe");
    link_ours_optioned(
        &work,
        &ours,
        &["/OPT:REF", "/OPT:NOICF"],
        &[winner_obj.as_path(), loser_obj.as_path(), decoy_obj.as_path()],
    );
    if cfg!(windows) {
        // 2 (from winner's `.text` base) + 40 (from winner's `.rdata$b`) = 42.
        assert_eq!(run_image(&ours), Some(42));
    }
}
