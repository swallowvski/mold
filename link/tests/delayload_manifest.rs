mod common;
use common::*;
use std::{fs, process::Command};
fn word(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(b[at..at + 4].try_into().unwrap())
}
fn directory(b: &[u8], n: usize) -> u32 {
    word(b, word(b, 0x3c) as usize + 24 + 112 + n * 8)
}
fn offset(b: &[u8], rva: u32) -> usize {
    let h = word(b, 0x3c) as usize;
    let start = h + 24 + u16::from_le_bytes(b[h + 20..h + 22].try_into().unwrap()) as usize;
    for s in
        b[start..].chunks(40).take(u16::from_le_bytes(b[h + 6..h + 8].try_into().unwrap()) as usize)
    {
        let va = word(s, 12);
        if rva >= va && rva < va + word(s, 8).max(word(s, 16)) {
            return (word(s, 20) + rva - va) as usize;
        }
    }
    panic!("unmapped RVA {rva:x}")
}
#[test]
fn multi_manifest_inputs_merge_into_single_assembly() {
    let Some(t) = tools() else { return };
    let w = work(&t, "rel32").unwrap();
    let a = w.dir.join("a.manifest");
    let b = w.dir.join("b.manifest");
    fs::write(&a,"\u{feff}<?xml version=\"1.0\"?><assembly xmlns=\"urn:schemas-microsoft-com:asm.v1\" manifestVersion=\"1.0\"><trustInfo xmlns=\"urn:schemas-microsoft-com:asm.v3\"><security><requestedPrivileges><requestedExecutionLevel level=\"asInvoker\" uiAccess=\"false\"/></requestedPrivileges></security></trustInfo></assembly>").unwrap();
    fs::write(&b,"<?xml version='1.0'?><assembly xmlns=\"urn:schemas-microsoft-com:asm.v1\" manifestVersion=\"1.0\"><compatibility xmlns=\"urn:schemas-microsoft-com:compatibility.v1\"><application><supportedOS Id=\"{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}\"/></application></compatibility></assembly>").unwrap();
    let out = w.dir.join("manifest.exe");
    link_ours_optioned(
        &w,
        &out,
        &[
            "/MANIFEST:EMBED",
            &format!("/MANIFESTINPUT:{}", a.display()),
            &format!("/MANIFESTINPUT:{}", b.display()),
        ],
        &[&w.object("entry"), &w.object("answer")],
    );
    let pe = fs::read(&out).unwrap();
    let tree = offset(&pe, directory(&pe, 2));
    let name = tree + (word(&pe, tree + 20) & 0x7fffffff) as usize;
    let lang = tree + (word(&pe, name + 20) & 0x7fffffff) as usize;
    let data = tree + word(&pe, lang + 20) as usize;
    let at = offset(&pe, word(&pe, data));
    let xml = std::str::from_utf8(&pe[at..at + word(&pe, data + 4) as usize]).unwrap();
    assert!(xml.starts_with("<?xml"));
    assert_eq!(xml.matches("<assembly").count(), 1);
    assert_eq!(xml.matches("</assembly>").count(), 1);
    assert!(xml.contains("requestedExecutionLevel") && xml.contains("supportedOS"));
    assert_eq!(run_image(&out), Some(42));
}
fn compile(t: &Tools, w: &Work, name: &str, source: &str) -> std::path::PathBuf {
    compile_with_options(t, w, name, source, &[])
}

fn compile_with_options(
    t: &Tools,
    w: &Work,
    name: &str,
    source: &str,
    options: &[&str],
) -> std::path::PathBuf {
    let src = w.dir.join(format!("{name}.c"));
    let obj = w.dir.join(format!("{name}.obj"));
    fs::write(&src, source).unwrap();
    let output = Command::new(&t.clang)
        .args([
            "--target=x86_64-pc-windows-msvc",
            "-c",
            "-O1",
            "-ffreestanding",
            "-fno-stack-protector",
        ])
        .args(options)
        .arg(src)
        .arg("-o")
        .arg(&obj)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    obj
}
fn delay_libraries(t: &Tools, w: &Work) -> (std::path::PathBuf, std::path::PathBuf) {
    let target = compile(t, w, "target", "int delay_answer(int a,int b) { return a+b; }");
    let dll = w.dir.join("delaytarget.dll");
    let lib = w.dir.join("delaytarget.lib");
    let output = Command::new(env!("CARGO_BIN_EXE_mold-link"))
        .args(["/DLL", "/NODEFAULTLIB", "/EXPORT:delay_answer"])
        .arg(format!("/OUT:{}", dll.display()))
        .arg(format!("/IMPLIB:{}", lib.display()))
        .arg(target)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let helper = compile(
        t,
        w,
        "helper",
        r#"
    __declspec(dllimport) void *LoadLibraryA(const char *);
    __declspec(dllimport) void *GetProcAddress(void *,const char *);
    extern char __ImageBase;
    static int calls;
    void *__delayLoadHelper2(unsigned *d,void **slot) {
        char *base=&__ImageBase;
        if (d[0]!=1 || ++calls!=1) return 0;
        void **h=(void **)(base+d[2]);
        *h=LoadLibraryA(base+d[1]);
        unsigned long long *iat=(void *)(base+d[3]),*names=(void *)(base+d[4]);
        void *p=GetProcAddress(*h,base+names[(unsigned long long *)slot-iat]+2);
        *slot=p; return p;
    }"#,
    );
    let helper_lib = w.dir.join("helper.lib");
    assert!(archive(t, &helper_lib, &[&helper]));
    (lib, helper_lib)
}

#[test]
fn duplicate_import_uses_first_library() {
    let Some(t) = tools() else { return };
    let (Some(lld), Some(readobj)) = (&t.lld_link, &t.readobj) else { return };
    let w = work(&t, "rel32").unwrap();
    let export = compile(&t, &w, "export", "int shared_api(void) { return 42; }");
    for name in ["first", "second"] {
        let output = Command::new(lld)
            .current_dir(&w.dir)
            .args(["/DLL", "/NOENTRY", "/NODEFAULTLIB", "/EXPORT:shared_api"])
            .arg(format!("/OUT:{name}.dll"))
            .arg(format!("/IMPLIB:{name}.lib"))
            .arg(&export)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    }
    let main = compile(
        &t,
        &w,
        "main",
        "int shared_api(void); int through_iat(void); int entry(void) {
            return shared_api() + through_iat() - 42;
        }
        void *__delayLoadHelper2(void *desc, void **slot) { return 0; }",
    );
    let iat = compile(
        &t,
        &w,
        "iat",
        "__declspec(dllimport) int shared_api(void); int through_iat(void) { return shared_api(); }",
    );

    for (linker, label) in
        [(lld.as_os_str(), "lld"), (env!("CARGO_BIN_EXE_mold-link").as_ref(), "mold")]
    {
        for (index, (delay, first, second)) in
            [(false, "first", "second"), (true, "first", "second"), (true, "second", "first")]
                .into_iter()
                .enumerate()
        {
            let exe = w.dir.join(format!("{label}-{index}.exe"));
            let mut command = Command::new(linker);
            command.current_dir(&w.dir).args([
                "/MACHINE:X64",
                "/NODEFAULTLIB",
                "/ENTRY:entry",
                "/SUBSYSTEM:CONSOLE",
                "/OPT:REF",
            ]);
            if delay {
                command.args(["/DELAYLOAD:first.dll", "/DELAYLOAD:second.dll"]);
            }
            let output = command
                .arg(format!("/OUT:{}", exe.display()))
                .args([&main, &iat])
                .args([format!("{first}.lib"), format!("{second}.lib")])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{label}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let output = Command::new(readobj).arg("--coff-imports").arg(&exe).output().unwrap();
            assert!(output.status.success());
            let dump = String::from_utf8_lossy(&output.stdout);
            let section = if delay { "DelayImport {" } else { "Import {" };
            assert!(dump.lines().any(|line| line == section), "{dump}");
            assert!(dump.contains(&format!("Name: {first}.dll")), "{dump}");
            assert!(!dump.contains(&format!("Name: {second}.dll")), "{dump}");
            assert_eq!(dump.matches("Symbol: shared_api").count(), 1, "{dump}");
            if !delay && cfg!(windows) {
                assert_eq!(run_image(&exe), Some(42));
            }
        }
    }
}

#[test]
fn delayload_emits_directory_and_runs_via_helper() {
    let Some(t) = tools() else { return };
    let Some(kernel) = kernel32_lib() else {
        eprintln!("skipped: no kernel32.lib");
        return;
    };
    let w = work(&t, "rel32").unwrap();
    let (lib, helper_lib) = delay_libraries(&t, &w);
    let main = compile(
        &t,
        &w,
        "main",
        r#"__declspec(dllimport) int delay_answer(int,int);
        static unsigned long long bss_guard[64];
        int entry(void) {
            for (int i = 0; i < 64; i++) bss_guard[i] = 0xdeadbeefULL;
            if (delay_answer(20, 22) != 42) return 1;
            return delay_answer(19, 23);
        }"#,
    );
    let exe = w.dir.join("delay.exe");
    let output = Command::new(env!("CARGO_BIN_EXE_mold-link"))
        .args([
            "/MACHINE:X64",
            "/ENTRY:entry",
            "/SUBSYSTEM:CONSOLE",
            "/NODEFAULTLIB",
            "/OPT:REF",
            "/DELAYLOAD:DELAYTARGET",
            "/DELAYLOAD:unused_fake.dll",
        ])
        .arg(format!("/OUT:{}", exe.display()))
        .args([&main, &lib, &helper_lib, &kernel])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let pe = fs::read(&exe).unwrap();
    let desc = offset(&pe, directory(&pe, 13));
    assert_eq!(word(&pe, desc), 1);
    let slot = word(&pe, desc + 12);
    let hmod = word(&pe, desc + 8);
    assert_eq!(slot % 8, 0);
    assert_eq!(hmod % 8, 0);
    let h = word(&pe, 0x3c) as usize;
    let sh = h + 24 + u16::from_le_bytes(pe[h + 20..h + 22].try_into().unwrap()) as usize;
    assert!(
        pe[sh..]
            .chunks(40)
            .take(u16::from_le_bytes(pe[h + 6..h + 8].try_into().unwrap()) as usize)
            .any(|s| slot >= word(s, 12)
                && slot < word(s, 12) + word(s, 8)
                && word(s, 36) & 0x80000000 != 0)
    );
    let reloc = directory(&pe, 5);
    assert_ne!(reloc, 0);
    let mut at = offset(&pe, reloc);
    let mut found = false;
    let size = word(&pe, h + 24 + 112 + 5 * 8 + 4) as usize;
    let end = at + size;
    while at < end {
        let page = word(&pe, at);
        let len = word(&pe, at + 4) as usize;
        for e in pe[at + 8..at + len].as_chunks::<2>().0 {
            let e = u16::from_le_bytes(*e);
            if e >> 12 == 10 && page + u32::from(e & 4095) == slot {
                found = true;
            }
        }
        at += len;
    }
    assert!(found, "delay IAT lacks DIR64 relocation");
    if let Some(readobj) = &t.readobj {
        let output = Command::new(readobj).arg("--coff-imports").arg(&exe).output().unwrap();
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            text.contains("DelayImport {")
                && text.contains("Name: delaytarget.dll")
                && text.contains("Symbol: delay_answer"),
            "{text}"
        );
        assert!(!text.contains("unused_fake"));
        for block in text.split("\nImport {").skip(1) {
            assert!(!block.split('}').next().unwrap().contains("delaytarget.dll"));
        }
    }
    assert_eq!(run_image(&exe), Some(42));
}

#[test]
fn optref_prunes_dead_delayload_import() {
    let Some(t) = tools() else { return };
    let Some(kernel) = kernel32_lib() else {
        eprintln!("skipped: no kernel32.lib");
        return;
    };
    let w = work(&t, "rel32").unwrap();
    let (lib, helper_lib) = delay_libraries(&t, &w);
    let main = compile_with_options(
        &t,
        &w,
        "dead_delay",
        r#"__declspec(dllimport) int delay_answer(int, int);
        int entry(void) { return 42; }
        int unused_caller(void) { return delay_answer(1, 2); }"#,
        &["-ffunction-sections"],
    );
    let exe = w.dir.join("dead_delay.exe");
    let output = Command::new(env!("CARGO_BIN_EXE_mold-link"))
        .args([
            "/MACHINE:X64",
            "/ENTRY:entry",
            "/SUBSYSTEM:CONSOLE",
            "/NODEFAULTLIB",
            "/OPT:REF",
            "/DELAYLOAD:delaytarget.dll",
        ])
        .arg(format!("/OUT:{}", exe.display()))
        .args([&main, &lib, &helper_lib, &kernel])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let pe = fs::read(&exe).unwrap();
    assert_eq!(directory(&pe, 13), 0);
    if let Some(readobj) = &t.readobj {
        let output = Command::new(readobj).arg("--coff-imports").arg(&exe).output().unwrap();
        assert!(output.status.success());
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(!text.contains("delaytarget.dll"), "{text}");
    }
    assert_eq!(run_image(&exe), Some(42));
}
