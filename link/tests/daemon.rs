#![cfg(all(windows, panic = "unwind"))]

mod common;

use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const LINKER: &str = env!("CARGO_BIN_EXE_mold-link");
static SEQ: AtomicU32 = AtomicU32::new(0);

unsafe extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
    fn WaitForSingleObject(handle: *mut c_void, millis: u32) -> u32;
    fn TerminateProcess(handle: *mut c_void, status: u32) -> i32;
}

struct Daemon {
    pipe: String,
    process: Option<OwnedHandle>,
    cache_mb: &'static str,
}

impl Daemon {
    fn new() -> Self {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        Self {
            pipe: format!("mold-link-test-{}-{seq}", std::process::id()),
            process: None,
            cache_mb: "16384",
        }
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(LINKER);
        cmd.env_remove("MOLD_DAEMON")
            .env_remove("MOLD_TIME")
            .env_remove("MOLD_ARGV_LOG")
            .env_remove("MOLD_TRACE_MEMBERS")
            .env_remove("MOLD_NO_SEL_CACHE")
            .env_remove("MOLD_NO_TYPE_CACHE")
            .env_remove("MOLD_NO_DELTA_PE")
            .env_remove("MOLD_DEBUG_ICF")
            .env("MOLD_DAEMON_PIPE", &self.pipe)
            .env("MOLD_DAEMON_CACHE_MB", self.cache_mb)
            .env("MOLD_MMAP_THRESHOLD", "0");
        cmd
    }

    fn start(&mut self) -> String {
        let start = self.control("--daemon-start");
        assert!(start.status.success(), "{start:?}");
        let startup = self.status();
        let pid = field(&startup, "pid").parse().unwrap();
        // SAFETY: OpenProcess returns a new handle to the server reported by the test pipe.
        let handle = unsafe { OpenProcess(0x0010_0001, 0, pid) };
        assert!(!handle.is_null(), "{}", std::io::Error::last_os_error());
        // SAFETY: The successful OpenProcess call transferred ownership.
        self.process = Some(unsafe { OwnedHandle::from_raw_handle(handle) });
        startup
    }

    fn control(&self, flag: &str) -> Output {
        self.command().arg(flag).output().unwrap()
    }

    fn status(&self) -> String {
        let output = self.control("--daemon-status");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.command().arg("--daemon-stop").output();
        if let Some(process) = &self.process {
            // SAFETY: The handle still refers to the process we opened after startup.
            unsafe {
                let handle = process.as_raw_handle();
                if WaitForSingleObject(handle, 1000) == 258 {
                    TerminateProcess(handle, 1);
                    WaitForSingleObject(handle, 1000);
                }
            }
        }
    }
}

fn field<'a>(status: &'a str, name: &str) -> &'a str {
    status
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once('=')?;
            (key == name).then_some(value)
        })
        .unwrap_or_else(|| panic!("missing {name} in {status}"))
}

#[test]
fn daemon_links_reused_and_handles_errors_cleanly() {
    let Some(tools) = common::tools() else { return };
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    let mut daemon = Daemon::new();
    let startup = daemon.start();
    let pid = field(&startup, "pid");
    assert_eq!(field(&startup, "links_served"), "0");

    let link = |name: &str, include_answer: bool, timing: bool| {
        let mut cmd = daemon.command();
        cmd.current_dir(&work.dir).env("MOLD_DAEMON", "1");
        let mut args = format!(
            "/MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:entry /NODEFAULTLIB /FIXED /OUT:{name} entry.obj"
        );
        if include_answer {
            args.push_str(" answer.obj");
        }
        if timing {
            cmd.env("MOLD_TIME", "1");
            std::fs::write(work.dir.join("link.rsp"), &args).unwrap();
            cmd.arg("@link.rsp");
        } else {
            cmd.args(args.split_whitespace());
        }
        cmd.output().unwrap()
    };
    let first = link("first.exe", true, false);
    assert!(first.status.success(), "{first:?}");
    assert_eq!(Command::new(work.dir.join("first.exe")).status().unwrap().code(), Some(42));

    let failure = link("failed.exe", false, false);
    assert!(!failure.status.success(), "{failure:?}");
    assert!(String::from_utf8_lossy(&failure.stderr).contains("undefined symbol"), "{failure:?}");
    assert!(!work.dir.join("failed.exe").exists());
    let after_failure = daemon.status();
    assert_eq!(field(&after_failure, "pid"), pid);
    assert_eq!(field(&after_failure, "links_served"), "2");

    for i in 0..5 {
        let name = format!("repeat-{i}.exe");
        let result = link(&name, true, i == 0);
        assert!(result.status.success(), "{result:?}");
        if i == 0 {
            assert!(String::from_utf8_lossy(&result.stderr).contains("all"), "{result:?}");
        } else {
            assert!(result.stderr.is_empty(), "{result:?}");
        }
        if i == 4 {
            assert_eq!(Command::new(work.dir.join(name)).status().unwrap().code(), Some(42));
        }
    }
    let clear = daemon.control("--daemon-clear");
    assert!(clear.status.success(), "{clear:?}");
    assert_eq!(field(&daemon.status(), "links_served"), "7");

    let pdb_work = common::work(&tools, "codeview").expect("assemble CodeView fixture");
    let debug_link = || {
        daemon
            .command()
            .current_dir(&pdb_work.dir)
            .env("MOLD_PDB_PARTS", "1")
            .env("MOLD_PDB_KINDS", "1")
            .args([
                "--use-daemon",
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:answer",
                "/NODEFAULTLIB",
                "/DEBUG",
                "/OUT:debug.exe",
                "/PDB:debug.pdb",
                "one.obj",
            ])
            .output()
            .unwrap()
    };
    let pdb_link = debug_link();
    assert!(pdb_link.status.success(), "{pdb_link:?}");
    let stderr = String::from_utf8_lossy(&pdb_link.stderr);
    assert!(stderr.contains("mold-link: kind 0x") && stderr.contains("DBI parts:"), "{stderr}");
    let pdb = pdb_work.dir.join("debug.pdb");
    let first_pdb = std::fs::read(&pdb).unwrap();
    let status = daemon.status();
    let second = debug_link();
    assert!(second.status.success(), "{second:?}");
    assert_eq!(std::fs::read(&pdb).unwrap(), first_pdb);
    assert_eq!(stat(&daemon.status(), "cache_hits"), stat(&status, "cache_hits") + 1);
    let report = daemon.command().args(["--use-daemon", "/VERSION"]).output().unwrap();
    assert!(report.status.success(), "{report:?}");
    assert!(String::from_utf8_lossy(&report.stdout).starts_with("mold-link "));
    assert!(report.stderr.is_empty(), "{report:?}");
    assert_eq!(field(&daemon.status(), "links_served"), "10");

    let stop = daemon.control("--daemon-stop");
    assert!(stop.status.success(), "{stop:?}");
    assert!(!daemon.control("--daemon-status").status.success());
}

fn stat(status: &str, name: &str) -> u64 {
    field(status, name).parse().unwrap()
}

fn run_cached_link(
    daemon: &Daemon,
    work: &common::Work,
    name: &str,
    input: &str,
    options: &[&str],
    expected: i32,
) {
    let result = daemon
        .command()
        .current_dir(&work.dir)
        .env("MOLD_DAEMON", "require")
        .args(["/MACHINE:X64", "/SUBSYSTEM:CONSOLE", "/ENTRY:entry", "/NODEFAULTLIB", "/FIXED"])
        .arg(format!("/OUT:{name}"))
        .args(options)
        .args(["entry.obj", input])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(Command::new(work.dir.join(name)).status().unwrap().code(), Some(expected));
}

fn overwrite_answer(tools: &common::Tools, work: &common::Work, answer: u32) {
    let object = work.object("answer");
    let len = std::fs::metadata(&object).unwrap().len();
    assemble_answer(tools, work, answer, "", "");
    assert_eq!(std::fs::metadata(&object).unwrap().len(), len);
}

fn assemble_answer(
    tools: &common::Tools,
    work: &common::Work,
    answer: u32,
    prefix: &str,
    suffix: &str,
) {
    use std::fs::{self, File};

    let source = work.dir.join("answer.s");
    let object = work.object("answer");
    let before = fs::metadata(&object).unwrap().modified().unwrap();
    fs::write(
        &source,
        format!(".text\n.globl answer\nanswer:\n{prefix}  movl ${answer}, %eax\n  ret\n{suffix}"),
    )
    .unwrap();
    // Truncation proves that the old allocation is not mapped, even if
    // this version of clang writes its output by renaming a temporary file.
    File::options().write(true).open(&object).unwrap().set_len(0).unwrap();
    let clang = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(source)
        .arg("-o")
        .arg(&object)
        .output()
        .unwrap();
    assert!(clang.status.success(), "{clang:?}");
    advance_stamp(&object, before);
}

fn advance_stamp(path: &std::path::Path, previous: std::time::SystemTime) {
    // Force a distinct timestamp even on filesystems with coarse updates.
    let modified = previous + std::time::Duration::from_secs(2);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(modified))
        .unwrap();
}

#[test]
fn daemon_cache_reuses_objects() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    let mut daemon = Daemon::new();
    daemon.start();
    run_cached_link(&daemon, &work, "first.exe", "answer.obj", &[], 42);
    let first = daemon.status();
    run_cached_link(&daemon, &work, "second.exe", "answer.obj", &[], 42);
    let second = daemon.status();
    println!("object cache after first link\n{first}object cache after repeat\n{second}");
    assert!(stat(&first, "cache_misses") >= 2);
    assert!(stat(&second, "cache_hits") >= stat(&first, "cache_hits") + 2);
    assert_eq!(stat(&second, "cache_misses"), stat(&first, "cache_misses"));
    assert!(stat(&second, "cached_objects") >= 2);
    assert!(stat(&second, "cache_bytes") > 0);
}

#[test]
fn daemon_cache_reloads_overwritten_object() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    let mut daemon = Daemon::new();
    daemon.start();
    run_cached_link(&daemon, &work, "first.exe", "answer.obj", &[], 42);
    let first = daemon.status();
    overwrite_answer(&tools, &work, 99);
    run_cached_link(&daemon, &work, "updated.exe", "answer.obj", &[], 99);
    let updated = daemon.status();
    println!("object cache after overwrite\n{updated}");
    assert_eq!(stat(&updated, "cache_misses"), stat(&first, "cache_misses") + 1);
    assert_eq!(stat(&updated, "cache_hits"), stat(&first, "cache_hits") + 1);
    assert_eq!(stat(&updated, "cached_objects"), stat(&first, "cached_objects"));
}

fn thin_archive(tools: &common::Tools, work: &common::Work, flags: &str, name: &str) {
    let ar = Command::new(tools.ar.as_ref().expect("llvm-ar"))
        .current_dir(&work.dir)
        .args([flags, name, "answer.obj"])
        .output()
        .unwrap();
    assert!(ar.status.success(), "{ar:?}");
}

#[test]
fn daemon_cache_reuses_and_reloads_thin_archive_members() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    thin_archive(&tools, &work, "rcsT", "answer.lib");
    let mut daemon = Daemon::new();
    daemon.start();
    run_cached_link(&daemon, &work, "first.exe", "answer.lib", &[], 42);
    let first = daemon.status();
    run_cached_link(&daemon, &work, "second.exe", "answer.lib", &[], 42);
    let second = daemon.status();
    assert_eq!(stat(&first, "cache_misses"), 3);
    assert_eq!(stat(&second, "cache_hits"), stat(&first, "cache_hits") + 3);
    assert_eq!(stat(&second, "cache_misses"), stat(&first, "cache_misses"));

    overwrite_answer(&tools, &work, 77);
    run_cached_link(&daemon, &work, "updated.exe", "answer.lib", &[], 77);
    let updated = daemon.status();
    assert_eq!(stat(&updated, "cache_misses"), stat(&second, "cache_misses") + 1);
    assert_eq!(stat(&updated, "cache_hits"), stat(&second, "cache_hits") + 2);
    overwrite_answer(&tools, &work, 88);
    run_cached_link(&daemon, &work, "whole.exe", "answer.lib", &["/WHOLEARCHIVE"], 88);
    let whole = daemon.status();
    assert_eq!(stat(&whole, "cache_misses"), stat(&updated, "cache_misses") + 1);
    assert_eq!(stat(&whole, "cache_hits"), stat(&updated, "cache_hits") + 2);
    assert_eq!(stat(&whole, "cached_archives"), 1);
    println!(
        "thin archive first link\n{first}thin archive repeat\n{second}thin archive after overwrite\n{updated}thin archive after overwrite and /WHOLEARCHIVE\n{whole}"
    );

    thin_archive(&tools, &work, "rcST", "unindexed.lib");
    run_cached_link(&daemon, &work, "unindexed.exe", "unindexed.lib", &[], 88);
    overwrite_answer(&tools, &work, 66);
    run_cached_link(&daemon, &work, "unindexed-updated.exe", "unindexed.lib", &[], 66);
    let unindexed = daemon.status();
    assert_eq!(stat(&unindexed, "cache_misses"), stat(&whole, "cache_misses") + 2);
    assert_eq!(stat(&unindexed, "cache_hits"), stat(&whole, "cache_hits") + 4);
}

#[test]
fn daemon_selection_cache_hits_and_invalidates_on_interface_change() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    thin_archive(&tools, &work, "rcsT", "answer.lib");
    let mut daemon = Daemon::new();
    daemon.start();

    let link = |expected_exit, expected_skips| {
        run_cached_link(&daemon, &work, "sel.exe", "answer.lib", &[], expected_exit);
        let skips = stat(&daemon.status(), "selection_skips");
        println!("selection cache: exit={expected_exit}, selection_skips={skips}");
        assert_eq!(skips, expected_skips);
    };
    link(42, 0);
    link(42, 1);
    overwrite_answer(&tools, &work, 77);
    link(77, 2);
    assemble_answer(&tools, &work, 77, "", ".globl new_export\nnew_export:\n  ret\n");
    link(77, 2);

    let clear = daemon.control("--daemon-clear");
    assert!(clear.status.success(), "{clear:?}");
    link(77, 0);
}

#[test]
fn daemon_delta_pe_patches_in_place_and_falls_back_cleanly() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    let mut daemon = Daemon::new();
    daemon.start();

    let link = |expected_exit, expected_patches| {
        run_cached_link(&daemon, &work, "delta.exe", "answer.obj", &[], expected_exit);
        let patches = stat(&daemon.status(), "delta_pe_patches");
        println!("delta PE: exit={expected_exit}, delta_pe_patches={patches}");
        assert_eq!(patches, expected_patches);
    };
    link(42, 0);
    link(42, 0);
    overwrite_answer(&tools, &work, 77);
    link(77, 1);

    let larger = "  .rept 64\n  nop\n  .endr\n";
    assemble_answer(&tools, &work, 88, larger, "");
    link(88, 1);
    std::fs::remove_file(work.dir.join("delta.exe")).unwrap();
    assemble_answer(&tools, &work, 55, larger, "");
    link(55, 1);
}

fn compile_ghash_c(tools: &common::Tools, work: &common::Work, name: &str, body: &str) -> Vec<u8> {
    let source = work.dir.join(format!("{name}.c"));
    let obj = work.dir.join(format!("{name}.obj"));
    let previous = std::fs::metadata(&obj).and_then(|meta| meta.modified()).ok();
    std::fs::write(&source, body).unwrap();
    let output = Command::new(&tools.clang)
        .current_dir(&work.dir)
        .args(["--target=x86_64-pc-windows-msvc", "-c", "-g", "-gcodeview", "-gcodeview-ghash"])
        .arg(source.file_name().unwrap())
        .arg("-o")
        .arg(&obj)
        .output()
        .unwrap();
    assert!(output.status.success(), "clang with CodeView GHASH: {output:?}");
    if let Some(previous) = previous {
        advance_stamp(&obj, previous);
    }
    let bytes = std::fs::read(&obj).unwrap();
    let object = mold_coff::reader::parse(name, &bytes).unwrap();
    assert!(object.sections.iter().any(|section| section.name == b".debug$H"));
    object.sections.iter().find(|section| section.name == b".debug$T").unwrap().contents.to_vec()
}

fn assert_pdb_summary(tools: &common::Tools, pdb: &std::path::Path) {
    if let Some(tool) = &tools.pdbutil {
        let output = Command::new(tool).args(["dump", "--summary"]).arg(pdb).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let summary = String::from_utf8_lossy(&output.stdout);
        assert!(
            summary
                .lines()
                .any(|line| line.trim().eq_ignore_ascii_case("Has conflicting types: false")),
            "{summary}"
        );
    }
}

#[test]
fn daemon_type_merge_cache_hits_and_remaps_ghash() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("create a working directory");
    compile_ghash_c(
        &tools,
        &work,
        "main",
        "int answer(void);\nint entry(void) { return answer(); }\n",
    );
    let base_types = compile_ghash_c(
        &tools,
        &work,
        "ans",
        "int answer(void) { struct Known { int n; } local = {42}; return local.n; }\n",
    );
    let mut daemon = Daemon::new();
    daemon.start();
    let pdb = work.dir.join("dbg.pdb");
    let link = |expected_exit, expected_skips| {
        let result = daemon
            .command()
            .current_dir(&work.dir)
            .env("MOLD_DAEMON", "require")
            .args([
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:entry",
                "/NODEFAULTLIB",
                "/DEBUG:GHASH",
                "/OUT:dbg.exe",
                "/PDB:dbg.pdb",
                "main.obj",
                "ans.obj",
            ])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(
            Command::new(work.dir.join("dbg.exe")).status().unwrap().code(),
            Some(expected_exit)
        );
        let skips = stat(&daemon.status(), "type_merge_skips");
        println!("type merge: exit={expected_exit}, type_merge_skips={skips}");
        assert_eq!(skips, expected_skips);
    };

    link(42, 0);
    let cold = std::fs::read(&pdb).unwrap();
    link(42, 1);
    assert_eq!(std::fs::read(&pdb).unwrap(), cold);

    let edited_types = compile_ghash_c(&tools, &work, "ans", "int answer(void) { return 77; }\n");
    // Removing the local changes the actual type stream while keeping the
    // remaining GHASHes in the initial merge.
    assert_ne!(edited_types, base_types);
    link(77, 2);
    assert_pdb_summary(&tools, &pdb);

    let novel_types = compile_ghash_c(
        &tools,
        &work,
        "ans",
        "int answer(void) { struct Novel { int a, b; } local = {40, 15}; return local.a + local.b; }\n",
    );
    assert_ne!(novel_types, edited_types);
    link(55, 2);
    assert_pdb_summary(&tools, &pdb);
}

#[test]
fn daemon_selection_revalidates_default_library_resolution_and_stamps() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    let lib_dir = work.dir.join("libs");
    std::fs::create_dir(&lib_dir).unwrap();
    let archive = lib_dir.join("answer.lib");
    let object = work.object("answer");
    assert!(common::archive(&tools, &archive, &[&object]));
    let mut daemon = Daemon::new();
    daemon.start();

    let link = |expected_exit, expected_skips| {
        let result = daemon
            .command()
            .current_dir(&work.dir)
            .env("MOLD_DAEMON", "require")
            .args([
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:entry",
                "/NODEFAULTLIB",
                "/FIXED",
                "/OUT:defaults.exe",
                "/DEFAULTLIB:answer",
                "/LIBPATH:libs",
                "entry.obj",
            ])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(
            Command::new(work.dir.join("defaults.exe")).status().unwrap().code(),
            Some(expected_exit)
        );
        assert_eq!(stat(&daemon.status(), "selection_skips"), expected_skips);
    };
    link(42, 0);
    link(42, 1);

    overwrite_answer(&tools, &work, 77);
    let previous = std::fs::metadata(&archive).unwrap().modified().unwrap();
    assert!(common::archive(&tools, &archive, &[&object]));
    advance_stamp(&archive, previous);
    link(77, 1);
    link(77, 2);

    overwrite_answer(&tools, &work, 55);
    // A newly available library in the current directory shadows /LIBPATH.
    assert!(common::archive(&tools, &work.dir.join("answer.lib"), &[&object]));
    link(55, 2);
}

#[test]
fn daemon_delta_pe_reapplies_relocations_and_checks_import_library() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    let mut daemon = Daemon::new();
    daemon.start();
    let image = work.dir.join("patch.dll");
    let lib = work.dir.join("patch.lib");

    let link = |disable_delta, expected_patches| {
        let mut cmd = daemon.command();
        if disable_delta {
            cmd.env("MOLD_NO_DELTA_PE", "1");
        }
        let result = cmd
            .current_dir(&work.dir)
            .env("MOLD_DAEMON", "require")
            .args([
                "/DLL",
                "/ENTRY:entry",
                "/NODEFAULTLIB",
                "/FIXED",
                "/OUT:patch.dll",
                "/EXPORT:entry",
                "/IMPLIB:patch.lib",
                "entry.obj",
                "answer.obj",
            ])
            .output()
            .unwrap();
        assert!(result.status.success(), "{result:?}");
        assert_eq!(stat(&daemon.status(), "delta_pe_patches"), expected_patches);
    };

    let assemble_entry = |addend| {
        let object = work.object("entry");
        let previous = std::fs::metadata(&object).unwrap().modified().unwrap();
        let source = work.dir.join("entry.s");
        std::fs::write(&source, format!(".text\n.globl entry\nentry:\n  jmp answer+{addend}\n"))
            .unwrap();
        let clang = Command::new(&tools.clang)
            .args(["--target=x86_64-pc-windows-msvc", "-c"])
            .arg(source)
            .arg("-o")
            .arg(&object)
            .output()
            .unwrap();
        assert!(clang.status.success(), "{clang:?}");
        advance_stamp(&object, previous);
    };

    // Both branch destinations start at valid instructions in answer.
    assemble_answer(&tools, &work, 42, "  nop\n", "");
    link(false, 0);
    let lib_stamp = std::fs::metadata(&lib).unwrap().modified().unwrap();
    assemble_entry(1);
    link(false, 1);
    assert_eq!(std::fs::metadata(&lib).unwrap().modified().unwrap(), lib_stamp);
    let patched_image = std::fs::read(&image).unwrap();

    link(true, 1);
    assert_eq!(std::fs::read(&image).unwrap(), patched_image);
    link(false, 1);
    std::fs::remove_file(&lib).unwrap();
    assemble_entry(0);
    link(false, 1);
    assert!(lib.is_file());
}

#[test]
fn daemon_target_cache_limits_targets_and_pe_layouts_independently() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    let mut daemon = Daemon::new();
    daemon.start();

    for name in ["a.exe", "b.exe", "c.exe"] {
        run_cached_link(&daemon, &work, name, "answer.obj", &[], 42);
    }
    overwrite_answer(&tools, &work, 77);
    run_cached_link(&daemon, &work, "a.exe", "answer.obj", &[], 77);
    let status = daemon.status();
    assert_eq!(stat(&status, "selection_skips"), 1);
    assert_eq!(stat(&status, "delta_pe_patches"), 0);
    run_cached_link(&daemon, &work, "c.exe", "answer.obj", &[], 77);
    let status = daemon.status();
    assert_eq!(stat(&status, "selection_skips"), 2);
    assert_eq!(stat(&status, "delta_pe_patches"), 1);

    // b is the oldest target, with exactly eight other recently used targets.
    for i in 0..6 {
        run_cached_link(&daemon, &work, &format!("target-{i}.exe"), "answer.obj", &[], 77);
    }
    run_cached_link(&daemon, &work, "c.exe", "answer.obj", &[], 77);
    assert_eq!(stat(&daemon.status(), "selection_skips"), 3);
    run_cached_link(&daemon, &work, "b.exe", "answer.obj", &[], 77);
    assert_eq!(stat(&daemon.status(), "selection_skips"), 3);
}

#[test]
fn daemon_cache_clear_resets_entries_and_counters() {
    let tools = common::tools().expect("LLVM COFF tools");
    let work = common::work(&tools, "rel32").expect("assemble REL32 fixtures");
    thin_archive(&tools, &work, "rcsT", "answer.lib");
    let mut daemon = Daemon::new();
    daemon.start();
    run_cached_link(&daemon, &work, "first.exe", "answer.lib", &[], 42);
    run_cached_link(&daemon, &work, "second.exe", "answer.lib", &[], 42);
    let before = daemon.status();
    let clear = daemon.control("--daemon-clear");
    assert!(clear.status.success(), "{clear:?}");
    let cleared = daemon.status();
    println!("before clear\n{before}after clear\n{cleared}");
    for key in ["cached_objects", "cached_archives", "cache_bytes", "cache_hits", "cache_misses"] {
        assert!(stat(&before, key) > 0);
        assert_eq!(stat(&cleared, key), 0);
    }
    assert_eq!(stat(&cleared, "links_served"), stat(&before, "links_served"));
    run_cached_link(&daemon, &work, "after-clear.exe", "answer.lib", &[], 42);
    let after = daemon.status();
    assert_eq!(stat(&after, "cache_misses"), 3);
    assert_eq!(stat(&after, "cache_hits"), 0);
}

#[test]
fn daemon_cache_evicts_older_inputs_but_keeps_the_current_request() {
    let tools = common::tools().expect("LLVM COFF tools");
    let first = common::work(&tools, "rel32").expect("assemble first REL32 fixtures");
    let second = common::work(&tools, "rel32").expect("assemble second REL32 fixtures");
    let mut daemon = Daemon::new();
    daemon.cache_mb = "0";
    daemon.start();
    run_cached_link(&daemon, &first, "first.exe", "answer.obj", &[], 42);
    assert_eq!(stat(&daemon.status(), "cached_objects"), 2);
    run_cached_link(&daemon, &second, "second.exe", "answer.obj", &[], 42);
    let evicted = daemon.status();
    assert_eq!(stat(&evicted, "cached_objects"), 2);
    assert_eq!(stat(&evicted, "cache_misses"), 4);
    run_cached_link(&daemon, &second, "warm.exe", "answer.obj", &[], 42);
    run_cached_link(&daemon, &first, "cold.exe", "answer.obj", &[], 42);
    let status = daemon.status();
    assert_eq!(stat(&status, "cache_hits"), 2);
    assert_eq!(stat(&status, "cache_misses"), 6);
    assert_eq!(stat(&status, "cached_objects"), 2);
    println!("zero-budget cache after evictions\n{status}");
}
