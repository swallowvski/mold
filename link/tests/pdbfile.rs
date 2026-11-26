//! The PDB `/DEBUG` writes has to be a file a tool can open, and it has to be
//! the file the image's debug record names: the same GUID and age in both. The
//! check runs `llvm-pdbutil` over our own output -- the reader that matters,
//! since it is what a debugger builds on -- and compares the stream inventory
//! with the one `lld-link` writes for the same inputs (段階4-B-i, 4-B-vii).
//!
//! Visual Studio itself is the final word in the plan's acceptance condition,
//! and it cannot be consulted on a machine without it; that is recorded in
//! `COFF_PROGRESS.md` as unconfirmed rather than claimed here.

mod common;

use common::{link_ours_optioned, link_reference_optioned, pdb_dump, run_image, tools, work};
use std::path::Path;

#[test]
fn pdb_write_failure_preserves_the_executable() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler");
        return;
    };
    let work = work(&tools, "rel32").expect("assemble rel32 fixtures");
    let out = work.dir.join("previous.exe");
    let previous = b"previous executable contents";
    std::fs::write(&out, previous).unwrap();

    for path in [&out, &work.dir.join("new.exe")] {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_mold-link"))
            .current_dir(&work.dir)
            .args([
                "/MACHINE:X64",
                "/SUBSYSTEM:CONSOLE",
                "/ENTRY:answer",
                "/NODEFAULTLIB",
                "/DEBUG",
            ])
            .arg("/PDB:missing/probe.pdb")
            .arg(format!("/OUT:{}", path.display()))
            .arg(work.object("answer"))
            .output()
            .unwrap();
        assert!(!result.status.success());
        let diagnostic = String::from_utf8_lossy(&result.stderr);
        assert!(
            diagnostic.contains("probe.pdb") && diagnostic.contains("could not be written"),
            "{diagnostic}"
        );
        if path == &out {
            assert!(std::fs::read(path).unwrap() == previous, "existing executable was replaced");
        } else {
            assert!(!path.exists(), "failed link created an executable");
        }
    }
}

fn field(text: &str, label: &str) -> Option<String> {
    let line = text.lines().find(|line| line.trim_start().starts_with(label))?;
    Some(line.split_once(':')?.1.trim().to_owned())
}

#[test]
fn pdb_identity_tracks_code_and_debug_info() {
    let Some(tools) = tools() else { return };
    let (Some(readobj), Some(_)) = (&tools.readobj, &tools.pdbutil) else {
        eprintln!("skipped: llvm-readobj and llvm-pdbutil required");
        return;
    };
    let work = work(&tools, "rel32").expect("assemble fixtures");
    let source = work.dir.join("entry.c");
    let object = work.dir.join("entry.obj");
    let out = work.dir.join("entry.exe");
    let pdb = work.dir.join("entry.pdb");
    let option = format!("/PDB:{}", pdb.display());
    let compile = |body| {
        std::fs::write(&source, body).unwrap();
        assert!(
            std::process::Command::new(&tools.clang)
                .args(["--target=x86_64-pc-windows-msvc", "-g", "-gcodeview", "-c"])
                .arg(&source)
                .arg("-o")
                .arg(&object)
                .status()
                .unwrap()
                .success()
        );
    };
    let link = || {
        link_ours_optioned(&work, &out, &["/DEBUG", &option], &[&object]);
        let dump = std::process::Command::new(readobj)
            .arg("--coff-debug-directory")
            .arg(&out)
            .output()
            .unwrap();
        assert!(dump.status.success());
        let pe = String::from_utf8(dump.stdout).unwrap();
        let summary = pdb_dump(&tools, &["dump", "--summary"], &pdb).unwrap();
        let guid = field(&summary, "GUID:").unwrap();
        assert_eq!(field(&pe, "PDBGUID:").as_ref(), Some(&guid));
        assert_eq!(field(&pe, "PDBAge:").as_deref(), Some("1"));
        assert_eq!(field(&summary, "Age:").as_deref(), Some("1"));
        guid
    };
    compile("int entry(void) { return 42; }\n");
    let first = link();
    assert_eq!(first, link(), "identical relink changed the GUID");
    compile("\nint entry(void) { return 42; }\n");
    let shifted = link();
    assert_ne!(first, shifted, "source line change reused the GUID");
    compile("\nint entry(void) { return 43; }\n");
    assert_ne!(shifted, link(), "changed code reused the GUID");
}

#[test]
fn the_pdb_we_write_opens_and_matches_the_image() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    if tools.pdbutil.is_none() {
        eprintln!("skipped: no llvm-pdbutil found (set MOLD_COFF_PDBUTIL)");
        return;
    }
    let entry = work.object("entry");
    let answer = work.object("answer");
    let inputs = [entry.as_path(), answer.as_path()];

    // An absolute PDB path: a relative one would land wherever the test runner
    // happens to be, which is how stray files get left in a repository.
    let pdb = work.dir.join("pdbfile.pdb");
    let out = work.dir.join("pdb.exe");
    let option = format!("/PDB:{}", pdb.to_string_lossy());
    link_ours_optioned(&work, &out, &["/DEBUG", option.as_str()], &inputs);
    assert!(pdb.exists(), "/DEBUG wrote no PDB at {}", pdb.display());
    assert_eq!(run_image(&out), Some(42), "the image does not run");

    let text = pdb_dump(&tools, &["dump", "--summary"], &pdb).expect("llvm-pdbutil read our PDB");
    eprintln!(
        "our PDB: {}",
        text.lines().filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join(" | ")
    );
    if let Some(readobj) = &tools.readobj {
        let output = std::process::Command::new(readobj)
            .arg("--coff-debug-directory")
            .arg(&out)
            .output()
            .expect("run llvm-readobj");
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let image = String::from_utf8(output.stdout).expect("llvm-readobj output");
        for (pe_label, pdb_label) in [("PDBGUID:", "GUID:"), ("PDBAge:", "Age:")] {
            let expected = field(&text, pdb_label).expect("PDB identity field");
            assert_eq!(field(&image, pe_label), Some(expected), "{pe_label} differs from the PDB");
        }
        assert_eq!(field(&image, "PDBFileName:"), Some(pdb.display().to_string()));
    } else {
        eprintln!("skipped EXE/PDB identity comparison: no llvm-readobj found");
    }
    // Seven fixed streams, the linker module, section headers, and shared
    // public records and their index for the two assembly labels (no input CodeView).
    assert_eq!(field(&text, "Number of streams"), Some("11".to_owned()));
    let shared = pdb_dump(&tools, &["dump", "--gsi-records"], &pdb).expect("shared symbols");
    assert_eq!(shared.matches("S_PUB32 ").count(), 2, "{shared}");
    let publics =
        pdb_dump(&tools, &["dump", "--publics", "--public-extras"], &pdb).expect("public index");
    // entry precedes answer in .text, but follows it in the name-sorted records.
    let record_offset = |name: &str| {
        let line = shared
            .lines()
            .find(|l| l.contains("S_PUB32 ") && l.ends_with(&format!("`{name}`")))
            .unwrap();
        line.split_once('|').unwrap().0.trim()
    };
    let (_, map) = publics.split_once("Address Map").expect("public address map");
    let offsets: Vec<_> = map.lines().filter_map(|l| l.trim().strip_prefix("off = ")).collect();
    assert_eq!(offsets, [record_offset("entry"), record_offset("answer")]);
    assert_eq!(field(&text, "Block Size"), Some("4096".to_owned()));

    // The section contributions can only be read out against a copy of the
    // image's section headers (DbgStreamArray[5]); `lld-link` writes one, and
    // without it the dump fails outright.
    let contribs = pdb_dump(&tools, &["dump", "--section-contribs"], &pdb)
        .expect("llvm-pdbutil could not read our section contributions");
    assert!(
        contribs.contains("SC[.text]"),
        "our section contributions name no section: {contribs}"
    );

    // The module streams are only written for inputs that carry CodeView, and
    // these fixtures do not, so reading them is checked in the CodeView case
    // (段階4-B-xvii): a malformed record there made `llvm-pdbutil` crash with an
    // access violation instead of reporting an error.

    // Walking the symbols has to work too. With the type stream's hash-bucket
    // count left at zero, `llvm-pdbutil` crashed (0xC0000005) on our file even
    // though it printed an ordinary "module stream not present" for `lld-link`'s
    // (段階4-B-xviii pinned the cause by swapping single streams between the two).
    pdb_dump(&tools, &["dump", "--symbols"], &pdb)
        .expect("llvm-pdbutil could not walk the symbols of our PDB");

    // The DBI stream names every input, and `llvm-pdbutil` reads them back.
    // This is what 段階4-B-xv unlocked: a File Info table with one row per
    // module and the EC substream `lld-link` writes. Before that the tool
    // reported an empty list without any diagnostic.
    let modules = pdb_dump(&tools, &["dump", "--modules"], &pdb).expect("modules of our PDB");
    assert!(
        modules.contains("entry.obj")
            && modules.contains("answer.obj")
            && modules.contains("* Linker *"),
        "our PDB does not name every input: {modules}"
    );
    eprintln!(
        "modules: {}",
        modules
            .lines()
            .filter(|l| l.contains("Mod ") || l.contains("debug stream"))
            .collect::<Vec<_>>()
            .join(" | ")
    );

    // The same check on `lld-link`'s file, printed: ours carries the container
    // and the empty streams, and what lld adds is what still has to be filled.
    let their_pdb = work.dir.join("lld.pdb");
    let their_option = format!("/PDB:{}", their_pdb.to_string_lossy());
    let reference = work.dir.join("lld.exe");
    if !link_reference_optioned(
        &tools,
        &work,
        &reference,
        &["/DEBUG", their_option.as_str()],
        &inputs,
    ) {
        return;
    }
    let theirs = Path::new(&their_pdb);
    let Some(theirs_text) = pdb_dump(&tools, &["dump", "--summary"], theirs) else {
        eprintln!("llvm-pdbutil could not read lld's PDB");
        return;
    };
    eprintln!(
        "streams: ours {} of {} blocks, lld's {} of {} blocks",
        field(&text, "Number of streams").unwrap_or_default(),
        field(&text, "Number of blocks").unwrap_or_default(),
        field(&theirs_text, "Number of streams").unwrap_or_default(),
        field(&theirs_text, "Number of blocks").unwrap_or_default(),
    );
    assert!(
        pdb_dump(&tools, &["dump", "--named-streams"], &pdb)
            .is_some_and(|out| out.contains("/names") && out.contains("/LinkInfo")),
        "our named stream map does not resolve both names"
    );
}

/// A link with the static CRT pulls `cl`-compiled members whose CodeView is
/// shaped differently from clang's: records that stop two bytes short of a
/// four-byte boundary, and subsections whose declared length is not a multiple
/// of four. The PDB has to be walkable for those inputs too -- a length word
/// copied unaltered made `llvm-pdbutil dump --symbols` fail outright
/// (段階4-B-xxiv).
#[test]
fn a_crt_link_writes_a_pdb_the_tool_can_walk() {
    let Some(tools) = tools() else {
        return;
    };
    let Some((msvc, ucrt, um)) = common::crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(work) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };
    if tools.pdbutil.is_none() {
        eprintln!("skipped: no llvm-pdbutil found (set MOLD_COFF_PDBUTIL)");
        return;
    }
    let out = work.dir.join("crt-pdb.exe");
    let pdb = work.dir.join("crt-pdb.pdb");
    let option = format!("/PDB:{}", pdb.to_string_lossy());
    let paths = [
        work.object("helper"),
        work.object("main"),
        msvc.join("libcmt.lib"),
        msvc.join("vcruntime.lib"),
        msvc.join("oldnames.lib"),
        ucrt.join("ucrt.lib"),
        um.join("kernel32.lib"),
    ];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();
    link_ours_optioned(&work, &out, &["/ENTRY:mainCRTStartup", "/DEBUG", option.as_str()], &inputs);
    assert_eq!(run_image(&out), Some(42), "the CRT program does not run");
    assert!(pdb.exists(), "no PDB was written at {}", pdb.display());

    // Every module's stream has to walk, and the records have to be counted.
    let symbols = pdb_dump(&tools, &["dump", "--symbols"], &pdb)
        .expect("llvm-pdbutil could not walk the symbols of a CRT PDB");
    let records = symbols
        .lines()
        .filter(|line| line.trim_start().starts_with(|c: char| c.is_ascii_digit()))
        .filter(|line| line.contains('|'))
        .count();
    eprintln!("CRT PDB: {records} symbol records listed");
    assert!(records > 500, "few symbols survive the copy: {records}");
    let stats = pdb_dump(&tools, &["dump", "--sym-stats"], &pdb).expect("sym-stats of a CRT PDB");
    assert!(stats.contains("entries"), "no symbol statistics: {stats}");
    let modules = pdb_dump(&tools, &["dump", "--modules"], &pdb).expect("modules of a CRT PDB");
    let with_streams = modules
        .lines()
        .filter(|line| line.contains("debug stream: ") && !line.contains("65535"))
        .count();
    eprintln!("CRT PDB: {with_streams} modules name a real module stream");
    assert!(with_streams > 20, "the CRT members' symbols were not copied: {with_streams}");
}

/// `/OPT:REF` discards the code of members nobody called, but every member that
/// was read stays a module of the PDB. Leaving the fully discarded ones out
/// dropped 60 CRT modules from ours while `lld-link` named them (段階4-OPT4), so
/// the set of named modules must not change between the two settings.
#[test]
fn an_opt_ref_link_names_the_same_modules() {
    let Some(tools) = tools() else { return };
    let Some((msvc, ucrt, um)) = common::crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(work) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };
    if tools.pdbutil.is_none() {
        eprintln!("skipped: no llvm-pdbutil found (set MOLD_COFF_PDBUTIL)");
        return;
    }
    let paths = [
        work.object("helper"),
        work.object("main"),
        msvc.join("libcmt.lib"),
        msvc.join("vcruntime.lib"),
        msvc.join("oldnames.lib"),
        ucrt.join("ucrt.lib"),
        um.join("kernel32.lib"),
    ];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();
    let mut counts = Vec::new();
    for extra in ["", "/OPT:REF"] {
        let tag = if extra.is_empty() { "plain" } else { "optref" };
        let out = work.dir.join(format!("optref-{tag}.exe"));
        let pdb = work.dir.join(format!("optref-{tag}.pdb"));
        let name = format!("/PDB:{}", pdb.to_string_lossy());
        let mut options = vec!["/ENTRY:mainCRTStartup".to_string(), "/DEBUG".to_string(), name];
        if !extra.is_empty() {
            options.push(extra.to_string());
        }
        let refs: Vec<&str> = options.iter().map(String::as_str).collect();
        link_ours_optioned(&work, &out, &refs, &inputs);
        assert_eq!(run_image(&out), Some(42), "{extra}: the CRT program does not run");
        let modules = pdb_dump(&tools, &["dump", "--modules"], &pdb)
            .expect("llvm-pdbutil could not read the modules");
        let count = modules.lines().filter(|line| line.starts_with("Mod ")).count();
        eprintln!("modules with `{extra}`: {count}");
        counts.push(count);
    }
    assert!(counts[0] > 20, "the CRT members were not named at all: {}", counts[0]);
    assert_eq!(
        counts[0], counts[1],
        "`/OPT:REF` changed which modules the PDB names: {} vs {}",
        counts[0], counts[1]
    );
}

/// An input that carries CodeView (`-g`) has to get a module stream of its own,
/// and that stream has to be walkable by the tool. `lld-link` leaves the index
/// absent for the assembly fixtures, so this case needs its own input: the
/// `codeview` fixture (段階4-B-xx).
#[test]
fn a_codeview_input_gets_a_module_stream_the_tool_can_read() {
    let Some(tools) = tools() else {
        return;
    };
    let Some(work) = work(&tools, "codeview") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    if tools.pdbutil.is_none() {
        eprintln!("skipped: no llvm-pdbutil found (set MOLD_COFF_PDBUTIL)");
        return;
    }
    let one = work.object("one");
    let inputs = [one.as_path()];
    let out = work.dir.join("cv.exe");
    let pdb = work.dir.join("cv.pdb");
    let option = format!("/PDB:{}", pdb.to_string_lossy());
    link_ours_optioned(&work, &out, &["/DEBUG", option.as_str(), "/ENTRY:answer"], &inputs);
    assert_eq!(run_image(&out), Some(42), "the image does not run");

    let modules = pdb_dump(&tools, &["dump", "--modules"], &pdb).expect("modules of our PDB");
    assert!(modules.contains("one.obj"), "our PDB names no module: {modules}");
    assert!(
        modules.contains("debug stream: 7"),
        "the CodeView input names no module stream: {modules}"
    );
    assert_eq!(
        modules.lines().filter(|line| line.contains("Mod ")).count(),
        2,
        "the input and the synthetic module should both be listed: {modules}"
    );
    // The DBI's file info substream names the source file the object lists, so
    // the tool reports one file for the module and prints its path
    // (段階4-B-xxxi).
    assert!(modules.contains("# files: 1"), "our module declares no source file: {modules}");
    let files = pdb_dump(&tools, &["dump", "--files"], &pdb)
        .expect("llvm-pdbutil could not read the file table of our PDB");
    assert!(files.contains("one.c"), "the source file is not listed: {files}");

    // Walking the records is the point: a record that was not padded to four
    // bytes made the tool report "the stream is too short to perform the
    // requested operation", and a zero hash-bucket count crashed it outright.
    let symbols = pdb_dump(&tools, &["dump", "--symbols"], &pdb)
        .expect("llvm-pdbutil could not walk the symbols of our PDB");
    assert!(symbols.contains("S_OBJNAME"), "our module stream holds no object name: {symbols}");
    let shared = pdb_dump(&tools, &["dump", "--gsi-records"], &pdb).expect("shared symbols");
    let mut public =
        shared.lines().skip_while(|l| !(l.contains("S_PUB32 ") && l.ends_with("`answer`")));
    assert!(public.next().is_some(), "{shared}");
    assert_eq!(public.next().unwrap().trim(), "flags = function, addr = 0001:0000");
    let mut procedure = symbols
        .lines()
        .skip_while(|line| !(line.contains("S_GPROC32 ") && line.ends_with("`answer`")));
    assert!(procedure.next().is_some(), "missing procedure answer");
    assert!(
        procedure
            .take_while(|line| !line.contains(" | S_"))
            .any(|line| line.contains("type = `0x1001 (int ())`")),
        "wrong function type: {symbols}"
    );

    // The records the object carries have to arrive where `lld-link` puts
    // them: the statistics count eight of them, and the walk names records we
    // never wrote ourselves (段階4-B-xxii).
    for name in ["S_COMPILE3", "S_LOCAL", "S_FRAMEPROC"] {
        assert!(symbols.contains(name), "our module stream is missing {name}: {symbols}");
    }

    // What is still open, printed rather than asserted: the values the object's
    // relocations name (a function's `end`, a def-range's offset), the ID-form
    // kinds (`S_GPROC32_ID` where `lld-link` writes `S_GPROC32`, `S_PROC_ID_END`
    // where it writes `S_END`), the type index into the TPI stream, and the line
    // info that would make `# files` one. Those are the byte differences
    // measured against `lld-link` in 段階4-B-xxii.
    let stats = |text: &str| -> String {
        text.lines()
            .filter(|line| line.contains("Stream ") || line.trim_start().starts_with("Total:"))
            .map(str::trim)
            .collect::<Vec<_>>()
            .join(" | ")
    };
    let ours = pdb_dump(&tools, &["dump", "--sym-stats"], &pdb).expect("our symbol statistics");
    assert!(ours.contains("8 entries"), "the copy of the object's records lost some: {ours}");
    // The object holds its function records in the ID form (`S_GPROC32_ID`,
    // `S_PROC_ID_END`); a PDB without a stream of symbol IDs has to name them
    // plainly, as `lld-link` does (段階4-B-xxv).
    assert!(!ours.contains("_ID"), "ID-form records were not rewritten: {ours}");
    // The copy has to keep the closing record, and the procedure has to name it:
    // `llvm-pdbutil` lists both by name when the pair is intact (段階4-B-xxvii).
    let symbols =
        pdb_dump(&tools, &["dump", "--symbols"], &pdb).expect("our symbols must be walkable");
    for name in ["S_GPROC32", "S_END"] {
        assert!(symbols.contains(name), "{name} is missing from our module stream: {symbols}");
    }
    // The synthetic `* Linker *` module names itself and where the link ran. The
    // environment block only walks when the pair run ends with an empty name and
    // a further NUL, so this is the assertion that pins that rule (段階4-B-xxx).
    assert!(
        symbols.contains("S_ENVBLOCK") && symbols.contains("cwd"),
        "the linker module's environment block is not walked: {symbols}"
    );
    let reference = work.dir.join("cv-lld.exe");
    let their_pdb = work.dir.join("cv-lld.pdb");
    let their_option = format!("/PDB:{}", their_pdb.to_string_lossy());
    if link_reference_optioned(
        &tools,
        &work,
        &reference,
        &["/DEBUG", their_option.as_str(), "/ENTRY:answer"],
        &inputs,
    ) && let Some(theirs) = pdb_dump(&tools, &["dump", "--sym-stats"], &their_pdb)
    {
        eprintln!("sym-stats ours: {}", stats(&ours));
        eprintln!("sym-stats lld : {}", stats(&theirs));
    }
}
