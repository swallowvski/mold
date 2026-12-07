//! GNU thin archives resolve member paths relative to the archive.
mod common;

use common::{run_image, tools, work};
use std::path::{Path, PathBuf};
use std::process::Command;

fn header(name: &[u8], size: usize) -> Vec<u8> {
    let mut bytes = vec![b' '; 60];
    bytes[..name.len()].copy_from_slice(name);
    let size = size.to_string();
    bytes[48..48 + size.len()].copy_from_slice(size.as_bytes());
    bytes[58..60].copy_from_slice(b"`\n");
    bytes
}

fn inline(bytes: &mut Vec<u8>, name: &[u8], data: &[u8]) {
    bytes.extend(header(name, data.len()));
    bytes.extend(data);
    if bytes.len() & 1 != 0 {
        bytes.push(b'\n');
    }
}

fn archive(work: &common::Work, missing: bool) -> PathBuf {
    let dir = work.dir.join("lib");
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    let external = dir.join("sub/answer.obj");
    std::fs::copy(work.object("answer"), &external).unwrap();
    let names =
        if missing { b"sub/missing.obj/\n".as_slice() } else { b"sub/answer.obj/\n".as_slice() };
    let mut bytes = b"!<thin>\n".to_vec();
    let member_offset = 8 + 60 + 16 + 60 + names.len() + (names.len() & 1);
    let mut index = 1u32.to_be_bytes().to_vec();
    index.extend((member_offset as u32).to_be_bytes());
    index.extend(b"answer\0");
    inline(&mut bytes, b"/", &index);
    inline(&mut bytes, b"//", names);
    bytes.extend(header(b"/0", std::fs::metadata(external).unwrap().len() as usize));
    let path = dir.join(if missing { "missing.lib" } else { "answer.lib" });
    std::fs::write(&path, bytes).unwrap();
    path
}

fn link(
    program: &Path,
    work: &common::Work,
    lib: &Path,
    whole: bool,
    exe: &Path,
) -> std::process::Output {
    let mut command = Command::new(program);
    command
        .args(["/MACHINE:X64", "/SUBSYSTEM:CONSOLE", "/ENTRY:entry", "/NODEFAULTLIB", "/FIXED"])
        .arg(format!("/OUT:{}", exe.display()))
        .arg(work.object("entry"));
    if whole {
        command.arg(format!("/WHOLEARCHIVE:{}", lib.display()));
    } else {
        command.arg(lib);
    }
    command.output().unwrap()
}

#[test]
fn thin_archive_resolves_external_member_in_subdirectory() {
    let Some(tools) = tools() else { return };
    let work = work(&tools, "rel32").unwrap();
    let lib = archive(&work, false);
    let mut programs = vec![PathBuf::from(env!("CARGO_BIN_EXE_mold-link"))];
    programs.extend(tools.lld_link);
    for (i, program) in programs.iter().enumerate() {
        let exe = work.dir.join(format!("thin-{i}.exe"));
        let output = link(program, &work, &lib, false, &exe);
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(run_image(&exe), Some(42));
    }
}

#[test]
fn thin_archive_wholearchive_loads_external_member() {
    let Some(tools) = tools() else { return };
    let work = work(&tools, "rel32").unwrap();
    let lib = archive(&work, false);
    let exe = work.dir.join("whole.exe");
    let output = link(Path::new(env!("CARGO_BIN_EXE_mold-link")), &work, &lib, true, &exe);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(run_image(&exe), Some(42));
}

#[test]
fn thin_archive_missing_external_member_reports_error() {
    let Some(tools) = tools() else { return };
    let work = work(&tools, "rel32").unwrap();
    let lib = archive(&work, true);
    let exe = work.dir.join("missing.exe");
    let output = link(Path::new(env!("CARGO_BIN_EXE_mold-link")), &work, &lib, false, &exe);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("missing.obj"));
    assert!(!exe.exists());
}
