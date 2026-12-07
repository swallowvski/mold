//! Architecture-neutral alias objects as emitted in MSVC oldnames.lib.
mod common;

use common::{run_image, tools, work};
use std::{fs, path::Path, process::Command};

fn member(bytes: &mut Vec<u8>, name: &[u8], data: &[u8]) {
    let mut header = [b' '; 60];
    header[..name.len()].copy_from_slice(name);
    let size = data.len().to_string();
    header[48..48 + size.len()].copy_from_slice(size.as_bytes());
    header[58..].copy_from_slice(b"`\n");
    bytes.extend(header);
    bytes.extend(data);
    if bytes.len() & 1 != 0 {
        bytes.push(b'\n');
    }
}

fn archive(path: &Path, name: &[u8], symbol: &[u8], object: &[u8], indexed: bool) {
    let mut bytes = b"!<arch>\n".to_vec();
    if indexed {
        let index_size = 8 + symbol.len() + 1;
        let offset = 8 + 60 + index_size + (index_size & 1);
        let mut index = 1u32.to_be_bytes().to_vec();
        index.extend((offset as u32).to_be_bytes());
        index.extend(symbol);
        index.push(0);
        member(&mut bytes, b"/", &index);
    }
    member(&mut bytes, name, object);
    fs::write(path, bytes).unwrap();
}

fn alias_object() -> Vec<u8> {
    let mut bytes = vec![0; 20];
    bytes[8..12].copy_from_slice(&20u32.to_le_bytes());
    bytes[12..16].copy_from_slice(&3u32.to_le_bytes());
    // Both names use the string table; the alias's auxiliary record names
    // the undefined external target at symbol-table index zero.
    for (offset, storage, aux) in [(4u32, 2, 0), (16, 105, 1)] {
        let mut symbol = [0; 18];
        symbol[4..8].copy_from_slice(&offset.to_le_bytes());
        symbol[16] = storage;
        symbol[17] = aux;
        bytes.extend(symbol);
    }
    let mut aux = [0; 18];
    aux[4..8].copy_from_slice(&3u32.to_le_bytes()); // SEARCH_ALIAS
    bytes.extend(aux);
    let strings = b"_old_answer\0old_answer\0";
    bytes.extend((4u32 + strings.len() as u32).to_le_bytes());
    bytes.extend(strings);
    bytes
}

#[test]
fn machine_unknown_weak_alias_archive_member_resolves_like_oldnames() {
    let tools = tools().expect("COFF clang is required");
    let reference = tools.lld_link.as_ref().expect("lld-link is required");
    let work = work(&tools, "rel32").expect("assemble initial fixtures");
    for (name, source) in [
        (
            "caller",
            ".text\n.globl entry\nentry:\n subq $40, %rsp\n call old_answer\n addq $40, %rsp\n ret\n",
        ),
        ("impl", ".text\n.globl _old_answer\n_old_answer:\n movl $42, %eax\n ret\n"),
    ] {
        let input = work.dir.join(format!("{name}.s"));
        fs::write(&input, source).unwrap();
        let output = Command::new(&tools.clang)
            .args(["--target=x86_64-pc-windows-msvc", "-c"])
            .arg(input)
            .arg("-o")
            .arg(work.dir.join(format!("{name}.obj")))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    let implementation = work.dir.join("impl.lib");
    archive(
        &implementation,
        b"impl.obj/",
        b"_old_answer",
        &fs::read(work.dir.join("impl.obj")).unwrap(),
        true,
    );
    for indexed in [true, false] {
        let oldnames = work.dir.join("oldnames.lib");
        archive(&oldnames, b"old_answer.obj/", b"old_answer", &alias_object(), indexed);
        // lld requires an archive index; mold additionally supports index-less archives.
        let programs = if indexed {
            vec![Path::new(env!("CARGO_BIN_EXE_mold-link")), reference.as_path()]
        } else {
            vec![Path::new(env!("CARGO_BIN_EXE_mold-link"))]
        };
        for (i, program) in programs.into_iter().enumerate() {
            let exe = work.dir.join(format!("oldnames-{indexed}-{i}.exe"));
            let output = Command::new(program)
                .args([
                    "/MACHINE:X64",
                    "/SUBSYSTEM:CONSOLE",
                    "/ENTRY:entry",
                    "/NODEFAULTLIB",
                    "/FIXED",
                    "/OPT:REF",
                ])
                .arg(format!("/OUT:{}", exe.display()))
                .arg(work.dir.join("caller.obj"))
                .arg(&oldnames)
                .arg(&implementation)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}: {}",
                program.display(),
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(run_image(&exe), Some(42));
        }
    }
}
