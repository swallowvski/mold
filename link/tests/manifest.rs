//! `/MANIFEST:EMBED` and `/MANIFESTINPUT:`: the application manifest the
//! linker carries inside the image. `lld-link` stores the input XML as its
//! own bytes -- measured on the link `cargo build` (debug) of ripgrep asks
//! for, where the text `requestedExecutionLevel` reads straight back out of
//! the image -- so that is what we do, filed under RT_MANIFEST (24) as name
//! 1 for an executable (2 for a DLL) in the resource directory.
//!
//! Reading the tree by hand keeps the test honest about the shape: three
//! directory levels, one data entry, and the XML at the address that entry
//! names. The `run` check says the loader accepts what we wrote.

mod common;

use common::{link_ours_optioned, link_reference_optioned, run_image, tools, work};
use std::path::{Path, PathBuf};

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// The file offset an RVA lands on, walked through the section table.
fn offset_of_rva(pe: &[u8], rva: u32) -> usize {
    let headers = word(pe, 0x3C) as usize;
    let sections = u16::from_le_bytes([pe[headers + 6], pe[headers + 7]]) as usize;
    let optional = u16::from_le_bytes([pe[headers + 20], pe[headers + 21]]) as usize;
    let mut here = headers + 24 + optional;
    for _ in 0..sections {
        let virtual_size = word(pe, here + 8);
        let virtual_address = word(pe, here + 12);
        let raw_size = word(pe, here + 16);
        let raw_pointer = word(pe, here + 20);
        let span = virtual_size.max(raw_size);
        if rva >= virtual_address && rva < virtual_address + span {
            return (raw_pointer + (rva - virtual_address)) as usize;
        }
        here += 40;
    }
    panic!("rva {rva:#x} sits outside every section");
}

/// The resource directory entry: (rva, size) of the tree, either of which is
/// zero for "the image carries no resources".
fn resource_directory(pe: &[u8]) -> (u32, u32) {
    let headers = word(pe, 0x3C) as usize;
    // PE32+: the directory array starts 112 bytes into the optional header.
    let at = headers + 24 + 112 + 2 * 8;
    (word(pe, at), word(pe, at + 4))
}

fn fixture_manifest() -> PathBuf {
    // The fixtures live at the repository root, one level above this crate
    // (`CARGO_MANIFEST_DIR` is `link/`).
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/coff/fixtures/manifest/Manifest.xml");
    path.canonicalize().unwrap_or(path)
}

#[test]
fn the_manifest_rides_in_the_image() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the stage 1 fixtures could not be assembled");
        return;
    };
    let entry = work.object("entry");
    let answer = work.object("answer");
    let inputs: Vec<&Path> = vec![entry.as_path(), answer.as_path()];
    let xml_path = fixture_manifest();
    let xml = std::fs::read(&xml_path).expect("the manifest fixture");
    let input_arg = format!("/MANIFESTINPUT:{}", xml_path.display());
    let out = work.dir.join("manifest.exe");
    link_ours_optioned(&work, &out, &["/MANIFEST:EMBED", &input_arg], &inputs);
    let pe = std::fs::read(&out).expect("the linked image");

    let (tree_rva, tree_size) = resource_directory(&pe);
    assert_ne!(tree_rva, 0, "the resource directory stayed empty");
    let tree = offset_of_rva(&pe, tree_rva);
    assert!(tree_size as usize >= 76 + xml.len(), "the directory claims {tree_size} bytes");

    // Type level: one entry, RT_MANIFEST, pointing at a child directory.
    // `IMAGE_RESOURCE_DIRECTORY` is 12 bytes of header, two u16 counts at +12
    // and +14, then entries of (id, offset) from +16 (PE/COFF spec, 16-byte header).
    let named = u16::from_le_bytes([pe[tree + 12], pe[tree + 13]]);
    let ids = u16::from_le_bytes([pe[tree + 14], pe[tree + 15]]);
    assert_eq!(named, 0, "the type directory names entries, which we do not write");
    assert_eq!(ids, 1, "the type directory is not one entry");
    assert_eq!(word(&pe, tree + 16), 24, "the resource type is not RT_MANIFEST");
    let child = word(&pe, tree + 20);
    assert_ne!(child & 0x8000_0000, 0, "the type entry should name a directory");

    // Name level: id 1 for an executable.
    let name = tree + (child & 0x7fff_ffff) as usize;
    assert_eq!(word(&pe, name + 16), 1, "an executable's manifest is named 1");
    let child = word(&pe, name + 20);
    // Language level: neutral (0), and no high bit -- a data entry follows.
    let lang = tree + (child & 0x7fff_ffff) as usize;
    assert_eq!(word(&pe, lang + 16), 0, "the language is not neutral");
    let data = tree + word(&pe, lang + 20) as usize;
    let data_rva = word(&pe, data);
    let data_size = word(&pe, data + 4);
    assert_eq!(data_size as usize, xml.len(), "the data entry miscounts the XML");

    // The bytes at the address the entry names are the file, unchanged --
    // `lld-link`'s own shape (measured 段階 MANIFEST-IMPL).
    let at = offset_of_rva(&pe, data_rva);
    assert_eq!(&pe[at..at + xml.len()], xml.as_slice(), "the XML was not stored raw");

    // The loader agrees: the image still runs.
    assert_eq!(run_image(&out), Some(42), "the manifested image stopped answering");
}

#[test]
fn no_manifest_leaves_the_directory_empty() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the stage 1 fixtures could not be assembled");
        return;
    };
    let entry = work.object("entry");
    let answer = work.object("answer");
    let inputs: Vec<&Path> = vec![entry.as_path(), answer.as_path()];
    let out = work.dir.join("nomanifest.exe");
    link_ours_optioned(&work, &out, &["/MANIFEST:NO"], &inputs);
    let pe = std::fs::read(&out).expect("the linked image");
    assert_eq!(resource_directory(&pe), (0, 0), "a refused manifest still wrote a directory");
    assert_eq!(run_image(&out), Some(42));
}

#[test]
fn the_reference_linker_stores_the_same_bytes() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the stage 1 fixtures could not be assembled");
        return;
    };
    let entry = work.object("entry");
    let answer = work.object("answer");
    let inputs: Vec<&Path> = vec![entry.as_path(), answer.as_path()];
    let xml_path = fixture_manifest();
    let input_arg = format!("/MANIFESTINPUT:{}", xml_path.display());
    let out = work.dir.join("refmanifest.exe");
    link_reference_optioned(&tools, &work, &out, &["/MANIFEST:EMBED", &input_arg], &inputs);
    let pe = std::fs::read(&out).expect("the reference image");
    let (tree_rva, _) = resource_directory(&pe);
    assert_ne!(tree_rva, 0, "lld wrote no resource directory for /MANIFEST:EMBED");
    // The XML appears raw in lld's image too (the measured ground truth our
    // shape follows).
    let needle = "requestedExecutionLevel";
    let text = String::from_utf8_lossy(&pe);
    assert!(text.contains(needle), "lld's image does not carry the manifest text");
}
