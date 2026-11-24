//! Helpers shared by `mold-link`'s integration tests: find the COFF tools,
//! assemble the fixtures into a temporary directory, run a linker, read an
//! image back, and look for bytes in it.
//!
//! A test that cannot find its toolchain says so and passes, the way mold's
//! shell-test runner skips a target whose tools are missing. The names can
//! always be given by environment: `MOLD_COFF_CLANG`, `MOLD_COFF_LLD_LINK`,
//! `MOLD_COFF_READOBJ`, `MOLD_COFF_LLVM_AR`.

// Each test binary compiles this module for itself, and uses a part of it.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use mold_coff::coff::*;

pub struct Tools {
    pub clang: PathBuf,
    pub lld_link: Option<PathBuf>,
    pub readobj: Option<PathBuf>,
    pub ar: Option<PathBuf>,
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

pub fn tools() -> Option<Tools> {
    let clang = tool("MOLD_COFF_CLANG", "clang")?;
    Some(Tools {
        clang,
        lld_link: tool("MOLD_COFF_LLD_LINK", "lld-link"),
        readobj: tool("MOLD_COFF_READOBJ", "llvm-readobj"),
        ar: tool("MOLD_COFF_LLVM_AR", "llvm-ar"),
    })
}

/// A temporary directory holding the fixtures assembled as objects. mold
/// keeps generated files out of the tree, and each test gets its own
/// directory because they run side by side and one finishing must not take
/// another's inputs with it.
pub struct Work {
    pub dir: PathBuf,
    objects: HashMap<String, PathBuf>,
}

static SEQ: AtomicUsize = AtomicUsize::new(0);

impl Drop for Work {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Work {
    /// The object assembled from `<stem>.s` in the fixture directory.
    pub fn object(&self, stem: &str) -> PathBuf {
        self.objects
            .get(stem)
            .unwrap_or_else(|| panic!("no fixture named {stem}.s was assembled"))
            .clone()
    }
}

/// Assembles every `.s` under `tests/coff/fixtures/<fixtures>/` into a fresh
/// temporary directory.
pub fn work(tools: &Tools, fixtures: &str) -> Option<Work> {
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/coff/fixtures").join(fixtures);
    let dir = std::env::temp_dir().join(format!(
        "mold-link-{}-{}-{}",
        fixtures.file_name()?.to_string_lossy().replace('-', "_"),
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir_all(&dir).ok()?;
    let mut objects = HashMap::new();
    let mut sources: Vec<PathBuf> = fs::read_dir(&fixtures)
        .ok()?
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|path| path.extension().is_some_and(|ext| ext == "s"))
        .collect();
    sources.sort();
    for source in sources {
        let stem = source.file_stem()?.to_string_lossy().into_owned();
        let object = dir.join(format!("{stem}.obj"));
        let ok = Command::new(&tools.clang)
            .arg("--target=x86_64-pc-windows-msvc")
            .arg("-c")
            .arg(&source)
            .arg("-o")
            .arg(&object)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        if !ok {
            return None;
        }
        objects.insert(stem, object);
    }
    if objects.is_empty() {
        return None;
    }
    Some(Work { dir, objects })
}

/// Bundles objects into a COFF archive, the way an archiver does it.
pub fn archive(tools: &Tools, out: &Path, members: &[&Path]) -> bool {
    let Some(ar) = &tools.ar else { return false };
    let mut command = Command::new(ar);
    command
        .arg("rcs")
        .arg(out)
        .args(members)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command.status().is_ok_and(|status| status.success())
}

/// Writes a `.lib` whose members are import stubs, spelled the way an import
/// library spells them. Tests that only need to be *offered* an import use
/// this rather than reaching for a Windows SDK path, which differs between
/// machines.
pub fn write_import_library(path: &Path, symbol: &str, dll: &str, hint: u16) {
    let names = format!("{symbol}\0{dll}\0");
    let mut member: Vec<u8> = Vec::new();
    member.extend_from_slice(&0u16.to_le_bytes()); // signature 1
    member.extend_from_slice(&0xffffu16.to_le_bytes()); // where an object keeps its section count
    member.extend_from_slice(&0u16.to_le_bytes()); // version
    member.extend_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
    member.extend_from_slice(&0u32.to_le_bytes()); // time and date
    member.extend_from_slice(&(names.len() as u32).to_le_bytes());
    member.extend_from_slice(&hint.to_le_bytes()); // hint in the DLL's name table
    member.extend_from_slice(&4u16.to_le_bytes()); // type information
    member.extend_from_slice(names.as_bytes());

    let mut out = Vec::from(b"!<arch>\n".as_slice());
    let name = format!("{dll}/");
    let mut header = [b' '; 60];
    header[..name.len()].copy_from_slice(name.as_bytes());
    let size = member.len().to_string();
    header[48..48 + size.len()].copy_from_slice(size.as_bytes());
    header[58..60].copy_from_slice(b"`\n");
    out.extend_from_slice(&header);
    out.extend_from_slice(&member);
    fs::write(path, out).expect("write the import library");
}

/// Runs a program, keeping its stderr in a file: a pipe would need the
/// child's standard handles, which a confined test process may not open.
/// Returns the exit code, so a failure says what it was.
pub fn run(program: &Path, args: &[&str], stderr_to: &Path) -> (Option<i32>, String) {
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(File::create(stderr_to).expect("create the stderr log")))
        .status()
        .expect("the tool ran");
    (status.code(), fs::read_to_string(stderr_to).unwrap_or_default())
}

/// The options every stage's link uses, spelled the `link.exe` way.
pub fn options(out: &Path) -> Vec<String> {
    vec![
        "/MACHINE:X64".to_owned(),
        "/SUBSYSTEM:CONSOLE".to_owned(),
        "/ENTRY:entry".to_owned(),
        "/NODEFAULTLIB".to_owned(),
        "/FIXED".to_owned(),
        format!("/OUT:{}", out.display()),
    ]
}

/// Runs mold-link and says what it printed when it did not work.
#[track_caller]
pub fn link_ours(work: &Work, out: &Path, inputs: &[&Path]) {
    let log = work.dir.join(format!("{}.log", out.file_stem().unwrap().to_string_lossy()));
    let mut args = options(out);
    args.extend(inputs.iter().map(|path| path.to_string_lossy().into_owned()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, text) = run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &log);
    assert_eq!(code, Some(0), "mold-link failed: {text}");
}

/// Runs the reference linker on the same inputs, or says it has none.
#[track_caller]
pub fn link_reference(tools: &Tools, work: &Work, out: &Path, inputs: &[&Path]) -> bool {
    let Some(lld_link) = &tools.lld_link else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
        return false;
    };
    let log = work.dir.join(format!("{}-ref.log", out.file_stem().unwrap().to_string_lossy()));
    let mut args = options(out);
    args.extend(inputs.iter().map(|path| path.to_string_lossy().into_owned()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, text) = run(lld_link, &args, &log);
    assert_eq!(code, Some(0), "lld-link failed: {text}");
    true
}

/// The fields the loader acts on, read back out of an image.
#[derive(Debug, PartialEq, Eq)]
pub struct Loaded {
    pub machine: u16,
    pub magic: u16,
    pub subsystem: u16,
    pub image_base: u64,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub size_of_headers: u32,
    pub size_of_image: u32,
    pub entry_rva: u32,
    /// name, RVA, file offset, characteristics, virtual size.
    pub sections: Vec<(Vec<u8>, u32, u32, u32, u32)>,
    /// The import data directory: where the import directory table is and
    /// how long it is, both zero when the image imports nothing.
    pub import_directory: (u32, u32),
}

impl Loaded {
    /// The place in the file that holds an RVA, when a section covers it.
    pub fn offset_of(&self, rva: u32) -> Option<usize> {
        self.sections
            .iter()
            .find(|(_, section_rva, _, _, size)| {
                *section_rva <= rva && rva < section_rva + max(*size, 1)
            })
            .map(|(_, section_rva, file_offset, _, _)| {
                *file_offset as usize + (rva - section_rva) as usize
            })
    }

    /// The bytes of a section, for scanning.
    pub fn section_bytes<'a>(&self, bytes: &'a [u8], name: &[u8]) -> &'a [u8] {
        let (_, _, file_offset, _, size) = self
            .sections
            .iter()
            .find(|(section_name, ..)| section_name == name)
            .unwrap_or_else(|| panic!("the image has no {}", String::from_utf8_lossy(name)));
        &bytes[*file_offset as usize..*file_offset as usize + *size as usize]
    }
}

fn max(a: u32, b: u32) -> u32 {
    if a > b { a } else { b }
}

pub fn load(path: &Path) -> (Loaded, Vec<u8>) {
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
            hdr.virtual_size.get(),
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
            import_directory: (
                optional.data_directories[mold_coff::coff::IMAGE_DIRECTORY_ENTRY_IMPORT]
                    .virtual_address
                    .get(),
                optional.data_directories[mold_coff::coff::IMAGE_DIRECTORY_ENTRY_IMPORT].size.get(),
            ),
        },
        bytes,
    )
}

/// The Windows SDK's import library for kernel32, found by the same rule a
/// build system would use, or named by `MOLD_COFF_KERNEL32`. None when the
/// SDK is not on this machine, which is when the import tests skip.
pub fn kernel32_lib() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("MOLD_COFF_KERNEL32") {
        let path = PathBuf::from(path);
        if path.exists() {
            return Some(path);
        }
    }
    let roots = [
        std::env::var("ProgramFiles(x86)").unwrap_or_default(),
        std::env::var("ProgramFiles").unwrap_or_default(),
    ];
    for root in roots.iter().filter(|r| !r.is_empty()) {
        let kits = Path::new(root).join("Windows Kits\\10\\Lib");
        let Ok(entries) = fs::read_dir(&kits) else { continue };
        let mut versions: Vec<PathBuf> =
            entries.filter_map(|e| e.ok().map(|e| e.path())).filter(|p| p.is_dir()).collect();
        versions.sort();
        for version in versions.iter().rev() {
            let candidate = version.join("um\\x64\\kernel32.lib");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Whether an image holds a byte pattern, which is how a test sees that a
/// member was taken out of a library -- or left in it.
pub fn holds_pattern(bytes: &[u8], pattern: &[u8]) -> bool {
    bytes.windows(pattern.len()).any(|window| window == pattern)
}

/// Runs an image and returns its exit code, on a host that can.
pub fn run_image(path: &Path) -> Option<i32> {
    if !cfg!(windows) {
        eprintln!("skipped: this host cannot run a PE image");
        return None;
    }
    Command::new(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("the image started")
        .code()
}

/// What the loader reads, compared field by field against a reference.
#[track_caller]
pub fn assert_loader_fields(ours: &Loaded, reference: &Loaded) {
    assert_eq!(ours.sections.len(), reference.sections.len(), "a different number of sections");
    for field in [
        ("Machine", u64::from(ours.machine), u64::from(reference.machine)),
        ("Magic", u64::from(ours.magic), u64::from(reference.magic)),
        ("Subsystem", u64::from(ours.subsystem), u64::from(reference.subsystem)),
        ("ImageBase", ours.image_base, reference.image_base),
        (
            "SectionAlignment",
            u64::from(ours.section_alignment),
            u64::from(reference.section_alignment),
        ),
        ("FileAlignment", u64::from(ours.file_alignment), u64::from(reference.file_alignment)),
        ("SizeOfHeaders", u64::from(ours.size_of_headers), u64::from(reference.size_of_headers)),
        ("SizeOfImage", u64::from(ours.size_of_image), u64::from(reference.size_of_image)),
        ("AddressOfEntryPoint", u64::from(ours.entry_rva), u64::from(reference.entry_rva)),
    ] {
        let (name, ours_value, theirs) = field;
        assert_eq!(ours_value, theirs, "{name} differs from the reference");
    }
}
