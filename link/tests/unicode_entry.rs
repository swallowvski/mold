//! Unicode CRT default entry inference (`wWinMain` / `wmain`) and automatic
//! `_load_config_used` library pull under `/DLL /GUARD:CF`.
mod common;
use common::*;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn asm(tools: &Tools, src: &Path, obj: &Path) {
    let out = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(src)
        .arg("-o")
        .arg(obj)
        .output()
        .unwrap();
    assert!(out.status.success(), "clang failed: {}", String::from_utf8_lossy(&out.stderr));
}

fn run_linker(linker: &Path, out_path: &Path, args: &[String]) -> Output {
    Command::new(linker).arg(format!("/OUT:{}", out_path.display())).args(args).output().unwrap()
}

#[test]
fn subsystem_windows_infers_wwinmain_crt_startup() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no assembler");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let app_s = work.dir.join("app.s");
    let crt_w_s = work.dir.join("crt_w.s");
    let crt_a_s = work.dir.join("crt_a.s");
    fs::write(&app_s, ".text\n.globl wWinMain\nwWinMain:\n movl $42, %eax\n ret\n").unwrap();
    fs::write(&crt_w_s, ".text\n.globl wWinMainCRTStartup\nwWinMainCRTStartup:\n jmp wWinMain\n")
        .unwrap();
    fs::write(&crt_a_s, ".text\n.globl WinMainCRTStartup\nWinMainCRTStartup:\n jmp WinMain\n")
        .unwrap();

    let app_obj = work.dir.join("app.obj");
    let crt_w_obj = work.dir.join("crt_w.obj");
    let crt_a_obj = work.dir.join("crt_a.obj");
    asm(&tools, &app_s, &app_obj);
    asm(&tools, &crt_w_s, &crt_w_obj);
    asm(&tools, &crt_a_s, &crt_a_obj);

    let crt_lib = work.dir.join("mini_crt.lib");
    archive(&tools, &crt_lib, &[&crt_a_obj, &crt_w_obj]);

    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let ours = work.dir.join("ours.exe");
    let args = [
        "/MACHINE:X64".to_owned(),
        "/SUBSYSTEM:WINDOWS".to_owned(),
        "/NODEFAULTLIB".to_owned(),
        "/FIXED".to_owned(),
        app_obj.to_string_lossy().into_owned(),
        crt_lib.to_string_lossy().into_owned(),
    ];
    let out = run_linker(&mold, &ours, &args);
    assert!(out.status.success(), "mold-link failed: {}", String::from_utf8_lossy(&out.stderr));
    #[cfg(windows)]
    assert_eq!(Command::new(&ours).status().unwrap().code(), Some(42));

    if let Some(lld) = &tools.lld_link {
        let reference = work.dir.join("ref.exe");
        let out = run_linker(lld, &reference, &args);
        assert!(out.status.success(), "lld-link failed: {}", String::from_utf8_lossy(&out.stderr));
        #[cfg(windows)]
        assert_eq!(Command::new(&reference).status().unwrap().code(), Some(42));
    }
}

#[test]
fn subsystem_console_infers_wmain_crt_startup() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no assembler");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let app_s = work.dir.join("app.s");
    let crt_w_s = work.dir.join("crt_w.s");
    let crt_a_s = work.dir.join("crt_a.s");
    fs::write(&app_s, ".text\n.globl wmain\nwmain:\n movl $42, %eax\n ret\n").unwrap();
    fs::write(&crt_w_s, ".text\n.globl wmainCRTStartup\nwmainCRTStartup:\n jmp wmain\n").unwrap();
    fs::write(&crt_a_s, ".text\n.globl mainCRTStartup\nmainCRTStartup:\n jmp main\n").unwrap();

    let app_obj = work.dir.join("app.obj");
    let crt_w_obj = work.dir.join("crt_w.obj");
    let crt_a_obj = work.dir.join("crt_a.obj");
    asm(&tools, &app_s, &app_obj);
    asm(&tools, &crt_w_s, &crt_w_obj);
    asm(&tools, &crt_a_s, &crt_a_obj);

    let crt_lib = work.dir.join("mini_crt.lib");
    archive(&tools, &crt_lib, &[&crt_a_obj, &crt_w_obj]);

    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let ours = work.dir.join("ours.exe");
    let args = [
        "/MACHINE:X64".to_owned(),
        "/SUBSYSTEM:CONSOLE".to_owned(),
        "/NODEFAULTLIB".to_owned(),
        "/FIXED".to_owned(),
        app_obj.to_string_lossy().into_owned(),
        crt_lib.to_string_lossy().into_owned(),
    ];
    let out = run_linker(&mold, &ours, &args);
    assert!(out.status.success(), "mold-link failed: {}", String::from_utf8_lossy(&out.stderr));
    #[cfg(windows)]
    assert_eq!(Command::new(&ours).status().unwrap().code(), Some(42));

    if let Some(lld) = &tools.lld_link {
        let reference = work.dir.join("ref.exe");
        let out = run_linker(lld, &reference, &args);
        assert!(out.status.success(), "lld-link failed: {}", String::from_utf8_lossy(&out.stderr));
        #[cfg(windows)]
        assert_eq!(Command::new(&reference).status().unwrap().code(), Some(42));
    }
}

#[test]
fn guard_cf_dll_pulls_load_config_from_library() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no assembler");
        return;
    };
    let work = work(&tools, "rel32").expect("prepare work");
    let dll_s = work.dir.join("dll.s");
    let cfg_s = work.dir.join("loadcfg.s");
    let start_s = work.dir.join("start.s");
    fs::write(
        &dll_s,
        r#"
.def @feat.00; .scl 3; .type 0; .endef
.set @feat.00, 0x4800
.text
.globl DllMain, exported_fn
DllMain:
 movl $1, %eax
 ret
exported_fn:
 movl $42, %eax
 ret
"#,
    )
    .unwrap();
    fs::write(&start_s, ".text\n.globl _DllMainCRTStartup\n_DllMainCRTStartup:\n jmp DllMain\n")
        .unwrap();
    fs::write(
        &cfg_s,
        r#"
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
.zero 0xac
.data
.p2align 3
check_slot:
.quad 0
dispatch_slot:
.quad 0
"#,
    )
    .unwrap();

    let dll_obj = work.dir.join("dll.obj");
    let start_obj = work.dir.join("start.obj");
    let cfg_obj = work.dir.join("loadcfg.obj");
    asm(&tools, &dll_s, &dll_obj);
    asm(&tools, &start_s, &start_obj);
    asm(&tools, &cfg_s, &cfg_obj);

    let crt_lib = work.dir.join("crt.lib");
    archive(&tools, &crt_lib, &[&start_obj, &cfg_obj]);

    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let ours = work.dir.join("ours.dll");
    let args = [
        "/MACHINE:X64".to_owned(),
        "/DLL".to_owned(),
        "/NODEFAULTLIB".to_owned(),
        "/OPT:REF".to_owned(),
        "/GUARD:CF".to_owned(),
        "/WX".to_owned(),
        "/EXPORT:exported_fn".to_owned(),
        dll_obj.to_string_lossy().into_owned(),
        crt_lib.to_string_lossy().into_owned(),
    ];
    let out = run_linker(&mold, &ours, &args);
    assert!(out.status.success(), "mold-link failed: {}", String::from_utf8_lossy(&out.stderr));
    assert!(out.stderr.is_empty(), "unexpected warning: {}", String::from_utf8_lossy(&out.stderr));

    if let Some(lld) = &tools.lld_link {
        let reference = work.dir.join("ref.dll");
        let out = run_linker(lld, &reference, &args);
        assert!(out.status.success(), "lld-link failed: {}", String::from_utf8_lossy(&out.stderr));
    }

    if let Some(readobj) = &tools.readobj {
        let read_ours = Command::new(readobj)
            .args(["--coff-load-config", ours.to_str().unwrap()])
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&read_ours.stdout);
        assert!(stdout.contains("Size: 0x140"), "missing load config:\n{stdout}");
        assert!(stdout.contains("0x10500"), "missing GuardFlags 0x10500:\n{stdout}");
    }
}
