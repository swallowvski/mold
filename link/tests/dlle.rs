//! What a `/DLL` link writes, measured against `lld-link` on the same
//! object -- and proven the way a proc-macro loader uses the result: an
//! ordinary program loads the DLL, finds its two exported names with
//! `GetProcAddress`, reads the exported variable and calls the exported
//! function (段階 FIELD-1A).
//!
//! The `/DEF:` file pins the names and their ordinals here, including a gap
//! (nothing sits at ordinal 2) and a DATA export. The Rust compiler passes
//! the same `/DEF:` shape but leaves the `EXPORTS` list empty, naming the
//! names instead in `.drectve` directives -- a path the Cargo proc-macro
//! test walks; this one walks the grammar and the table.

mod common;

use common::{Tools, crt_libs, load, run_image, tools, work};
use std::path::Path;
use std::process::Command;

/// Runs mold-link with exactly these arguments and says what it printed
/// when it did not work. The DLL needs its own runner because none of the
/// shared ones fits: they insist on an entry point, and a library whose
/// startup nobody defines is the point of the test.
#[track_caller]
fn link_ours(out: &Path, extra: &[&str], inputs: &[&Path]) {
    link_ours_text(out, extra, inputs);
}

/// mold-link on these arguments, answering with everything it printed.
/// The warnings are part of what a `.def` file's import lines get right,
/// so some callers read the text back (段階 FIELD-1C).
#[track_caller]
fn link_ours_text(out: &Path, extra: &[&str], inputs: &[&Path]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mold-link"));
    command.arg("/MACHINE:X64").arg(format!("/OUT:{}", out.display()));
    command.args(extra);
    command.args(inputs.iter().map(|path| path.to_string_lossy().into_owned()));
    let output = command.output().expect("mold-link started");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "mold-link failed: {text}");
    text
}

/// The reference linker on the same arguments.
#[track_caller]
fn link_reference(tools: &Tools, out: &Path, extra: &[&str], inputs: &[&Path]) -> bool {
    let Some(lld_link) = &tools.lld_link else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
        return false;
    };
    let mut command = Command::new(lld_link);
    command.arg("/MACHINE:X64").arg(format!("/OUT:{}", out.display()));
    command.args(extra);
    command.args(inputs.iter().map(|path| path.to_string_lossy().into_owned()));
    command.arg("/NOLOGO");
    let output = command.output().expect("lld-link started");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.status.code(), Some(0), "lld-link failed: {text}");
    true
}

/// One named export as the table spells it: name, the ordinal assigned to
/// it, and the RVA its slot holds.
type Named = (String, u16, u32);

/// The export directory as the loader reads it: the file header's
/// characteristics and entry point, the directory's counts and the name it
/// gives the image, and every named export. The test parses the table
/// itself rather than asking a tool, because the exact bytes are what a
/// proc-macro loader trusts.
fn export_view(image: &Path) -> (u16, u32, u32, u32, u32, String, Vec<Named>) {
    let (loaded, bytes) = load(image);
    let lfanew = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    let characteristics = u16::from_le_bytes([bytes[lfanew + 22], bytes[lfanew + 23]]);
    let (dir_rva, dir_size) = loaded
        .directories
        .iter()
        .find(|(index, _, _)| *index == 0)
        .map(|(_, rva, size)| (*rva, *size))
        .expect("the image names an export directory");
    assert!(dir_size >= 40, "the directory is shorter than the format");
    let at = loaded.offset_of(dir_rva).expect("the directory sits in a section");
    let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let string = |rva: u32| {
        let at = loaded.offset_of(rva).expect("a name sits in a section");
        let end = bytes[at..].iter().position(|byte| *byte == 0).expect("a NUL-terminated name");
        String::from_utf8_lossy(&bytes[at..at + end]).into_owned()
    };
    let name_rva = u32_at(at + 12);
    let ordinal_base = u32_at(at + 16);
    let functions = u32_at(at + 20) as usize;
    let names = u32_at(at + 24) as usize;
    let (funcs_at, names_at, ords_at) = (
        loaded.offset_of(u32_at(at + 28)).unwrap(),
        loaded.offset_of(u32_at(at + 32)).unwrap(),
        loaded.offset_of(u32_at(at + 36)).unwrap(),
    );
    let mut named = Vec::new();
    for i in 0..names {
        let name = string(u32_at(names_at + 4 * i));
        let ordinal =
            u16::from_le_bytes(bytes[ords_at + 2 * i..ords_at + 2 * i + 2].try_into().unwrap());
        let slot = u32_at(funcs_at + 4 * usize::from(ordinal));
        named.push((name, ordinal + 1, slot));
    }
    (
        characteristics,
        loaded.entry_rva,
        ordinal_base,
        functions as u32,
        names as u32,
        string(name_rva),
        named,
    )
}

#[test]
fn a_dll_link_hands_its_names_to_the_loader() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "dlle") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    // A module definition file with the image's name, a pinned ordinal, a
    // gap, and an exported variable -- the grammar the compiler's own file
    // uses plus the corners it leaves out. The `NAME` line is what names the
    // image in the table; `lld-link` was measured to let a `LIBRARY` line's
    // name go nowhere.
    let def = work.dir.join("t.def");
    std::fs::write(
        &def,
        "LIBRARY other.dll\nNAME t.dll\nEXPORTS\n    answer @1\n    datum @3 DATA ; nothing at 2\n",
    )
    .expect("the .def file");
    let answer = work.object("answer");
    let options = [format!("/DEF:{}", def.display()), "/DLL".into()];

    // Our image: the shape the loader reads, with the import library the
    // same link writes for its consumers (段階 FIELD-1B).
    let ours = work.dir.join("ours_t.dll");
    let ours_lib = work.dir.join("ours_t.lib");
    let mut our_options: Vec<String> = options.to_vec();
    our_options.push(format!("/IMPLIB:{}", ours_lib.display()));
    let extra: Vec<&str> = our_options.iter().map(String::as_str).collect();
    let answer = answer.as_path();
    link_ours(&ours, &extra, &[answer]);
    let (characteristics, entry, base, functions, names, dll_name, named) = export_view(&ours);
    assert_ne!(characteristics & 0x2000, 0, "the file header does not say DLL");
    assert_ne!(characteristics & 0x0002, 0, "the executable bit went away");
    assert_eq!(entry, 0, "a library nobody gave a startup enters at zero");
    assert_eq!(base, 1, "the ordinal base");
    assert_eq!(functions, 3, "the table spans to the highest pinned ordinal");
    assert_eq!(names, 2, "two names are listed");
    assert_eq!(dll_name, "t.dll", "the LIBRARY line names the image");
    assert_eq!(
        named.iter().map(|(name, ordinal, _)| (name.as_str(), *ordinal)).collect::<Vec<_>>(),
        vec![("answer", 1), ("datum", 3)],
        "the names table is not sorted or not numbered as the .def pinned"
    );
    assert!(named.iter().all(|(_, _, slot)| *slot != 0), "a named export points at nothing");

    // `lld-link` reads the same file into the same table. Its link carries
    // one more object on purpose: the reference linker insists that its
    // default entry `_DllMainCRTStartup` is defined by something, while this
    // linker lets a library without a startup through -- so the comparison
    // is of the table's shape, not of the entry number (段階 FIELD-1A).
    let reference = work.dir.join("lld_t.dll");
    let reference_lib = work.dir.join("lld_t.lib");
    let mut their_options: Vec<String> = options.to_vec();
    their_options.push(format!("/IMPLIB:{}", reference_lib.display()));
    let their_extra: Vec<&str> = their_options.iter().map(String::as_str).collect();
    let startup = work.object("startup");
    let theirs = link_reference(&tools, &reference, &their_extra, &[answer, startup.as_path()]);
    if theirs {
        let (their_chars, _, their_base, their_functions, their_names, their_dll, their_named) =
            export_view(&reference);
        assert_eq!(their_chars & 0x2000, characteristics & 0x2000, "the DLL bit");
        assert_eq!(their_base, base, "the ordinal base");
        assert_eq!(their_functions, functions, "the table span");
        assert_eq!(their_names, names, "the name count");
        // The one place the two diverge on purpose: `lld-link` names the
        // image after its output file even when the `.def` says `NAME`
        // (measured, 段階 FIELD-1A), while this linker honours `NAME` the way
        // `link.exe` documents it. The loader finds the library by its file
        // name either way; the run below proves it.
        assert_eq!(their_dll, "lld_t.dll", "lld named the image something else");
        assert_eq!(
            their_named
                .iter()
                .map(|(name, ordinal, _)| (name.as_str(), *ordinal))
                .collect::<Vec<_>>(),
            named.iter().map(|(name, ordinal, _)| (name.as_str(), *ordinal)).collect::<Vec<_>>(),
            "the named exports differ from the reference"
        );
        // And the library our link wrote for the same names and ordinals is
        // the one `lld-link` wrote, byte for byte: members, both indexes and
        // every header field agree (段階 FIELD-1B).
        assert_eq!(
            std::fs::read(&ours_lib).expect("the library we wrote"),
            std::fs::read(&reference_lib).expect("the reference library"),
            "our import library is not the reference's bytes"
        );
    }

    // The library answers a consumer. A program that knows the names only
    // through the library -- the function by its name, the variable through
    // its `__imp_` address -- links with the reference linker and with this
    // one; each binds against the DLL when it runs, and exits 42 if the
    // call returned and the variable read 7 (段階 FIELD-1B).
    let consumer = work.object("consumer");
    let consumer_options = ["/SUBSYSTEM:CONSOLE", "/ENTRY:start", "/NODEFAULTLIB"];
    let consumer_input = consumer.as_path();
    let lib = ours_lib.as_path();
    let consumer_lld = work.dir.join("con-lld.exe");
    let built_by_lld =
        link_reference(&tools, &consumer_lld, &consumer_options, &[lib, consumer_input]);
    let consumer_ours = work.dir.join("con-ours.exe");
    link_ours(&consumer_ours, &consumer_options, &[lib, consumer_input]);
    let mut consumers = vec![("ours", consumer_ours)];
    if built_by_lld {
        consumers.push(("lld", consumer_lld));
    }
    for (label, exe) in consumers {
        let dir = work.dir.join(format!("run-consumer-{label}"));
        std::fs::create_dir_all(&dir).expect("the consumer run directory");
        std::fs::copy(&exe, dir.join("consumer.exe")).expect("the consumer program");
        std::fs::copy(&ours, dir.join("t.dll")).expect("the DLL the library names");
        assert_eq!(run_image(&dir.join("consumer.exe")), Some(42), "the {label} consumer");
    }

    // The `IMPORTS` section of a `.def` file resolves nothing on today's
    // platforms: measured, `lld-link` refuses the keyword as an unknown
    // directive and `link.exe` warns LNK4017 for the keyword line and every
    // entry -- x64 and x86 alike -- and carries on linking. This linker
    // follows `link.exe`: one warning per line, the grammar unread, and the
    // names still have to come from somewhere else -- asked through
    // `IMPORTS` alone they end up reported undefined, as they do there
    // (段階 FIELD-1C).
    let imports_def = work.dir.join("t_imports.def");
    std::fs::write(
        &imports_def,
        "NAME t.dll\nEXPORTS\n    answer @1\n    datum @3 DATA\nIMPORTS\n    other = z.dll.other\n",
    )
    .expect("a definition file with an import list");
    let warned = work.dir.join("warns_t.dll");
    let text =
        link_ours_text(&warned, &[&format!("/DEF:{}", imports_def.display()), "/DLL"], &[answer]);
    assert!(
        text.contains("IMPORTS statement is not supported")
            && text.contains("other statement is not supported"),
        "the import lines were not warned about one by one: {text}"
    );
    let (_, _, _, functions, names, _, _) = export_view(&warned);
    assert_eq!((functions, names), (3, 2), "the warnings left the export table alone");

    let only_imports = work.dir.join("only_imports.def");
    std::fs::write(&only_imports, "IMPORTS\n    answer = t.dll.answer\n").expect("a def file");
    let unresolved = work.dir.join("unresolved.exe");
    let output = Command::new(env!("CARGO_BIN_EXE_mold-link"))
        .arg("/MACHINE:X64")
        .arg("/SUBSYSTEM:CONSOLE")
        .arg("/ENTRY:start")
        .arg("/NODEFAULTLIB")
        .arg(format!("/DEF:{}", only_imports.display()))
        .arg(format!("/OUT:{}", unresolved.display()))
        .arg(work.object("consumer"))
        .output()
        .expect("mold-link started");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_ne!(output.status.code(), Some(0), "an unresolvable import linked anyway");
    assert!(text.contains("undefined symbol"), "{text}");

    // The runtime proof, the way a proc-macro loader uses the table. The
    // program that does the loading is built by the reference linker -- what
    // is under test is the DLL, not the imports -- and it runs against each
    // DLL from a directory that holds nothing else of that name.
    let Some((msvc, _ucrt, um)) = crt_libs() else {
        eprintln!("skipped: no MSVC libraries found for the loader program");
        return;
    };
    let loader_exe = work.dir.join("loader.exe");
    let loader_obj = work.object("loader");
    let loader_libs = [um.join("kernel32.lib"), msvc.join("msvcrt.lib")];
    let loader_inputs: Vec<&Path> =
        vec![loader_obj.as_path(), loader_libs[0].as_path(), loader_libs[1].as_path()];
    let built = link_reference(
        &tools,
        &loader_exe,
        &["/SUBSYSTEM:CONSOLE", "/ENTRY:mainCRTStartup"],
        &loader_inputs,
    );
    if !built {
        return;
    }
    for (label, dll) in
        std::iter::once(("ours", &ours)).chain(theirs.then_some(("lld", &reference)))
    {
        let dir = work.dir.join(if label == "ours" { "runs-ours" } else { "runs-lld" });
        std::fs::create_dir_all(&dir).expect("the run directory");
        std::fs::copy(dll, dir.join("t.dll")).expect("the DLL beside the loader");
        let exe = dir.join("loader.exe");
        std::fs::copy(&loader_exe, &exe).expect("the loader program");
        assert_eq!(run_image(&exe), Some(0), "the {label} DLL did not answer its names");
    }
}
