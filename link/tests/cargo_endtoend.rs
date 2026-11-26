//! Stage 3's acceptance in one place: a real Cargo project built with
//! `linker = mold-link`, run, and checked structurally. The libraries are found
//! through the installed locations (no `LIB`, no `LIBPATH:`), the objects come
//! as `.o` files and `.rlib` archives, and the panic path depends on the
//! unwind table being in address order.
//!
//! Skipped, with the reason printed, where there is no Cargo or no toolchain.

mod common;

use common::{cargo, crt_libs, load, run_image, unwind_records};
use std::path::Path;

/// `MOLD_KEEP_CARGO_DIR=1` leaves the build tree in place. The objects a link
/// consumed otherwise vanish, and a link recorded by `MOLD_ARGV_LOG` cannot be
/// replayed with another build of this linker (段階4-B-xxxv).
fn keep_dir() -> bool {
    std::env::var_os("MOLD_KEEP_CARGO_DIR").is_some()
}

#[test]
fn cargo_builds_a_program_with_our_linker_and_it_runs() {
    let Some(cargo) = cargo() else {
        eprintln!("skipped: no cargo on PATH");
        return;
    };
    if crt_libs().is_none() {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries to link against");
        return;
    }

    let dir = std::env::temp_dir().join(format!("mold-cargo-e2e-{}", std::process::id()));
    if !keep_dir() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    for sub in ["src/bin", "helper/src", ".cargo"] {
        std::fs::create_dir_all(dir.join(sub)).expect("a project directory");
    }
    write(
        &dir.join("Cargo.toml"),
        "[package]\nname = \"hello\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [dependencies]\nhelper = { path = \"helper\" }\n\n[workspace]\n",
    );
    write(
        &dir.join("helper/Cargo.toml"),
        "[package]\nname = \"helper\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    );
    write(&dir.join("helper/src/lib.rs"), "pub fn work() -> u8 { 40 + 2 }\n");
    write(
        &dir.join("src/main.rs"),
        "fn main() -> std::process::ExitCode {\n    std::process::ExitCode::from(helper::work() as u8)\n}\n",
    );
    write(
        &dir.join("src/bin/panicky.rs"),
        "fn main() {\n    let values = vec![1, 2, 3];\n    let found = values.iter().find(|v| **v == 7).expect(\"no seven\");\n    println!(\"{found}\");\n}\n",
    );
    // The per-target linker, spelled the way a build system spells it.
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link")).display().to_string().replace('\\', "/");
    // `-C save-temps` keeps the objects the link consumed, so a link recorded by
    // `MOLD_ARGV_LOG` can be replayed with another build of the linker -- how
    // the `.tls` fold is bisected (段階4-B-xxxv).
    write(
        &dir.join(".cargo/config.toml"),
        &format!(
            "[build]\nrustflags = [\"-C\", \"save-temps\"]\n\n[target.x86_64-pc-windows-msvc]\nlinker = \"{ours}\"\n"
        ),
    );

    let target = dir.join("target");
    let cargo_home = dir.join("cargo-home");
    let log = dir.join("cargo.log");
    let (code, text) = common::run_logged(
        &cargo,
        &["build", "--target", "x86_64-pc-windows-msvc"],
        &dir,
        &log,
        &[("CARGO_HOME", Some(cargo_home.as_path())), ("CARGO_TARGET_DIR", Some(target.as_path()))],
        &["LIB", "LIBPATH", "RUSTFLAGS", "RUST_BACKTRACE"],
    );
    assert_eq!(code, Some(0), "cargo build with our linker failed: {text}");

    let debug = target.join("x86_64-pc-windows-msvc").join("debug");
    let hello = debug.join("hello.exe");
    let panicky = debug.join("panicky.exe");
    assert_eq!(run_image(&hello), Some(42), "the program Cargo built did not run");

    // A panic has to end the way the toolchain means it to: caught by the
    // startup handler and reported as 101, not escaping as an exception.
    assert_eq!(run_image(&panicky), Some(101), "a Rust panic in our image did not end at 101");

    let (loaded, bytes) = load(&panicky);
    let records = unwind_records(&loaded, &bytes);
    assert!(
        records.len() > 100,
        "the Rust program's unwind records did not survive: {}",
        records.len()
    );
    assert!(
        records.windows(2).all(|pair| pair[0].0 < pair[1].0),
        ".pdata is not in ascending address order"
    );
    assert_ne!(loaded.import_directory.0, 0, "the image imports nothing");

    if keep_dir() {
        eprintln!("kept the build tree at {}", dir.display());
    } else {
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).expect("a project file");
}
