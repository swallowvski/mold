//! `/DEBUG` and `/PDB:<file>`: the image names its own debug information. The
//! entry is 28 bytes at data directory 6, with the type CodeView, and it points
//! at a record starting `RSDS` that carries the PDB's GUID, age and name.
//! `lld-link` writes the same shape (measured in 段階4-B-i: `[6] rva=0x6c564
//! size=28`, Type=2, SizeOfData=96), and the two differ in what they put in the
//! time stamp and the GUID -- ours is derived from the output contents so that a link of
//! the same inputs writes the same bytes.

mod common;

use common::{crt_libs, link_ours_optioned, link_reference_optioned, run_image, tools, work};
use std::path::Path;

fn read32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

/// A data directory as (RVA, size).
fn directory(image: &[u8], index: usize) -> (u32, u32) {
    let lfanew = read32(image, 0x3c) as usize;
    let tables = lfanew + 24 + 112;
    (read32(image, tables + index * 8), read32(image, tables + index * 8 + 4))
}

/// The file offset an RVA of an initialized section sits at.
fn offset_of_rva(image: &[u8], rva: u32) -> Option<usize> {
    let lfanew = read32(image, 0x3c) as usize;
    let sections = u16::from_le_bytes([image[lfanew + 6], image[lfanew + 7]]) as usize;
    let size_optional = u16::from_le_bytes([image[lfanew + 20], image[lfanew + 21]]) as usize;
    let table = lfanew + 24 + size_optional;
    for i in 0..sections {
        let at = table + i * 40;
        let virtual_size = read32(image, at + 8);
        let section_rva = read32(image, at + 12);
        let raw_size = read32(image, at + 16);
        let raw_pointer = read32(image, at + 20);
        let span = std::cmp::max(virtual_size, raw_size);
        if rva >= section_rva && rva < section_rva + span {
            return Some(raw_pointer as usize + (rva - section_rva) as usize);
        }
    }
    None
}

/// What a debug directory says, and the record it points at.
#[derive(Debug)]
struct DebugInfo {
    size: u32,
    kind: u32,
    data_size: u32,
    signature: [u8; 4],
    age: u32,
    name: String,
}

fn debug_info(image: &[u8]) -> Option<DebugInfo> {
    let (rva, size) = directory(image, 6);
    if rva == 0 || size == 0 {
        return None;
    }
    let entry = offset_of_rva(image, rva)?;
    let kind = read32(image, entry + 12);
    let data_size = read32(image, entry + 16);
    let record_rva = read32(image, entry + 20);
    let file_address = read32(image, entry + 24);
    let record = offset_of_rva(image, record_rva)?;
    let mut signature = [0u8; 4];
    signature.copy_from_slice(&image[record..record + 4]);
    let age = read32(image, record + 20);
    let end = record + data_size as usize;
    let name_start = record + 24;
    let name = String::from_utf8_lossy(&image[name_start..end]).trim_end_matches('\0').to_owned();
    assert_eq!(
        file_address as usize,
        offset_of_rva(image, record_rva)?,
        "the entry's file offset does not match where the record is"
    );
    Some(DebugInfo { size, kind, data_size, signature, age, name })
}

#[test]
fn a_debug_image_names_its_pdb_the_way_lld_does() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some((msvc, ucrt, um)) = crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(work) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };
    let mut paths: Vec<std::path::PathBuf> = vec![work.object("main"), work.object("helper")];
    paths.extend([
        msvc.join("libcmt.lib"),
        msvc.join("libvcruntime.lib"),
        msvc.join("oldnames.lib"),
        ucrt.join("libucrt.lib"),
        um.join("kernel32.lib"),
    ]);
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    // `/DEBUG` with no `/PDB` names the output with a `.pdb` extension.
    let out = work.dir.join("dbg.exe");
    link_ours_optioned(&work, &out, &["/ENTRY:mainCRTStartup", "/DEBUG"], &inputs);
    let image = std::fs::read(&out).expect("the image");
    let ours = debug_info(&image).expect("a debug directory at index 6");
    assert_eq!(ours.size, 28, "the debug directory is not one 28-byte entry");
    assert_eq!(ours.kind, 2, "the entry does not say CodeView");
    assert_eq!(&ours.signature, b"RSDS", "the record is not a PDB70 header");
    assert_eq!(ours.age, 1);
    // Without `/PDB:` the debug file is the output's name with the extension
    // replaced, so it lands beside the image, and the record carries that file
    // name -- which is how a debugger, and Cargo looking for `<crate>.pdb`
    // next to `<crate>.exe`, find it. Appending `.pdb` to the whole path left
    // Cargo with nothing to copy (段階4-B-PDBNAME). `lld-link` places the same
    // file; measured on the same input it keeps the whole derived path in the
    // record when `/OUT` is absolute, which stays an open difference.
    let beside = out.with_extension("pdb");
    assert_eq!(
        ours.name,
        beside.to_string_lossy(),
        "the default PDB name is not the output's with the extension replaced"
    );
    assert_eq!(ours.data_size as usize, 24 + ours.name.len() + 1);
    // The PDB the record names is written next to the image, and an image
    // carrying a debug directory still runs.
    assert!(beside.exists(), "/DEBUG wrote no PDB beside the image");
    assert_eq!(run_image(&out), Some(42), "the image stopped running");

    // `/PDB:` chooses the name. The path is absolute: a relative one lands in
    // the test runner's own directory, which is how stray files get written
    // inside the repository (found when checking the tree after a restart).
    let named = work.dir.join("named.exe");
    let chosen = work.dir.join("chosen.pdb");
    let chosen_option = format!("/PDB:{}", chosen.to_string_lossy());
    link_ours_optioned(
        &work,
        &named,
        &["/ENTRY:mainCRTStartup", "/DEBUG", chosen_option.as_str()],
        &inputs,
    );
    let named = debug_info(&std::fs::read(&named).expect("the image")).expect("a debug directory");
    assert_eq!(named.name, chosen.to_string_lossy(), "/PDB: did not reach the record");

    // `lld-link` writes the same shape on the same inputs. Its own name and
    // time stamp differ, which the print below shows.
    let reference = work.dir.join("lld.exe");
    let their_pdb = work.dir.join("lld.pdb");
    let their_option = format!("/PDB:{}", their_pdb.to_string_lossy());
    if !link_reference_optioned(
        &tools,
        &work,
        &reference,
        &["/ENTRY:mainCRTStartup", "/DEBUG", their_option.as_str()],
        &inputs,
    ) {
        return;
    }
    let theirs = match debug_info(&std::fs::read(&reference).expect("lld's image")) {
        Some(info) => info,
        None => {
            eprintln!("lld wrote no debug directory for /DEBUG");
            return;
        }
    };
    eprintln!(
        "debug directory: ours {} bytes type {} data {} name {:?}; lld's {} bytes type {} data {} name {:?}",
        ours.size,
        ours.kind,
        ours.data_size,
        ours.name,
        theirs.size,
        theirs.kind,
        theirs.data_size,
        theirs.name
    );
    assert_eq!(theirs.size, ours.size, "lld's debug directory is another size");
    assert_eq!(theirs.kind, ours.kind, "lld names another kind of debug info");
    assert_eq!(&theirs.signature, b"RSDS", "lld's record is not PDB70 either");
    assert!(
        Path::new(&theirs.name).file_name().is_some_and(|name| name == "lld.pdb"),
        "lld's record names {theirs:?}"
    );
}

#[test]
fn pdbaltpath_changes_only_the_codeview_path() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let work = work(&tools, "rel32").expect("assemble the REL32 fixtures");
    let answer = work.object("answer");
    for (case, alt, expected, linkers) in [
        ("basename", "/PDBALTPATH:%_PDB%", "real_name.pdb", &["mold", "lld"][..]),
        ("literal", "/PDBALTPATH:custom_alt.pdb", "custom_alt.pdb", &["mold", "lld"][..]),
        (
            "repeated",
            "/pdbAltPath:Alt\\%_pDb%-%_PDB%",
            "Alt\\real_name.pdb-real_name.pdb",
            &["mold"][..],
        ),
    ] {
        for &linker in linkers {
            let dir = work.dir.join(format!("{case}-{linker}"));
            std::fs::create_dir(&dir).expect("create the link output directory");
            let pdb = dir.join("real_name.pdb");
            let out = dir.join(format!("{case}-{linker}.exe"));
            let pdb_option = format!("/PDB:{}", pdb.display());
            let options =
                ["/ENTRY:answer", "/DEBUG", pdb_option.as_str(), "/PDBALTPATH:unused", alt];
            if linker == "mold" {
                link_ours_optioned(&work, &out, &options, &[&answer]);
            } else if !link_reference_optioned(&tools, &work, &out, &options, &[&answer]) {
                continue;
            }
            let info =
                debug_info(&std::fs::read(out).expect("the image")).expect("CodeView record");
            assert_eq!(&info.signature, b"RSDS");
            assert_eq!(info.name, expected, "{linker} with {alt}");
            assert!(pdb.is_file(), "{linker} did not write {}", pdb.display());
        }
    }
}

/// `/DEBUG` moves the default of `/OPT:REF` the way `lld-link`'s does: on the
/// same CRT link, `/DEBUG` alone wrote 494,592 bytes -- what `/OPT:NOREF`
/// writes -- while `/DEBUG /OPT:REF` wrote back the 107,008 bytes of the
/// collected image (段階4-B-iii). The same must hold here, and both images have
/// to run.
#[test]
fn a_debug_link_keeps_uncalled_code_unless_ref_is_said() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some((msvc, ucrt, um)) = crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(work) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };
    let mut paths: Vec<std::path::PathBuf> = vec![work.object("main"), work.object("helper")];
    paths.extend([
        msvc.join("libcmt.lib"),
        msvc.join("libvcruntime.lib"),
        msvc.join("oldnames.lib"),
        ucrt.join("libucrt.lib"),
        um.join("kernel32.lib"),
    ]);
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    let kept = work.dir.join("dbg-default.exe");
    link_ours_optioned(&work, &kept, &["/ENTRY:mainCRTStartup", "/DEBUG"], &inputs);
    let collected = work.dir.join("dbg-ref.exe");
    link_ours_optioned(
        &work,
        &collected,
        &["/ENTRY:mainCRTStartup", "/DEBUG", "/OPT:REF"],
        &inputs,
    );
    let kept_size = std::fs::read(&kept).expect("the image").len();
    let collected_size = std::fs::read(&collected).expect("the image").len();
    eprintln!("ours with /DEBUG: {kept_size} bytes; with /DEBUG /OPT:REF: {collected_size} bytes");
    assert!(kept_size > collected_size, "/DEBUG left the discard pass on, unlike lld");
    assert_eq!(run_image(&kept), Some(42), "the uncollected image does not run");
    assert_eq!(run_image(&collected), Some(42), "the collected image does not run");
}

fn debug_entries(image: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let pe = u32::from_le_bytes(image[0x3c..0x40].try_into().unwrap()) as usize;
    let sections = u16::from_le_bytes(image[pe + 6..pe + 8].try_into().unwrap()) as usize;
    let opt = pe + 24;
    let opt_size = u16::from_le_bytes(image[pe + 20..pe + 22].try_into().unwrap()) as usize;
    let table = opt + opt_size;
    let dir_off = opt + 112 + 6 * 8;
    let rva = u32::from_le_bytes(image[dir_off..dir_off + 4].try_into().unwrap());
    let size = u32::from_le_bytes(image[dir_off + 4..dir_off + 8].try_into().unwrap()) as usize;
    if rva == 0 || size == 0 {
        return Vec::new();
    }
    let at = (0..sections)
        .find_map(|i| {
            let h = table + i * 40;
            let s_size = u32::from_le_bytes(image[h + 8..h + 12].try_into().unwrap());
            let s_rva = u32::from_le_bytes(image[h + 12..h + 16].try_into().unwrap());
            let s_raw = u32::from_le_bytes(image[h + 20..h + 24].try_into().unwrap());
            (s_rva..s_rva + s_size).contains(&rva).then(|| (s_raw + (rva - s_rva)) as usize)
        })
        .expect("debug directory RVA maps to a section");
    let mut entries = Vec::new();
    for slot in (0..size).step_by(28) {
        let e = at + slot;
        let kind = u32::from_le_bytes(image[e + 12..e + 16].try_into().unwrap());
        let data_size = u32::from_le_bytes(image[e + 16..e + 20].try_into().unwrap()) as usize;
        let raw_ptr = u32::from_le_bytes(image[e + 24..e + 28].try_into().unwrap()) as usize;
        entries.push((kind, image[raw_ptr..raw_ptr + data_size].to_vec()));
    }
    entries
}

#[test]
fn cetcompat_emits_extended_dll_characteristics_debug_entry() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let work = work(&tools, "rel32").expect("assemble the REL32 fixtures");
    let answer = work.object("answer");

    for (tag, extra, expect_cv, expect_cet) in [
        ("cet-only", &["/ENTRY:answer", "/CETCOMPAT"][..], false, true),
        ("cet-debug", &["/ENTRY:answer", "/DEBUG", "/CETCOMPAT"][..], true, true),
        ("cet-no", &["/ENTRY:answer", "/CETCOMPAT", "/CETCOMPAT:NO"][..], false, false),
    ] {
        for linker in ["mold", "lld"] {
            let out = work.dir.join(format!("{tag}-{linker}.exe"));
            if linker == "mold" {
                link_ours_optioned(&work, &out, extra, &[&answer]);
            } else if !link_reference_optioned(&tools, &work, &out, extra, &[&answer]) {
                continue;
            }
            let image = std::fs::read(&out).expect("linked image");
            let entries = debug_entries(&image);
            let has_cv = entries.iter().any(|(k, b)| *k == 2 && b.starts_with(b"RSDS"));
            let has_cet = entries
                .iter()
                .any(|(k, b)| *k == 20 && b.as_slice() == 1u32.to_le_bytes().as_slice());
            assert_eq!(has_cv, expect_cv, "{linker} {tag}: CodeView mismatch ({entries:?})");
            assert_eq!(has_cet, expect_cet, "{linker} {tag}: CET_COMPAT mismatch ({entries:?})");
            if cfg!(windows) {
                assert_eq!(run_image(&out), Some(42), "{linker} {tag} did not run");
            }
        }
    }
}
