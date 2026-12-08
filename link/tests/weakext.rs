//! Stage 2's weak-external check: a symbol table can ask for a name and
//! name, in the same record, what to fall back on. Two spellings occur in
//! objects built on this machine, and both are checked against `lld-link`.

mod common;

use std::fs;

use common::*;
use mold_coff::coff::{
    FileHeader, IMAGE_SYM_CLASS_WEAK_EXTERNAL, IMAGE_WEAK_EXTERN_SEARCH_ALIAS,
    IMAGE_WEAK_EXTERN_SEARCH_LIBRARY, IMAGE_WEAK_EXTERN_SEARCH_NOLIBRARY, SymbolRecord,
    record_from_bytes,
};

/// `.weak wanted`, as an assembler writes it: the object asks for `wanted`
/// and leaves a marker naming what it would fall back on, which lives in a
/// section of no kind. A definition elsewhere answers the name.
#[test]
fn a_weak_reference_is_answered_by_a_real_definition() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "weakext") else {
        eprintln!("skipped: the weak-external fixtures could not be assembled");
        return;
    };

    let out = work.dir.join("weakref.exe");
    link_ours(
        &work,
        &out,
        &[&work.object("entry"), &work.object("weakref"), &work.object("definewanted")],
    );
    assert_eq!(run_image(&out), Some(42), "the weak reference was not answered");

    let reference = work.dir.join("weakref-ref.exe");
    if link_reference(
        &tools,
        &work,
        &reference,
        &[&work.object("entry"), &work.object("weakref"), &work.object("definewanted")],
    ) {
        assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
    }
}

/// The same shape with nothing to answer it. Both `link.exe` and `lld-link`
/// produce an image with an unconditional call to the zero default. Check
/// link compatibility without executing that call.
#[test]
fn a_weak_reference_with_no_answer_is_named() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "weakext") else {
        eprintln!("skipped: the weak-external fixtures could not be assembled");
        return;
    };

    let out = work.dir.join("weaknone.exe");
    let inputs: [&std::path::Path; 2] = [&work.object("entry"), &work.object("weakref")];
    link_ours(&work, &out, &inputs);
    assert!(out.is_file());
    let reference = work.dir.join("weaknone-ref.exe");
    if link_reference(&tools, &work, &reference, &inputs) {
        assert!(reference.is_file());
    }
}

#[test]
fn an_undefined_weak_pointer_resolves_to_null_without_base_reloc() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found");
        return;
    };
    let Some(work) = work(&tools, "weakext") else {
        panic!("the weak-external fixtures could not be assembled");
    };
    for (name, source) in [
        (
            "entry_weak",
            r#"
.weak opt_hook
.section .rdata$.refptr.opt_hook,"dr"
.p2align 3
hook_pointer:
    .quad opt_hook
.text
.globl entry
entry:
    subq $40, %rsp
    movq hook_pointer(%rip), %rax
    testq %rax, %rax
    jnz call_hook
    movl $42, %eax
    addq $40, %rsp
    ret
call_hook:
    callq *%rax
    addq $40, %rsp
    ret
"#,
        ),
        ("strong_hook", ".text\n.globl opt_hook\nopt_hook:\n    movl $43, %eax\n    ret\n"),
    ] {
        let source_path = work.dir.join(format!("{name}.s"));
        let object_path = work.dir.join(format!("{name}.obj"));
        fs::write(&source_path, source).expect("write assembly");
        let (code, text) = run(
            &tools.clang,
            &[
                "--target=x86_64-pc-windows-msvc",
                "-c",
                source_path.to_str().unwrap(),
                "-o",
                object_path.to_str().unwrap(),
            ],
            &work.dir.join(format!("{name}-assembly.log")),
        );
        assert_eq!(code, Some(0), "assembly failed: {text}");
    }
    let entry = work.dir.join("entry_weak.obj");
    let strong = work.dir.join("strong_hook.obj");
    for (name, inputs, expected) in [
        ("undefined", vec![entry.as_path()], 42),
        ("defined", vec![entry.as_path(), strong.as_path()], 43),
    ] {
        let out = work.dir.join(format!("{name}.exe"));
        link_ours_optioned(&work, &out, &["/FIXED:NO"], &inputs);
        assert_eq!(run_image(&out), Some(expected));
        if expected == 42 {
            let (loaded, bytes) = load(&out);
            let pointer_rva = loaded.sections.iter().find(|s| s.0 == b".rdata").unwrap().1;
            let pointer_offset = loaded.offset_of(pointer_rva).unwrap();
            assert_eq!(&bytes[pointer_offset..pointer_offset + 8], &[0; 8]);
            if let Some(&(_, rva, size)) = loaded
                .directories
                .iter()
                .find(|d| d.0 == mold_coff::coff::IMAGE_DIRECTORY_ENTRY_BASERELOC)
            {
                let start = loaded.offset_of(rva).expect("base relocation directory is mapped");
                let end = start + size as usize;
                let mut at = start;
                while at < end {
                    assert!(at + 8 <= end, "truncated base relocation block");
                    let page = u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
                    let size =
                        u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
                    assert!(size >= 8 && size.is_multiple_of(2) && at + size <= end);
                    for entry in bytes[at + 8..at + size].as_chunks::<2>().0 {
                        let entry = u16::from_le_bytes(*entry);
                        if entry >> 12 != 0 {
                            assert_ne!(page + u32::from(entry & 0xfff), pointer_rva);
                        }
                    }
                    at += size;
                }
            }
        }
        let reference = work.dir.join(format!("{name}-ref.exe"));
        if link_reference_optioned(&tools, &work, &reference, &["/FIXED:NO"], &inputs) {
            assert_eq!(run_image(&reference), Some(expected));
        }
    }
}

/// `cl.exe`'s spelling, which is what `libcmt.lib` uses: the auxiliary
/// record of the weak external names the alternate symbol by its index in
/// the same object's symbol table. This adds that pair to a real object
/// rather than describing it in prose, because the reader has to agree with
/// what `lld-link` does with the same bytes.
#[test]
fn a_weak_external_naming_its_alternate_answers_the_name() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "weakext") else {
        eprintln!("skipped: the weak-external fixtures could not be assembled");
        return;
    };

    let weak_obj = work.dir.join("weakalt.obj");
    add_weak_external(&work.object("provider"), &weak_obj, b"wanted", b"real");

    let out = work.dir.join("weakalt.exe");
    link_ours(&work, &out, &[&work.object("entry"), &weak_obj]);
    assert_eq!(run_image(&out), Some(42), "the alternate did not answer the weak name");

    let reference = work.dir.join("weakalt-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("entry"), &weak_obj]) {
        assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
    }
}

/// Copies `from` and appends two symbol records to its symbol table: a weak
/// external named `weak`, whose auxiliary record points at the record of
/// `alternate` -- already in that table.
fn add_weak_external(from: &std::path::Path, to: &std::path::Path, weak: &[u8], alternate: &[u8]) {
    let bytes = fs::read(from).expect("the fixture object could not be read");
    let header = record_from_bytes::<FileHeader>(&bytes);
    let table = header.pointer_to_symbol_table.get() as usize;
    let count = header.number_of_symbols.get() as usize;
    assert_ne!(table, 0, "the fixture has no symbol table");

    // The reader numbers records the way the format does, counting the
    // auxiliary records that follow a symbol, which is what an index in an
    // auxiliary record refers to.
    let object = mold_coff::reader::parse("provider.obj", &bytes).expect("the fixture object");
    let Some(target) = object.symbols.iter().find(|sym| sym.name == alternate) else {
        panic!("{} does not define {}", from.display(), String::from_utf8_lossy(alternate));
    };
    let index = target.index as u32;

    let mut record = [0u8; 18];
    record[0..weak.len().min(8)].copy_from_slice(&weak[..weak.len().min(8)]);
    record[16] = IMAGE_SYM_CLASS_WEAK_EXTERNAL;
    record[17] = 1;
    let mut aux = [0u8; 18];
    aux[0..4].copy_from_slice(&index.to_le_bytes());

    let table_end = table + count * size_of::<SymbolRecord>();
    let mut out = bytes[..table_end].to_vec();
    out.extend_from_slice(&record);
    out.extend_from_slice(&aux);
    out.extend_from_slice(&bytes[table_end..]);

    // The count lives at a fixed offset of the file header, which is the
    // only number the copy has to change.
    out[12..16].copy_from_slice(&((count + 2) as u32).to_le_bytes());

    fs::write(to, &out).expect("the weak-external object could not be written");
}

fn add_weak_external_with_search(
    from: &std::path::Path,
    to: &std::path::Path,
    weak: &[u8],
    alternate: &[u8],
    search_type: u32,
) {
    let bytes = fs::read(from).expect("the fixture object could not be read");
    let header = record_from_bytes::<FileHeader>(&bytes);
    let table = header.pointer_to_symbol_table.get() as usize;
    let count = header.number_of_symbols.get() as usize;
    let object = mold_coff::reader::parse("provider.obj", &bytes).expect("the fixture object");
    let target = object
        .symbols
        .iter()
        .find(|sym| sym.name == alternate)
        .expect("alternate symbol present");
    let index = target.index as u32;

    let mut record = [0u8; 18];
    record[0..weak.len().min(8)].copy_from_slice(&weak[..weak.len().min(8)]);
    record[16] = IMAGE_SYM_CLASS_WEAK_EXTERNAL;
    record[17] = 1;
    let mut aux = [0u8; 18];
    aux[0..4].copy_from_slice(&index.to_le_bytes());
    aux[4..8].copy_from_slice(&search_type.to_le_bytes());

    let table_end = table + count * size_of::<SymbolRecord>();
    let mut out = bytes[..table_end].to_vec();
    out.extend_from_slice(&record);
    out.extend_from_slice(&aux);
    out.extend_from_slice(&bytes[table_end..]);
    out[12..16].copy_from_slice(&((count + 2) as u32).to_le_bytes());
    fs::write(to, &out).expect("the weak-external object could not be written");
}

#[test]
fn weak_search_nolibrary_suppresses_archive_while_search_library_pulls_member() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found");
        return;
    };
    if tools.ar.is_none() {
        eprintln!("skipped: no archiver found");
        return;
    }
    let Some(work) = work(&tools, "weakext") else {
        eprintln!("skipped: the weak-external fixtures could not be assembled");
        return;
    };

    // Assemble a caller that returns `wanted()`'s exit code directly, a
    // fallback provider defining `real` returning 42, and a static library
    // defining `wanted` returning 99.
    let caller_src = work.dir.join("weak_caller.s");
    let caller_obj = work.dir.join("weak_caller.obj");
    let prov_src = work.dir.join("weak_prov.s");
    let prov_obj = work.dir.join("weak_prov.obj");
    let lib_src = work.dir.join("libwanted.s");
    let lib_obj = work.dir.join("libwanted.obj");
    fs::write(&caller_src, ".text\n.globl entry\nentry:\n jmp wanted\n").unwrap();
    fs::write(&prov_src, ".text\n.globl real\nreal:\n movl $42, %eax\n ret\n").unwrap();
    fs::write(&lib_src, ".text\n.globl wanted\nwanted:\n movl $99, %eax\n ret\n").unwrap();
    for (name, src, obj) in [
        ("caller", &caller_src, &caller_obj),
        ("prov", &prov_src, &prov_obj),
        ("libwanted", &lib_src, &lib_obj),
    ] {
        let (code, text) = run(
            &tools.clang,
            &[
                "--target=x86_64-pc-windows-msvc",
                "-c",
                src.to_str().unwrap(),
                "-o",
                obj.to_str().unwrap(),
            ],
            &work.dir.join(format!("{name}.log")),
        );
        assert_eq!(code, Some(0), "assembly failed for {name}: {text}");
    }
    let lib = work.dir.join("libwanted.lib");
    assert!(archive(&tools, &lib, &[lib_obj.as_path()]), "archive creation failed");

    // Attach `wanted` as a weak external pointing to `real` with each search
    // mode and verify archive selection matches `lld-link`.
    for (tag, search_type, expected) in [
        ("nolib", IMAGE_WEAK_EXTERN_SEARCH_NOLIBRARY, 42),
        ("alias", IMAGE_WEAK_EXTERN_SEARCH_ALIAS, 42),
        ("library", IMAGE_WEAK_EXTERN_SEARCH_LIBRARY, 99),
    ] {
        let weak_obj = work.dir.join(format!("weak_{tag}.obj"));
        add_weak_external_with_search(&prov_obj, &weak_obj, b"wanted", b"real", search_type);
        let ours = work.dir.join(format!("weak_{tag}.exe"));
        let inputs = [caller_obj.clone(), weak_obj.clone(), lib.clone()];
        let refs: Vec<&std::path::Path> = inputs.iter().map(|p| p.as_path()).collect();
        link_ours(&work, &ours, &refs);
        assert_eq!(run_image(&ours), Some(expected), "mold-link mismatch for {tag}");

        // `lld-link` suppresses archive lookup for all weak externals (even
        // `SEARCH_LIBRARY`), whereas `mold-link` follows the PE/COFF spec and
        // searches archives for `SEARCH_LIBRARY` while suppressing lookup for
        // `SEARCH_NOLIBRARY` and `SEARCH_ALIAS`.
        if search_type != IMAGE_WEAK_EXTERN_SEARCH_LIBRARY {
            let reference = work.dir.join(format!("weak_{tag}_ref.exe"));
            if link_reference(&tools, &work, &reference, &refs) {
                assert_eq!(run_image(&reference), Some(expected), "lld-link mismatch for {tag}");
            }
        }
    }
}
