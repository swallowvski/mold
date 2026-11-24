//! Stage 1's integrated check: the same inputs through mold-link and
//! through `lld-link`, then the two images put side by side and run.
//!
//! The comparison is field by field rather than byte by byte, as the plan
//! requires: two correct linkers may place the same chunk at different
//! addresses, so the images differ while both are right. What must agree is
//! what the loader reads -- machine, magic, subsystem, alignments, the size
//! of the headers -- and what must hold in each image on its own is that
//! the branch the object asked for lands on the code it was meant to reach.
//!
//! Without a COFF assembler and a reference linker the test says so and
//! passes, the way mold's shell-test runner skips a target whose toolchain
//! is missing. Name them with `MOLD_COFF_CLANG`, `MOLD_COFF_LLD_LINK` and
//! `MOLD_COFF_READOBJ` when they are not on PATH.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use mold_coff::coff::*;

struct Tools {
    clang: PathBuf,
    lld_link: Option<PathBuf>,
    readobj: Option<PathBuf>,
}

/// The first of an environment override and a bare name on PATH that
/// actually runs.
fn tool(override_var: &str, name: &str) -> Option<PathBuf> {
    [std::env::var_os(override_var), Some(std::ffi::OsString::from(name))]
        .into_iter()
        .flatten()
        .find(|program| runs(program, "--version"))
        .map(PathBuf::from)
}

fn runs(program: &std::ffi::OsStr, argument: &str) -> bool {
    Command::new(program)
        .arg(argument)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn tools() -> Option<Tools> {
    let clang = tool("MOLD_COFF_CLANG", "clang")?;
    Some(Tools {
        clang,
        lld_link: tool("MOLD_COFF_LLD_LINK", "lld-link"),
        readobj: tool("MOLD_COFF_READOBJ", "llvm-readobj"),
    })
}

/// A temporary directory and the objects assembled into it when the test
/// runs; mold keeps generated files out of the tree. Each test gets its own,
/// since they run side by side and one finishing must not take the other's
/// inputs with it.
struct Work {
    dir: PathBuf,
    entry: PathBuf,
    answer: PathBuf,
}

static SEQ: AtomicUsize = AtomicUsize::new(0);

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn work(tools: &Tools) -> Option<Work> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/coff/fixtures/rel32");
    let dir = std::env::temp_dir().join(format!(
        "mold-link-stage1-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).ok()?;
    let work =
        Work { dir: dir.clone(), entry: dir.join("entry.obj"), answer: dir.join("answer.obj") };
    for (source, object) in [("entry.s", &work.entry), ("answer.s", &work.answer)] {
        let ok = Command::new(&tools.clang)
            .arg("--target=x86_64-pc-windows-msvc")
            .arg("-c")
            .arg(fixtures.join(source))
            .arg("-o")
            .arg(object)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !ok {
            return None;
        }
    }
    Some(work)
}

/// Runs a linker, keeping its stderr in a file: a pipe would need the
/// child's standard handles, which a confined test process may not open.
/// Returns the exit code, so a failure says what it was.
fn run(program: &Path, args: &[&str], stderr_to: &Path) -> (Option<i32>, String) {
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(File::create(stderr_to).expect("create the stderr log")))
        .status()
        .expect("the tool ran");
    (status.code(), fs::read_to_string(stderr_to).unwrap_or_default())
}

/// The fields the loader acts on, read back out of an image.
#[derive(Debug, PartialEq, Eq)]
struct Loaded {
    machine: u16,
    magic: u16,
    subsystem: u16,
    image_base: u64,
    section_alignment: u32,
    file_alignment: u32,
    size_of_headers: u32,
    size_of_image: u32,
    entry_rva: u32,
    sections: Vec<(Vec<u8>, u32, u32, u32)>,
}

fn load(path: &Path) -> (Loaded, Vec<u8>) {
    let bytes = fs::read(path).expect("the linker wrote its output");
    let lfanew = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    assert_eq!(&bytes[lfanew..lfanew + 4], b"PE\0\0", "{}: no PE signature", path.display());
    let file = record_from_bytes::<FileHeader>(&bytes[lfanew + 4..]);
    let optional = record_from_bytes::<OptionalHeader64>(&bytes[lfanew + 24..]);
    let sections_start = lfanew + 24 + size_of::<OptionalHeader64>();
    let mut sections = Vec::new();
    for i in 0..file.number_of_sections.get() as usize {
        let hdr = record_from_bytes::<SectionHeader>(&bytes[sections_start + i * 40..]);
        let name = hdr.name.iter().copied().take_while(|&b| b != 0).collect();
        sections.push((
            name,
            hdr.virtual_address.get(),
            hdr.pointer_to_raw_data.get(),
            hdr.characteristics.get(),
        ));
    }
    (
        Loaded {
            machine: file.machine.get(),
            magic: optional.magic.get(),
            subsystem: optional.subsystem.get(),
            image_base: optional.image_base.get(),
            section_alignment: optional.section_alignment.get(),
            file_alignment: optional.file_alignment.get(),
            size_of_headers: optional.size_of_headers.get(),
            size_of_image: optional.size_of_image.get(),
            entry_rva: optional.address_of_entry_point.get(),
            sections,
        },
        bytes,
    )
}

/// Follows the `jmp` the object asked for and returns the bytes it lands
/// on: the check that a relocation reached its symbol, whatever address the
/// linker happened to choose for it.
fn branch_target(bytes: &[u8], text_rva: u32, text_offset: u32) -> Vec<u8> {
    let at = text_offset as usize;
    assert_eq!(bytes[at], 0xe9, "the link did not keep the jmp opcode");
    let displacement =
        i32::from_le_bytes([bytes[at + 1], bytes[at + 2], bytes[at + 3], bytes[at + 4]]) as i64;
    // Relative to the byte after the field, in RVA space, then back to the
    // file for the same section.
    let target_rva = text_rva as i64 + 5 + displacement;
    let at = text_offset as usize + (target_rva - text_rva as i64) as usize;
    bytes[at..at + 6].to_vec()
}

#[test]
fn stage_one_links_where_lld_links() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools) else {
        eprintln!("skipped: the stage-1 fixtures could not be assembled");
        return;
    };
    let ours = work.dir.join("mold.exe");
    let log = work.dir.join("link.log");

    let (code, log_text) = run(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        &[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:entry",
            "/NODEFAULTLIB",
            "/FIXED",
            &format!("/OUT:{}", ours.display()),
            work.entry.to_str().unwrap(),
            work.answer.to_str().unwrap(),
        ],
        &log,
    );
    assert_eq!(code, Some(0), "mold-link failed: {log_text}");

    let (ours_loaded, ours_bytes) = load(&ours);
    assert_eq!(ours_loaded.machine, IMAGE_FILE_MACHINE_AMD64);
    assert_eq!(ours_loaded.magic, 0x20b, "the output is not PE32+");
    assert_eq!(ours_loaded.subsystem, IMAGE_SUBSYSTEM_WINDOWS_CUI);
    let (text_rva, text_offset, text_flags) = ours_loaded
        .sections
        .iter()
        .find(|section| section.0 == b".text".as_slice())
        .map(|s| (s.1, s.2, s.3))
        .expect("the image has no .text");
    assert_ne!(text_flags & IMAGE_SCN_MEM_EXECUTE, 0, ".text is not executable");
    assert_eq!(
        branch_target(&ours_bytes, text_rva, text_offset),
        vec![0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3],
        "the jmp did not land on answer"
    );

    if let Some(lld_link) = &tools.lld_link {
        let reference = work.dir.join("ref.exe");
        let (code, log_text) = run(
            lld_link,
            &[
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:entry",
                "/NODEFAULTLIB",
                "/FIXED",
                &format!("/OUT:{}", reference.display()),
                work.entry.to_str().unwrap(),
                work.answer.to_str().unwrap(),
            ],
            &log,
        );
        assert_eq!(code, Some(0), "lld-link failed: {log_text}");
        let (reference_loaded, reference_bytes) = load(&reference);
        assert_eq!(ours_loaded.sections.len(), reference_loaded.sections.len());
        for field in [
            ("Machine", ours_loaded.machine as u64, reference_loaded.machine as u64),
            ("Magic", u64::from(ours_loaded.magic), u64::from(reference_loaded.magic)),
            ("Subsystem", u64::from(ours_loaded.subsystem), u64::from(reference_loaded.subsystem)),
            ("ImageBase", ours_loaded.image_base, reference_loaded.image_base),
            (
                "SectionAlignment",
                u64::from(ours_loaded.section_alignment),
                u64::from(reference_loaded.section_alignment),
            ),
            (
                "FileAlignment",
                u64::from(ours_loaded.file_alignment),
                u64::from(reference_loaded.file_alignment),
            ),
            (
                "SizeOfHeaders",
                u64::from(ours_loaded.size_of_headers),
                u64::from(reference_loaded.size_of_headers),
            ),
            (
                "SizeOfImage",
                u64::from(ours_loaded.size_of_image),
                u64::from(reference_loaded.size_of_image),
            ),
            (
                "AddressOfEntryPoint",
                u64::from(ours_loaded.entry_rva),
                u64::from(reference_loaded.entry_rva),
            ),
        ] {
            let (name, ours_value, theirs) = field;
            assert_eq!(ours_value, theirs, "{name} differs from the reference");
        }
        // The reference may place the chunk elsewhere; the branch still has
        // to reach the same code there.
        let (ref_rva, ref_offset, _) = reference_loaded
            .sections
            .iter()
            .find(|section| section.0 == b".text".as_slice())
            .map(|s| (s.1, s.2, s.3))
            .expect("the reference has no .text");
        assert_eq!(
            branch_target(&reference_bytes, ref_rva, ref_offset),
            vec![0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3],
            "the reference link disagrees with this check"
        );

        if let Some(readobj) = &tools.readobj {
            let mut command = Command::new(readobj);
            command
                .args(["--file-headers", "--section-headers"])
                .arg(&ours)
                .stdin(Stdio::null())
                .stdout(Stdio::from(File::create(work.dir.join("readobj.txt")).unwrap()))
                .stderr(Stdio::null());
            if command.status().is_ok_and(|status| status.success()) {
                let text = fs::read_to_string(work.dir.join("readobj.txt")).unwrap_or_default();
                for expected in
                    ["IMAGE_FILE_MACHINE_AMD64", "Magic: 0x20B", "IMAGE_SUBSYSTEM_WINDOWS_CUI"]
                {
                    assert!(text.contains(expected), "llvm-readobj did not report {expected}");
                }
            } else {
                eprintln!("skipped: llvm-readobj could not inspect the image");
            }
        }
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }

    // Running the image needs a Windows host: the test builds a PE for any
    // host, but only this one can execute it.
    if cfg!(windows) {
        let status = Command::new(&ours)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("the image started");
        assert_eq!(status.code(), Some(42), "the image did not exit with 42");
    } else {
        eprintln!("skipped: this host cannot run a PE image");
    }
}

#[test]
fn a_missing_object_names_the_symbol_it_leaves_undefined() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools) else {
        eprintln!("skipped: the stage-1 fixtures could not be assembled");
        return;
    };

    let out = work.dir.join("missing.exe");
    let args = [
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:entry",
        "/NODEFAULTLIB",
        "/FIXED",
        "/OUT:missing.exe",
    ];
    // Run in the working directory so that /OUT lands beside the objects.
    let status = Command::new(env!("CARGO_BIN_EXE_mold-link"))
        .current_dir(&work.dir)
        .args(args)
        .arg("entry.obj")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(File::create(work.dir.join("missing.log")).unwrap()))
        .status()
        .expect("mold-link started");
    assert!(!status.success(), "an unresolved link succeeded");
    let log = fs::read_to_string(work.dir.join("missing.log")).unwrap_or_default();
    assert!(log.contains("undefined symbol: answer"), "the message was: {log}");
    // The file that was asked for is not left behind half-written.
    assert!(!out.exists(), "a failed link left an output file behind");
}
