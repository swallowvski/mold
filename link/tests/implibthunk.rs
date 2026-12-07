//! Imports first taken through an IAT reference must gain a thunk when a
//! subsequently extracted archive member references the plain function name.
mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};

struct Case(PathBuf);

impl Drop for Case {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assemble(tools: &Tools, dir: &Path, name: &str, body: &str) -> PathBuf {
    let source = dir.join(format!("{name}.s"));
    let object = dir.join(format!("{name}.obj"));
    fs::write(&source, format!(".text\n.globl {name}\n{name}:\n{body}\n")).unwrap();
    let args = [
        "--target=x86_64-pc-windows-msvc",
        "-c",
        source.to_str().unwrap(),
        "-o",
        object.to_str().unwrap(),
    ];
    let (code, message) = run(&tools.clang, &args, &dir.join(format!("{name}-asm.log")));
    assert_eq!(code, Some(0), "assembly failed: {message}");
    object
}

fn link(program: &Path, dir: &Path, stem: &str, inputs: &[PathBuf]) -> PathBuf {
    let out = dir.join(format!("{stem}.exe"));
    let mut args = options(&out);
    args.extend(inputs.iter().map(|p| p.to_str().unwrap().to_owned()));
    let refs: Vec<_> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &refs, &dir.join(format!("{stem}.log")));
    assert_eq!(code, Some(0), "{stem} link failed: {message}");
    out
}

fn branch_target(image: &Loaded, bytes: &[u8], instruction: u32, opcode: &[u8]) -> u32 {
    let at = image.offset_of(instruction).expect("instruction has file bytes");
    assert_eq!(&bytes[at..at + opcode.len()], opcode);
    let disp_at = at + opcode.len();
    let displacement = i32::from_le_bytes(bytes[disp_at..disp_at + 4].try_into().unwrap());
    u32::try_from(i64::from(instruction) + opcode.len() as i64 + 4 + i64::from(displacement))
        .expect("branch target is an RVA")
}

fn exercise(name: &str, depth: usize, reversed: bool, inspect: bool) {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler (set MOLD_COFF_CLANG)");
        return;
    };
    if tools.ar.is_none() {
        eprintln!("skipped: no archiver (set MOLD_COFF_LLVM_AR)");
        return;
    }
    let case =
        Case(std::env::temp_dir().join(format!("mold-implibthunk-{}-{name}", std::process::id())));
    fs::create_dir_all(&case.0).unwrap();
    let dir = &case.0;
    let entry_body = if reversed {
        "call WaitForMultipleObjects\njmp late"
    } else {
        "movq __imp_WaitForMultipleObjects(%rip), %rax\njmp late"
    };
    let entry = assemble(&tools, dir, "entry", entry_body);
    let last_body = if reversed {
        "jmp *__imp_WaitForMultipleObjects(%rip)"
    } else {
        "jmp WaitForMultipleObjects"
    };
    let late = assemble(&tools, dir, "late", if depth == 2 { "jmp leaf" } else { last_body });
    let a = dir.join("a.lib");
    assert!(archive(&tools, &a, &[&late]));
    let mut inputs = vec![entry, a];
    if depth == 2 {
        let leaf = assemble(&tools, dir, "leaf", last_body);
        let b = dir.join("b.lib");
        assert!(archive(&tools, &b, &[&leaf]));
        inputs.push(b);
    }
    let imports = dir.join("kernel32.lib");
    write_import_library(&imports, "WaitForMultipleObjects", "kernel32.dll", 0);
    // The synthetic library has no archive symbol index. mold scans its
    // members, while lld needs the index to discover the import member.
    let (code, message) = run(
        tools.ar.as_ref().unwrap(),
        &["s", imports.to_str().unwrap()],
        &dir.join("import-index.log"),
    );
    assert_eq!(code, Some(0), "indexing the import library failed: {message}");
    inputs.push(imports);
    let out = link(Path::new(env!("CARGO_BIN_EXE_mold-link")), dir, "mold", &inputs);
    if inspect {
        let (image, bytes) = load(&out);
        // entry's RIP-relative load names the IAT slot; its following jump
        // reaches late, whose jump must reach the generated indirect thunk.
        let iat = branch_target(&image, &bytes, image.entry_rva, &[0x48, 0x8b, 0x05]);
        let late = branch_target(&image, &bytes, image.entry_rva + 7, &[0xe9]);
        let thunk = branch_target(&image, &bytes, late, &[0xe9]);
        assert_eq!(branch_target(&image, &bytes, thunk, &[0xff, 0x25]), iat);
        let descriptor = image.offset_of(image.import_directory.0).unwrap();
        let first_thunk =
            u32::from_le_bytes(bytes[descriptor + 16..descriptor + 20].try_into().unwrap());
        assert_eq!(iat, first_thunk, "the thunk must use the imported function's IAT slot");
        let iat_at = image.offset_of(iat).unwrap();
        assert_ne!(&bytes[iat_at..iat_at + 8], &[0; 8]);
        let lld = tools.lld_link.as_ref().expect("lld-link required for the reference cross-check");
        link(lld, dir, "lld", &inputs);
    }
}

#[test]
fn delayed_plain_reference_upgrades_an_iat_import() {
    exercise("delayed", 1, false, true);
}

#[test]
fn multi_depth_archive_reference_upgrades_an_iat_import() {
    exercise("multi-depth", 2, false, false);
}

#[test]
fn plain_reference_before_delayed_iat_reference() {
    exercise("reversed", 1, true, false);
}

fn exercise_alias(name: &str, delayed: bool, iat_alias: bool) {
    let tools = tools().expect("COFF assembler required");
    let ar = tools.ar.as_ref().expect("archiver required");
    let lld = tools.lld_link.as_ref().expect("lld-link required for the reference cross-check");
    let case = Case(
        std::env::temp_dir().join(format!("mold-implibthunk-alias-{}-{name}", std::process::id())),
    );
    fs::create_dir_all(&case.0).unwrap();
    let dir = &case.0;
    let entry_body = match (delayed, iat_alias) {
        (false, _) => "jmp my_wait",
        (true, false) => "movq __imp_WaitForMultipleObjects(%rip), %rax\njmp late",
        (true, true) => "jmp late",
    };
    let entry = assemble(&tools, dir, "entry", entry_body);
    let mut inputs = vec![entry];
    if delayed {
        let body = if iat_alias { "movq my_imp(%rip), %rax\nret" } else { "jmp my_wait" };
        let late = assemble(&tools, dir, "late", body);
        let archive_path = dir.join("a.lib");
        assert!(archive(&tools, &archive_path, &[&late]));
        inputs.push(archive_path);
    }
    let imports = dir.join("kernel32.lib");
    write_import_library(&imports, "WaitForMultipleObjects", "kernel32.dll", 0);
    let (code, message) = run(ar, &["s", imports.to_str().unwrap()], &dir.join("index.log"));
    assert_eq!(code, Some(0), "import indexing failed: {message}");
    inputs.push(imports);
    let alias = if iat_alias {
        "/ALTERNATENAME:my_imp=__imp_WaitForMultipleObjects"
    } else {
        "/ALTERNATENAME:my_wait=WaitForMultipleObjects"
    };
    for (stem, program) in
        [("mold", Path::new(env!("CARGO_BIN_EXE_mold-link"))), ("lld", lld.as_path())]
    {
        let out = dir.join(format!("{stem}.exe"));
        let mut args = options(&out);
        args.push(alias.to_owned());
        args.extend(inputs.iter().map(|p| p.to_str().unwrap().to_owned()));
        let refs: Vec<_> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &refs, &dir.join(format!("{stem}.log")));
        assert_eq!(code, Some(0), "{stem} link failed: {message}");
        if stem != "mold" {
            continue;
        }
        let (image, bytes) = load(&out);
        let descriptor = image.offset_of(image.import_directory.0).unwrap();
        let first_thunk =
            u32::from_le_bytes(bytes[descriptor + 16..descriptor + 20].try_into().unwrap());
        let branch = if delayed && !iat_alias {
            assert_eq!(
                branch_target(&image, &bytes, image.entry_rva, &[0x48, 0x8b, 0x05]),
                first_thunk
            );
            image.entry_rva + 7
        } else {
            image.entry_rva
        };
        let target = branch_target(&image, &bytes, branch, &[0xe9]);
        if iat_alias {
            assert_eq!(branch_target(&image, &bytes, target, &[0x48, 0x8b, 0x05]), first_thunk);
            let (_, _, offset, _, size) = image.sections.iter().find(|s| s.0 == b".text").unwrap();
            let text = &bytes[*offset as usize..(*offset + *size) as usize];
            assert!(
                !text.windows(2).any(|w| w == [0xff, 0x25]),
                "IAT alias must not emit a jump thunk"
            );
        } else {
            let thunk =
                if delayed { branch_target(&image, &bytes, target, &[0xe9]) } else { target };
            assert_eq!(branch_target(&image, &bytes, thunk, &[0xff, 0x25]), first_thunk);
        }
    }
}

#[test]
fn direct_plain_alias_emits_an_import_thunk() {
    exercise_alias("direct", false, false);
}

#[test]
fn delayed_plain_alias_upgrades_an_iat_import() {
    exercise_alias("delayed", true, false);
}

#[test]
fn delayed_iat_alias_references_the_slot_without_a_thunk() {
    exercise_alias("iat", true, true);
}

#[test]
fn addr64_plain_import_emits_thunk_and_base_reloc() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler (set MOLD_COFF_CLANG)");
        return;
    };
    let Some(ar) = tools.ar.as_ref() else {
        eprintln!("skipped: no archiver (set MOLD_COFF_LLVM_AR)");
        return;
    };
    let case =
        Case(std::env::temp_dir().join(format!("mold-implibthunk-addr64-{}", std::process::id())));
    fs::create_dir_all(&case.0).unwrap();
    let dir = &case.0;
    let entry = assemble(
        &tools,
        dir,
        "entry",
        "movl $42, %eax\nret\n.section .rdata,\"dr\"\n.quad WaitForMultipleObjects",
    );
    let imports = dir.join("kernel32.lib");
    write_import_library(&imports, "WaitForMultipleObjects", "kernel32.dll", 0);
    let (code, message) = run(ar, &["s", imports.to_str().unwrap()], &dir.join("index.log"));
    assert_eq!(code, Some(0), "import indexing failed: {message}");
    let out = dir.join("mold.exe");
    let mut args = options(&out);
    args.retain(|arg| arg != "/FIXED");
    args.extend([entry.to_str().unwrap().to_owned(), imports.to_str().unwrap().to_owned()]);
    let refs: Vec<_> = args.iter().map(String::as_str).collect();
    let (code, message) =
        run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &refs, &dir.join("mold.log"));
    assert_eq!(code, Some(0), "mold link failed: {message}");
    let (image, bytes) = load(&out);
    let (_, slot_rva, slot_offset, _, _) =
        image.sections.iter().find(|s| s.0 == b".rdata").unwrap();
    let slot = *slot_offset as usize;
    let pointer = u64::from_le_bytes(bytes[slot..slot + 8].try_into().unwrap());
    let thunk_rva = u32::try_from(pointer.checked_sub(image.image_base).unwrap()).unwrap();
    let (_, text_rva, _, _, text_size) = image.sections.iter().find(|s| s.0 == b".text").unwrap();
    assert!((*text_rva..*text_rva + *text_size).contains(&thunk_rva));
    let descriptor = image.offset_of(image.import_directory.0).unwrap();
    let first_thunk =
        u32::from_le_bytes(bytes[descriptor + 16..descriptor + 20].try_into().unwrap());
    assert_eq!(branch_target(&image, &bytes, thunk_rva, &[0xff, 0x25]), first_thunk);
    assert_eq!(pointer, image.image_base + u64::from(thunk_rva));
    let (_, reloc_rva, reloc_size) = image.directories.iter().find(|d| d.0 == 5).unwrap();
    let start = image.offset_of(*reloc_rva).unwrap();
    let end = start + *reloc_size as usize;
    let mut block = start;
    let mut found = false;
    while block < end {
        assert!(block + 8 <= end);
        let page = u32::from_le_bytes(bytes[block..block + 4].try_into().unwrap());
        let size = u32::from_le_bytes(bytes[block + 4..block + 8].try_into().unwrap()) as usize;
        assert!(size >= 8 && size.is_multiple_of(2) && block + size <= end);
        for entry in bytes[block + 8..block + size].as_chunks::<2>().0 {
            let entry = u16::from_le_bytes(*entry);
            found |= entry >> 12 == 10 && page + u32::from(entry & 0xfff) == *slot_rva;
        }
        block += size;
    }
    assert!(found, "the absolute function pointer must have a DIR64 base relocation");
    if let Some(code) = run_image(&out) {
        assert_eq!(code, 42);
    }
    if let Some(lld) = tools.lld_link.as_ref() {
        args.retain(|arg| !arg.starts_with("/OUT:"));
        args.push(format!("/OUT:{}", dir.join("lld.exe").display()));
        let refs: Vec<_> = args.iter().map(String::as_str).collect();
        let (code, message) = run(lld, &refs, &dir.join("lld.log"));
        assert_eq!(code, Some(0), "lld link failed: {message}");
    }
}
