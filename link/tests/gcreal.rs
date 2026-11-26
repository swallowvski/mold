//! A discard pass on a real input: the static CRT, where the decision that a
//! synthetic fixture cannot show is whether a group kept alive only by its own
//! unwind half survives. 4-A-xiii found exactly that -- `libucrt`'s
//! `tmpfile.obj(.xdata)` names its own head, and a walk seeded from the half
//! dragged the whole chain in behind it, ending at `strdup.obj`, which
//! `lld-link` does not put in the image. This test pins the decision against
//! the shipping CRT, and prints the sizes the discard pass saves.
//!
//! The code to look for is read out of the library itself, so the test does
//! not bake in a byte pattern for one SDK version: the member is extracted with
//! `llvm-ar` and its first `.text*` bytes are searched in the images.

mod common;

use common::{crt_libs, holds_pattern, link_ours_optioned, link_reference_optioned, tools, work};

/// The first bytes of the first non-empty `.text*` section of a COFF object.
fn first_code(object: &[u8]) -> Option<&[u8]> {
    let sections = u16::from_le_bytes(object[2..4].try_into().ok()?) as usize;
    let optional = u16::from_le_bytes(object[16..18].try_into().ok()?) as usize;
    let table = 20 + optional;
    for i in 0..sections {
        let at = table + i * 40;
        let name = object.get(at..at + 8)?;
        let raw = u32::from_le_bytes(object[at + 16..at + 20].try_into().ok()?) as usize;
        let pointer = u32::from_le_bytes(object[at + 20..at + 24].try_into().ok()?) as usize;
        if name.starts_with(b".text") && raw >= 8 && pointer + 8 <= object.len() {
            return Some(&object[pointer..pointer + 8]);
        }
    }
    None
}

/// The total of the file sizes recorded for the sections of a PE image.
fn body_size(image: &[u8]) -> Option<usize> {
    let lfanew = u32::from_le_bytes(image[0x3c..0x40].try_into().ok()?) as usize;
    if image.get(lfanew..lfanew + 4)? != b"PE\0\0" {
        return None;
    }
    let sections = u16::from_le_bytes(image[lfanew + 6..lfanew + 8].try_into().ok()?) as usize;
    let optional = u16::from_le_bytes(image[lfanew + 20..lfanew + 22].try_into().ok()?) as usize;
    let table = lfanew + 24 + optional;
    let mut total = 0;
    for i in 0..sections {
        let at = table + i * 40;
        total += u32::from_le_bytes(image[at + 16..at + 20].try_into().ok()?) as usize;
    }
    Some(total)
}

#[test]
fn the_static_crt_keeps_only_what_is_reached() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some((msvc, ucrt, um)) = crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(ar) = tools.ar.clone() else {
        eprintln!("skipped: llvm-ar is needed to read a library member (set MOLD_COFF_LLVM_AR)");
        return;
    };
    let Some(work) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };

    // The member whose code is the measurement. `strdup` is asked for by
    // `tmpfile.obj` alone, so its presence says whether the walk that starts at
    // the CRT's own unwind halves was allowed to run away.
    let static_ucrt = ucrt.join("libucrt.lib");
    if !std::fs::exists(&static_ucrt).unwrap_or(false) {
        eprintln!("skipped: {} is not installed", static_ucrt.display());
        return;
    }
    let status = std::process::Command::new(&ar)
        .args(["x"])
        .arg(&static_ucrt)
        .arg("strdup.obj")
        .current_dir(&work.dir)
        .status()
        .expect("llvm-ar");
    if !status.success() {
        eprintln!("skipped: llvm-ar could not extract strdup.obj");
        return;
    }
    let Ok(member) = std::fs::read(work.dir.join("strdup.obj")) else {
        eprintln!("skipped: the extracted member could not be read");
        return;
    };
    let Some(needle) = first_code(&member) else {
        eprintln!("skipped: strdup.obj holds no code section");
        return;
    };
    let needle = needle.to_vec();

    let libs = [
        msvc.join("libcmt.lib"),
        msvc.join("libvcruntime.lib"),
        msvc.join("oldnames.lib"),
        ucrt.join("libucrt.lib"),
        um.join("kernel32.lib"),
    ];
    let mut paths: Vec<std::path::PathBuf> = vec![work.object("main"), work.object("helper")];
    paths.extend(libs.iter().cloned());
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    // `/ENTRY:mainCRTStartup` is what a console program asks the CRT for; the
    // shared option list names `entry`, so the extra overrides it, as the CRT
    // test does.
    let mut kept_ours = [false; 2];
    for (at, option) in [(0, "/OPT:REF"), (1, "/OPT:NOREF")] {
        let out = work.dir.join(if at == 0 { "ref.exe" } else { "noref.exe" });
        link_ours_optioned(&work, &out, &[option, "/ENTRY:mainCRTStartup"], &inputs);
        let image = std::fs::read(&out).expect("the image");
        kept_ours[at] = holds_pattern(&image, &needle);
        eprintln!(
            "ours {option}: file={} bytes, sections={} bytes, strdup.obj code {}",
            image.len(),
            body_size(&image).unwrap_or(0),
            if kept_ours[at] { "present" } else { "absent" }
        );
        if at == 0 {
            assert_eq!(common::run_image(&out), Some(42), "the discarded image no longer runs");
        }
    }
    assert!(!kept_ours[0], "/OPT:REF kept a CRT member that nothing reachable asks for");
    assert!(kept_ours[1], "/OPT:NOREF threw a CRT member away");

    if tools.lld_link.is_some() {
        for (at, option) in [(0, "/OPT:REF"), (1, "/OPT:NOREF")] {
            let out = work.dir.join(if at == 0 { "lld-ref.exe" } else { "lld-noref.exe" });
            if !link_reference_optioned(
                &tools,
                &work,
                &out,
                &[option, "/ENTRY:mainCRTStartup"],
                &inputs,
            ) {
                continue;
            }
            let image = std::fs::read(&out).expect("lld's image");
            let kept = holds_pattern(&image, &needle);
            eprintln!(
                "lld  {option}: file={} bytes, sections={} bytes, strdup.obj code {}",
                image.len(),
                body_size(&image).unwrap_or(0),
                if kept { "present" } else { "absent" }
            );
            assert_eq!(
                kept, kept_ours[at],
                "lld decides differently about that member under {option}"
            );
        }
    }
}
