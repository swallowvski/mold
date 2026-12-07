//! 段階 FIELD-1A's acceptance in one place: a proc-macro crate built with
//! `linker = mold-link`, because building against one is the test. A
//! proc-macro is a DLL, the compiler passes `/DEF:` and `/DLL` and
//! `/IMPLIB:` for it, and the compiler then loads the DLL through the
//! operating system and finds the macro by its exported name -- an image
//! whose export table is missing, wrong, or unreadable cannot be compiled
//! against at all. The user crate deriving from it is the proof; a
//! proc-macro DLL is never run, it is loaded.
//!
//! Skipped, with the reason printed, where there is no Cargo or no
//! toolchain.

mod common;

use common::{cargo, crt_libs, holds_pattern, load, run_image};
use std::path::Path;

#[test]
fn cargo_builds_a_proc_macro_with_our_linker_and_another_crate_uses_it() {
    let Some(cargo) = cargo() else {
        eprintln!("skipped: no cargo on PATH");
        return;
    };
    if crt_libs().is_none() {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries to link against");
        return;
    }

    let dir = std::env::temp_dir().join(format!("mold-cargo-pm-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for sub in ["pm/src", "user/src", ".cargo"] {
        std::fs::create_dir_all(dir.join(sub)).expect("a project directory");
    }
    write(&dir.join("Cargo.toml"), "[workspace]\nmembers = [\"pm\", \"user\"]\nresolver = \"2\"\n");
    write(
        &dir.join("pm/Cargo.toml"),
        "[package]\nname = \"pm\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [lib]\nproc-macro = true\n",
    );
    write(
        &dir.join("pm/src/lib.rs"),
        "use proc_macro::TokenStream;\n\n\
         #[proc_macro_derive(Answer)]\n\
         pub fn answer_derive(_input: TokenStream) -> TokenStream {\n\
         \x20   \"fn answer() -> i32 { 42 }\".parse().unwrap()\n\
         }\n",
    );
    write(
        &dir.join("user/Cargo.toml"),
        "[package]\nname = \"user\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\npm = { path = \"../pm\" }\n",
    );
    write(
        &dir.join("user/src/main.rs"),
        "#[derive(pm::Answer)]\nstruct Holder;\n\n\
         fn main() -> std::process::ExitCode {\n\
         \x20   std::process::ExitCode::from(answer() as u8)\n\
         }\n",
    );
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link")).display().to_string().replace('\\', "/");
    write(
        &dir.join(".cargo/config.toml"),
        &format!("[target.x86_64-pc-windows-msvc]\nlinker = \"{ours}\"\n"),
    );

    let target = dir.join("target");
    let cargo_home = dir.join("cargo-home");
    let log = dir.join("cargo.log");
    let (code, text) = common::run_logged(
        &cargo,
        &["build"],
        &dir,
        &log,
        &[("CARGO_HOME", Some(cargo_home.as_path())), ("CARGO_TARGET_DIR", Some(target.as_path()))],
        &["LIB", "LIBPATH", "RUSTFLAGS", "RUST_BACKTRACE"],
    );
    assert_eq!(code, Some(0), "cargo build with our linker failed: {text}");

    // The proc-macro target is a DLL, and the names the compiler asked for
    // in `.drectve` directives are the ones it loads. Reading them out of
    // the table is what the compiler itself does; here the successful build
    // above already proves the loader agreed, so this only records that the
    // names arrived and the DLL bit was set.
    let debug = target.join("debug");
    let dll = debug.join("pm.dll");
    let (loaded, bytes) = load(&dll);
    let lfanew = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    let characteristics = u16::from_le_bytes([bytes[lfanew + 22], bytes[lfanew + 23]]);
    assert_ne!(characteristics & 0x2000, 0, "the proc-macro target is not marked a DLL");
    assert!(
        loaded.directories.iter().any(|(index, rva, size)| *index == 0 && *rva != 0 && *size >= 40),
        "the DLL names no export directory"
    );
    assert!(
        holds_pattern(&bytes, b"__rustc_proc_macro_decls"),
        "the macro entry point the compiler exports is not in the image"
    );

    // The same `/DLL` link also answered the `/IMPLIB:` the compiler named.
    // No one reads that file in this build -- the compiler loads the DLL
    // itself -- but its bytes had to be written without error, and its DLL
    // name (`pm-<hash>.dll`, past fifteen bytes) is the shape an archive
    // spells by offset, so writing it exercises the long-names member
    // (段階 FIELD-1B). Where the compiler names the path is its own affair;
    // the tree below `debug` holds the one it asked for.
    let mut libs: Vec<std::path::PathBuf> = Vec::new();
    let mut walk = vec![debug.clone()];
    while let Some(dir) = walk.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk.push(path);
            } else if path.file_name().is_some_and(|n| n.to_string_lossy().ends_with(".lib")) {
                libs.push(path);
            }
        }
    }
    assert!(!libs.is_empty(), "the /IMPLIB file the compiler named was not written");
    for path in &libs {
        assert!(
            std::fs::metadata(path).map(|meta| meta.len() > 60).unwrap_or(false),
            "the import library {} is too short to hold a member",
            path.display()
        );
    }

    // And the crate that derived from it runs with the answer the macro
    // emitted -- proof the macro was found, called, and its tokens compiled.
    assert_eq!(run_image(&debug.join("user.exe")), Some(42), "the derived program did not answer");

    let _ = std::fs::remove_dir_all(&dir);
}

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).expect("a project file");
}
