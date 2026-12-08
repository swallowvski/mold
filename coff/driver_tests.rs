use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mold_common::perf::Timers;

use crate::cmdline::{Args, Command, IcfMode, parse_args, parse_merge, split_response};
use crate::coff::*;
use crate::directives::{DefaultLibraries, split_options, unquote, version_key};
use crate::exports::{
    ExportTarget, build_export_table, import_library_path, parse_def, parse_export_spec,
};
use crate::hash::FastMap;
use crate::input_files::Input;
use crate::layout::{check_pdata, layout, section_rank};
use crate::{reader, writer};

use super::argv_log_text;

#[test]
fn icf_refines_callers_of_distant_members_of_a_large_class() {
    // The first and last of twelve identical leaves share a canonical
    // key. A later round must fold their callers and retain all leaf folds.
    const LEAVES: usize = 12;
    const SECTIONS: usize = LEAVES + 2;
    fn u16_at(bytes: &mut [u8], at: usize, value: u16) {
        bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    fn u32_at(bytes: &mut [u8], at: usize, value: usize) {
        bytes[at..at + 4].copy_from_slice(&(value as u32).to_le_bytes());
    }
    let mut bytes = vec![0; 20 + 40 * SECTIONS];
    u16_at(&mut bytes, 0, IMAGE_FILE_MACHINE_AMD64);
    u16_at(&mut bytes, 2, SECTIONS as u16);
    for si in 0..SECTIONS {
        let header = 20 + 40 * si;
        bytes[header..header + 5].copy_from_slice(b".text");
        let body: &[u8] = if si < LEAVES { &[0xc3] } else { &[0xe8, 0, 0, 0, 0, 0xc3] };
        let raw = bytes.len();
        bytes.extend_from_slice(body);
        u32_at(&mut bytes, header + 16, body.len());
        u32_at(&mut bytes, header + 20, raw);
        u32_at(
            &mut bytes,
            header + 36,
            (IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ | IMAGE_SCN_LNK_COMDAT)
                as usize,
        );
        if si >= LEAVES {
            let reloc = bytes.len();
            bytes.resize(reloc + 10, 0);
            u32_at(&mut bytes, reloc, 1);
            let leaf = if si == LEAVES { 0 } else { LEAVES - 1 };
            u32_at(&mut bytes, reloc + 4, 3 * leaf + 2);
            u16_at(&mut bytes, reloc + 8, IMAGE_REL_AMD64_REL32);
            u32_at(&mut bytes, header + 24, reloc);
            u16_at(&mut bytes, header + 32, 1);
        }
    }
    let symbols = bytes.len();
    u32_at(&mut bytes, 8, symbols);
    u32_at(&mut bytes, 12, 3 * SECTIONS);
    bytes.resize(symbols + 18 * 3 * SECTIONS, 0);
    for si in 0..SECTIONS {
        let symbol = symbols + 18 * 3 * si;
        bytes[symbol..symbol + 5].copy_from_slice(b".text");
        u16_at(&mut bytes, symbol + 12, (si + 1) as u16);
        bytes[symbol + 16] = IMAGE_SYM_CLASS_STATIC;
        bytes[symbol + 17] = 1;
        u32_at(&mut bytes, symbol + 18, if si < LEAVES { 1 } else { 6 });
        bytes[symbol + 18 + 14] = IMAGE_COMDAT_SELECT_ANY;
        let external = symbol + 36;
        let name = format!("f{si:02}");
        bytes[external..external + name.len()].copy_from_slice(name.as_bytes());
        u16_at(&mut bytes, external + 12, (si + 1) as u16);
        bytes[external + 16] = IMAGE_SYM_CLASS_EXTERNAL;
    }
    bytes.extend_from_slice(&4u32.to_le_bytes());
    let inputs = vec![Input {
        name: "large-class.obj".into(),
        object: Arc::new(reader::parse("large-class.obj", &bytes).unwrap()),
        cached: None,
    }];
    let link = layout(
        inputs,
        &[],
        false,
        IcfMode::All,
        false,
        &[],
        &HashMap::default(),
        &[],
        &Timers::disabled(),
    );
    let expected: FastMap<_, _> =
        (1..LEAVES).map(|si| ((0, si), (0, 0))).chain([((0, LEAVES + 1), (0, LEAVES))]).collect();
    assert_eq!(link.folded_sections, expected);
}

fn parse(args: &[&str]) -> Result<Command, String> {
    parse_args(args.iter().map(OsString::from))
}

/// The options a link would run with, or a panic saying what came back
/// instead - a message where a link was asked for is a bug.
#[test]
fn chromium_flags_parse_under_wx() {
    let a = link_args(&[
        "/WX",
        "/TIMESTAMP:1793509200",
        "/CETCOMPAT",
        "/DYNAMICBASE:NO",
        "/DYNAMICBASE",
        "/PROFILE",
        "/OPT:ICF",
        "/OPT:REF,NOLLDTAILMERGE",
        "/DEBUG:GHASH",
        "/PDBPAGESIZE:8192",
        r"/PDBSOURCEPATH:o:\fake\prefix",
        "/MANIFESTUAC:no",
        "/IGNORE:4199",
        "/DELAYLOAD:esent.dll",
        "/LLDIGNOREENV",
        "/PREFETCH-INPUTS",
        "--color-diagnostics",
        "/CALL-GRAPH-PROFILE-SORT:no",
        "a.obj",
    ]);
    assert!(a.wx && a.dynamic_base && a.cet_compat);
    assert_eq!(a.timestamp, 1793509200);
    assert_eq!(a.pdb_page_size, 8192);
    assert_eq!(a.opt_ref, Some(true));
    assert_eq!(a.opt_icf, Some(IcfMode::All));
    assert!(!a.incremental && !a.is_fixed);
    assert_eq!(a.delay_loads, ["esent.dll"]);
    let profile = link_args(&["/FIXED", "/INCREMENTAL", "/PROFILE", "a.obj"]);
    assert_eq!(profile.opt_icf, Some(IcfMode::None));
    assert!(!profile.incremental && !profile.is_fixed);
    for text in ["/TIMESTAMP:0x6AE6C750", "/TIMESTAMP:0X6AE6C750"] {
        assert_eq!(link_args(&[text, "a.obj"]).timestamp, 0x6AE6C750);
    }
    let disabled = link_args(&["/DYNAMICBASE:no", "/CETCOMPAT:no", "a.obj"]);
    assert!(!disabled.dynamic_base && !disabled.cet_compat);
}

#[test]
fn chromium_flags_reject_invalid_values() {
    for option in [
        "/TIMESTAMP:abc",
        "/TIMESTAMP:4294967296",
        "/PDBPAGESIZE:1234",
        "/DYNAMICBASE:MAYBE",
        "/CETCOMPAT:MAYBE",
        "/CALL-GRAPH-PROFILE-SORT:MAYBE",
        "/PROFILE:YES",
    ] {
        assert!(parse(&[option, "a.obj"]).is_err(), "accepted {option}");
    }
}
fn link_args(args: &[&str]) -> Args {
    match parse(args) {
        Ok(Command::Link(args)) => *args,
        Ok(Command::Report(text)) => panic!("asked to link, got a message: {text}"),
        Err(err) => panic!("{err}"),
    }
}

#[test]
fn icf_options_select_mode_and_last_word_wins() {
    for (option, expected) in [
        ("/OPT:ICF", IcfMode::All),
        ("/opt:icf=2", IcfMode::All),
        ("/OPT:ICF=0", IcfMode::All),
        ("/opt:safeicf", IcfMode::Safe),
        ("/opt:noicf", IcfMode::None),
        ("/OPT:ICF,SAFEICF", IcfMode::Safe),
        ("/OPT:SAFEICF,ICF", IcfMode::All),
        ("/OPT:SAFEICF,NOICF", IcfMode::None),
        ("/OPT:NOICF,ICF=2", IcfMode::All),
    ] {
        assert_eq!(link_args(&[option, "input.obj"]).opt_icf, Some(expected), "{option}");
    }
    assert_eq!(link_args(&["/OPT:ICF", "/OPT:SAFEICF", "input.obj"]).opt_icf, Some(IcfMode::Safe));
}

fn message(args: &[&str]) -> String {
    match parse(args) {
        Ok(Command::Report(text)) => text,
        Ok(Command::Link(_)) => panic!("asked for a message, got a link"),
        Err(err) => panic!("{err}"),
    }
}

const FULL: &[&str] = &[
    "/MACHINE:X64",
    "/SUBSYSTEM:CONSOLE",
    "/ENTRY:answer",
    "/NODEFAULTLIB",
    "/FIXED",
    "/OUT:a.exe",
    "a.obj",
    "b.obj",
];

#[test]
fn stage1_options_are_read() {
    let a = link_args(FULL);
    assert_eq!(a.output, PathBuf::from("a.exe"));
    assert_eq!(a.entry.as_deref(), Some("answer"));
    assert_eq!(a.subsystem, IMAGE_SUBSYSTEM_WINDOWS_CUI);
    assert!(a.is_fixed);
    assert_eq!(a.inputs, [PathBuf::from("a.obj"), PathBuf::from("b.obj")]);

    // `-` is accepted for `/`, as link.exe and lld-link both allow, and
    // the GUI subsystem is spelled WINDOWS.
    let a = link_args(&[
        "-ENTRY:x",
        "-MACHINE:x64",
        "-SUBSYSTEM:windows",
        "-FIXED",
        "-OUT:x.exe",
        "x.obj",
    ]);
    assert_eq!(a.entry.as_deref(), Some("x"));
    assert_eq!(a.subsystem, IMAGE_SUBSYSTEM_WINDOWS_GUI);
}

#[test]
fn libraries_can_be_asked_for_without_being_inputs() {
    let a = link_args(&[
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:answer",
        "/FIXED",
        "/DEFAULTLIB:libcmt",
        "/DEFAULTLIB:\"oldnames.lib\"",
        "/LIBPATH:C:\\Kits\\Lib\\um\\x64",
        "/LIBPATH:C:\\VC\\lib\\x64",
        "/OUT:a.exe",
        "a.obj",
    ]);
    // The quotes are part of the option's spelling, not of the name.
    assert_eq!(a.default_libs, ["libcmt", "oldnames.lib"]);
    assert_eq!(
        a.library_paths,
        [PathBuf::from("C:\\Kits\\Lib\\um\\x64"), PathBuf::from("C:\\VC\\lib\\x64")]
    );
    assert!(!a.no_default_libs);

    let a = link_args(&[
        "/MACHINE:X64",
        "/ENTRY:answer",
        "/FIXED",
        "/NODEFAULTLIB",
        "/OUT:a.exe",
        "a.obj",
    ]);
    assert!(a.no_default_libs);

    // `/DEFAULTLIB` without a name is a mistake, not an empty search.
    assert!(parse(&["/DEFAULTLIB", "/OUT:a.exe", "a.obj"]).is_err());
}

#[test]
fn linker_directives_are_split_the_way_the_format_writes_them() {
    // A `.drectve` section is one string holding several options, with a
    // quoted name kept together even when it has a space in it.
    assert_eq!(
        split_options(r#"/DEFAULTLIB:"my libcmt.lib" /NODEFAULTLIB /EXPORT:foo"#),
        [r#"/DEFAULTLIB:"my libcmt.lib""#, "/NODEFAULTLIB", "/EXPORT:foo"]
    );
    assert_eq!(unquote(r#""libcmt.lib""#), "libcmt.lib");
    assert_eq!(unquote("libcmt.lib"), "libcmt.lib");

    // A name asked for twice is opened once, whatever the case of the
    // spelling, so a library that hints at itself cannot loop. The `.lib`
    // a directive spells out is not part of the name: `/DEFAULTLIB:libcmt`
    // and a CRT member's `libcmt.lib` are one library, and reading it
    // twice makes every symbol in it clash with itself.
    let args = link_args(&["/ENTRY:x", "/FIXED", "/OUT:x.exe", "x.obj"]);
    let mut defaults = DefaultLibraries::new(&args);
    defaults.ask("libcmt");
    defaults.ask("LIBCMT".to_ascii_lowercase().as_str());
    defaults.ask("libcmt.lib");
    defaults.ask("LIBCMT.LIB");
    assert_eq!(defaults.queue.len(), 1, "{:?}", defaults.queue);
    assert_eq!(defaults.queue.back().map(String::as_str), Some("libcmt"));

    // A library handed over as an input counts as asked for: a directive
    // naming the same library must not open the file a second time.
    defaults.mark_given(Path::new("C:/msvc/lib/oldnames.lib"));
    defaults.ask("oldnames");
    defaults.ask("oldnames.lib");
    assert_eq!(defaults.queue.len(), 1, "{:?}", defaults.queue);

    // `/NODEFAULTLIB` stops a hint from a file being taken, and an
    // option the directive does not understand is reported, not obeyed.
    fn asking(no_default_libs: bool, default_libs: &[&str]) -> Args {
        Args {
            output: PathBuf::from("x.exe"),
            output_said: true,
            incremental: false,
            force_duplicates: false,
            force_unresolved: false,
            entry: None,
            entry_given: false,
            subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
            subsystem_given: true,
            is_fixed: true,
            driver_uponly: false,
            driver_wdm: false,
            timestamp: 0,
            dynamic_base: true,
            cet_compat: false,
            delay_loads: Vec::new(),
            dll: false,
            implib: None,
            dll_name: None,
            exports: Vec::new(),
            nx_compat: true,
            guard: None,
            guard_longjmp: false,
            guard_ehcont: false,
            stack: None,
            heap: None,
            base: None,
            debug: false,
            map: None,
            pdb: None,
            pdb_alt_path: None,
            pdb_page_size: 4096,
            opt_ref: None,
            opt_icf: None,
            manifest: false,
            manifest_inputs: Vec::new(),
            wx: false,
            inputs: vec![PathBuf::from("x.obj")],
            default_libs: default_libs.iter().map(|s| (*s).to_owned()).collect(),
            aliases: Vec::new(),
            merge: Vec::new(),
            section_attributes: Vec::new(),
            disallow_libs: Vec::new(),
            include: Vec::new(),
            whole_archive: Vec::new(),
            whole_all: false,
            align: None,
            os_version: None,
            subsystem_version: None,
            library_paths: Vec::new(),
            no_default_libs,
        }
    }
    let directive = r#"/DEFAULTLIB:"from_object" /MANIFEST:EMBED"#;

    let mut defaults = DefaultLibraries::new(&asking(true, &["explicit.lib"]));
    assert_eq!(defaults.queue.len(), 1, "a command-line library was suppressed");
    defaults.note_options("x.obj", directive.as_bytes());
    assert_eq!(defaults.queue.len(), 1, "an object hint was honoured under /NODEFAULTLIB");

    let mut defaults = DefaultLibraries::new(&asking(false, &[]));
    defaults.note_options("x.obj", directive.as_bytes());
    assert_eq!(defaults.queue.back().map(String::as_str), Some("from_object"));

    // A name is looked for as given and with `.lib` added, in the current
    // directory first and then in each /LIBPATH:.
    let mut args = asking(false, &[]);
    args.library_paths = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR")).with_file_name("link")];
    let mut defaults = DefaultLibraries::new(&args);
    let found = defaults.locate("main.rs").expect("the crate's own file is in a /LIBPATH:");
    assert!(found.ends_with("main.rs"), "{found:?}");
    assert!(defaults.locate("no_such_library_anywhere").is_none());
}

#[test]
fn the_environment_and_the_named_paths_make_one_search() {
    let named = [PathBuf::from("C:\\Kits\\um\\x64"), PathBuf::from("C:\\VC\\lib\\x64")];
    // Nothing in the environment: only what was said.
    assert_eq!(DefaultLibraries::search_dirs(&named, None, &[]), named.to_vec());
    // `LIB` joins after them, and a directory written twice is searched
    // once -- where a name is found must not depend on how the same
    // directory was spelled twice. An empty entry adds nothing.
    let lib = std::ffi::OsString::from("C:\\VC\\lib\\x64;C:\\Kits\\ucrt\\x64;;");
    assert_eq!(
        DefaultLibraries::search_dirs(&named, Some(&lib), &[]),
        vec![
            PathBuf::from("C:\\Kits\\um\\x64"),
            PathBuf::from("C:\\VC\\lib\\x64"),
            PathBuf::from("C:\\Kits\\ucrt\\x64"),
        ]
    );
    assert_eq!(
        DefaultLibraries::search_dirs(&[], Some(std::ffi::OsStr::new("")), &[]),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn fixed_no_is_a_moveable_image() {
    // `/FIXED:NO` asks for an image the loader may move, which means the
    // link writes base relocations. Saying nothing keeps the base fixed,
    // and `/FIXED:YES` says so out loud.
    let a = link_args(&[
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:answer",
        "/NODEFAULTLIB",
        "/FIXED:NO",
        "/OUT:a.exe",
        "a.obj",
    ]);
    assert!(!a.is_fixed, "/FIXED:NO was taken as a fixed base");

    let a = link_args(&["/FIXED:YES", "/ENTRY:a", "/OUT:x.exe", "x.obj"]);
    assert!(a.is_fixed);
    let a = link_args(&["/ENTRY:a", "/OUT:x.exe", "x.obj"]);
    assert!(!a.is_fixed, "an unsaid choice fixed the base");
    let err = parse(&["/FIXED:MAYBE", "/ENTRY:a", "/OUT:x.exe", "x.obj"])
        .expect_err("an unset value was accepted");
    assert!(err.contains("YES or NO only"), "{err}");
}

#[test]
fn a_name_promised_for_another_is_kept_to_one_answer() {
    let a = link_args(&[
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:answer",
        "/FIXED",
        "/OUT:a.exe",
        "/ALTERNATENAME:wanted=real",
        "a.obj",
    ]);
    assert_eq!(a.aliases, [("wanted".to_owned(), "real".to_owned())]);

    let mut defaults = DefaultLibraries::new(&a);
    assert_eq!(defaults.aliases_for(b"wanted"), [b"real".as_slice()]);
    assert_eq!(defaults.aliases_for(b"nothing"), Vec::<&[u8]>::new());

    // A second promise for the same name does not move the first: which
    // file said it last cannot change the link.
    defaults.alias(b"wanted", b"other");
    assert_eq!(defaults.aliases_for(b"wanted"), [b"real".as_slice()]);

    // A chain is walked to its end, and a ring stops rather than spinning.
    defaults.alias(b"real", b"final");
    assert_eq!(defaults.aliases_for(b"wanted"), [b"real".as_slice(), b"final".as_slice()]);
    defaults.alias(b"loop1", b"loop2");
    defaults.alias(b"loop2", b"loop1");
    assert_eq!(defaults.aliases_for(b"loop1"), [b"loop2".as_slice()]);

    // An object's own directives carry the same promise, in the same
    // spelling `cl.exe` writes: lower case, and quoted where the name
    // needs it.
    defaults.note_options(
        "a.obj(.drectve)",
        r#"/DEFAULTLIB:"libcmt.lib" /alternatename:"from=directive""#.as_bytes(),
    );
    assert_eq!(defaults.aliases_for(b"from"), [b"directive".as_slice()]);

    // Malformed promises are named rather than guessed at.
    assert!(parse(&["/MACHINE:X64", "/ALTERNATENAME:nobody", "/OUT:a.exe", "a.obj"]).is_err());
    assert!(parse(&["/MACHINE:X64", "/ALTERNATENAME:=x", "/OUT:a.exe", "a.obj"]).is_err());
}

#[test]
fn what_stage1_cannot_do_is_named() {
    // Options that are still to come are refused by name. `/DEFAULTLIB:`
    // and `/LIBPATH:` left this list in stage 2, when libraries could be
    // searched for, `/EXPORT:` with it in 段階 FIELD-1A when exports
    // arrived, `/BASE:` when the option learned to move the image base
    // (COFF-TEST coff-options-base.sh), `/LTCG` when both references
    // were measured taking it as a no-op (COFF-TEST coff-options-ltcg.sh,
    // (a)), and `/WX`/`/MANIFEST` in 段階 WX-IMPL and MANIFEST-IMPL, when
    // a ripgrep build asked for them; what remains is what the linker
    // still cannot do.
    let err = parse(&["/UNSUPPORTED-OPTION", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"])
        .unwrap_err();
    assert!(err.contains("this option is not supported yet"), "{err}");
    assert!(err.contains("/UNSUPPORTED-OPTION"), "{err}");

    // `/WX` is answered now: parsed into the flag, with `YES`/`NO`
    // spelling and a refusal of anything else (`lld-link` measures the
    // same shapes, 段階 WX-IMPL).
    assert!(parse(&["/WX", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).is_ok());
    assert!(parse(&["/WX:NO", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).is_ok());
    assert!(parse(&["/WX:MAYBE", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).is_err());

    // `/INCREMENTAL:NO` asks for the plain link we already produce, and a
    // bare `/INCREMENTAL` is answered with a warning rather than a refusal:
    // `lld-link` accepts both and exits 0.
    for option in ["/INCREMENTAL:NO", "/INCREMENTAL", "/INCREMENTAL:YES"] {
        assert!(
            parse(&[option, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).is_ok(),
            "{option}: should be accepted"
        );
    }
    let err = parse(&["/INCREMENTAL:MAYBE", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"])
        .unwrap_err();
    assert!(err.contains("YES or NO only"), "{err}");

    // `/DEBUG:NONE` says there is none, so no PDB follows; the other
    // spellings ask for the debug information.
    for (option, wanted) in [("/DEBUG", true), ("/DEBUG:FULL", true), ("/DEBUG:NONE", false)] {
        let parsed = parse(&[option, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).unwrap();
        let Command::Link(args) = parsed else {
            panic!("{option}: expected a link, not a report");
        };
        assert_eq!(args.debug, wanted, "{option}");
    }

    let err = parse(&["@missing.rsp", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("could not be read"), "{err}");
    assert!(err.contains("@missing.rsp"), "{err}");

    let err = parse(&["/MACHINE:ARM64", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("only X64"), "{err}");

    // The stage-1 name refusal has grown as the references' table was
    // adopted (`COFF-TEST coff-subsystem-version.sh`): `POSIX`, `NATIVE`
    // and `EFI_APPLICATION` are now recorded, and what remains outside
    // the table -- `EFI_DRIVER` included, refused by both references --
    // is still refused by name.
    let err = parse(&["/SUBSYSTEM:EFI_DRIVER", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("EFI_APPLICATION are supported"), "{err}");

    let err = parse(&["/ENTRY:answer", "/FIXED", "/OUT:a.exe"]).unwrap_err();
    assert!(err.contains("no input files"), "{err}");

    let a = link_args(&["a.obj"]);
    assert_eq!(a.output, Path::new("a.exe"), "an unsaid `/OUT` names the first input");

    let a = link_args(&["/FIXED", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.entry.as_deref(), Some("mainCRTStartup"));
    let a = link_args(&["/SUBSYSTEM:WINDOWS", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.entry.as_deref(), Some("WinMainCRTStartup"));

    let a = link_args(&["/ENTRY:answer", "/OUT:a.exe", "a.obj"]);
    assert!(!a.is_fixed, "an unsaid choice was not the moveable default");

    let err = parse(&["/OUT", "/ENTRY:answer", "/FIXED", "a.obj"]).unwrap_err();
    assert!(err.contains("an argument is required"), "{err}");
}

#[test]
fn an_include_that_says_no_name_is_recorded_empty_for_the_link_to_refuse() {
    // A `/INCLUDE:` whose value went missing is not dropped and is not
    // a silent no-op: the parser records the empty name so the link
    // refuses it once inputs are open (`COFF-TEST undefined.sh`; the
    // refusal itself and the split spelling are checked in the e2e
    // `inclempty.rs`, which runs the linker). A quoted nothing is the
    // same nothing; a real name is kept verbatim.
    let a = link_args(&["/INCLUDE:", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.include, vec![String::new()], "a nameless `/INCLUDE:` was not recorded");
    let a = link_args(&["/INCLUDE:\"\"", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.include, vec![String::new()], "a quoted nothing was not recorded empty");
    let a = link_args(&["/INCLUDE:wanted", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.include, vec!["wanted".to_owned()]);
}

#[test]
fn whole_archive_directives_are_taken_in_the_shapes_the_references_take() {
    // The bare spelling says every library on the line, named spellings
    // accumulate and keep their order, a quoted name is one name, and a
    // colon that says no name is refused (`COFF-TEST whole-archive.sh`,
    // policy 8 following `link.exe`; `lld-link`'s no-op is disclosed).
    let a = link_args(&["/WHOLEARCHIVE", "/OUT:a.exe", "a.obj"]);
    assert!(a.whole_all, "the bare spelling did not say everything");
    assert!(a.whole_archive.is_empty(), "the bare spelling named a library");
    let a =
        link_args(&["/WHOLEARCHIVE:w1.lib", "/WHOLEARCHIVE:\"w 2.lib\"", "/OUT:a.exe", "a.obj"]);
    assert_eq!(
        a.whole_archive,
        vec!["w1.lib".to_owned(), "w 2.lib".to_owned()],
        "the named spellings were not kept in order"
    );
    assert!(!a.whole_all, "a named whole spelled itself bare");
    let err = parse(&["/WHOLEARCHIVE:", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("/WHOLEARCHIVE:"), "{err}");
    assert!(err.contains("an argument is required"), "{err}");
}

#[test]
fn align_directives_are_read_the_way_the_references_read_numbers() {
    // Hex and decimal set the section alignment, a pair keeps its first
    // half and drops the second, and a value that is not a number names
    // itself -- the power-of-two and section-request questions wait for
    // the placement, which the e2e runs (`COFF-TEST coff-options-align.sh`).
    let a = link_args(&["/ALIGN:0x2000", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.align, Some(0x2000), "hex was not read as hex");
    let a = link_args(&["/ALIGN:8192", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.align, Some(8192), "decimal was not read as decimal");
    let a = link_args(&["/ALIGN:0x2000,0x400", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.align, Some(0x2000), "the pair was not read by its first half");
    let err = parse(&["/ALIGN:abc", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("abc"), "the value was not named: {err}");
    assert!(err.contains("invalid number"), "{err}");
    let err = parse(&["/ALIGN:", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("/ALIGN:"), "{err}");
}

#[test]
fn the_driver_option_is_taken_bare_and_refused_with_a_subvalue() {
    // The bare spelling joins the silent accepts (its effect is not
    // promised because the references disagree); every sub-value is
    // refused naming the option and the sub-value (`COFF-TEST
    // coff-options-driver.sh`, conditions 1 and 3).
    for (shape, expect_uponly, expect_wdm) in [
        ("/DRIVER", false, false),
        ("/DRIVER:UPONLY", true, false),
        ("/DRIVER:uponly", true, false),
        ("-DRIVER:UPONLY", true, false),
        ("/DRIVER:WDM", false, true),
        ("/DRIVER:wdm", false, true),
        ("/DRIVER:UPONLY,WDM", true, true),
        ("/DRIVER:WDM,UPONLY", true, true),
        ("/DRIVER:uponly,wdm", true, true),
    ] {
        let a = link_args(&[shape, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
        assert_eq!(a.entry.as_deref(), Some("answer"), "{shape} was refused");
        assert_eq!(a.driver_uponly, expect_uponly, "{shape}: unexpected driver_uponly");
        assert_eq!(a.driver_wdm, expect_wdm, "{shape}: unexpected driver_wdm");
    }
    // Separate `/DRIVER:UPONLY` + `/DRIVER:WDM` and trailing bare `/DRIVER`
    // keep both bits set.
    let sep1 = link_args(&[
        "/DRIVER:UPONLY",
        "/DRIVER:WDM",
        "/DRIVER",
        "/ENTRY:answer",
        "/OUT:a.exe",
        "a.obj",
    ]);
    assert!(sep1.driver_uponly && sep1.driver_wdm);
    let sep2 =
        link_args(&["/DRIVER:WDM", "/DRIVER:UPONLY", "/ENTRY:answer", "/OUT:a.exe", "a.obj"]);
    assert!(sep2.driver_uponly && sep2.driver_wdm);
    for sub in ["NOFLOAT", "HAL", "NO", "WINDOWS", "WDM,NOFLOAT", "WDM,", "UPONLY,"] {
        let err = parse(&[&format!("/DRIVER:{sub}"), "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("DRIVER"), "the option was not named: {err}");
        assert!(err.contains(sub), "the sub-value was not named: {err}");
    }
    let err = parse(&["/DRIVER:", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("/DRIVER:"), "{err}");
}

#[test]
fn the_latest_option_vanishes_in_every_shape_but_the_empty_one() {
    // Bare, `:NO`, and `:YES` join the silent accepts the current
    // `link.exe` gives (with its warning, which we do not speak); the
    // colon that says nothing stays a refusal (`COFF-TEST
    // coff-options-latest.sh`, conditions 1 and 2).
    for shape in ["/LATEST", "/LATEST:NO", "/LATEST:YES", "/LATEST", "/LATEST"] {
        let a = link_args(&[shape, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
        assert_eq!(a.entry.as_deref(), Some("answer"), "{shape} was refused");
    }
    let err = parse(&["/LATEST:", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("/LATEST:"), "{err}");
}

#[test]
fn subsystem_version_requests_carry_the_declarations_the_references_write() {
    // `,maj.min` carries both pairs, `/OSVERSION:` the operating-system
    // one alone, and the pair 6.3 and above is refused by name instead
    // of written (`COFF-TEST coff-subsystem-version.sh`).
    let a =
        link_args(&["/SUBSYSTEM:CONSOLE,6.01", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.os_version, None, "the suffix became an explicit OS declaration");
    assert_eq!(a.operating_system_version(), (6, 1), "the suffix missed the os pair");
    assert_eq!(a.subsystem_version, Some((6, 1)), "the suffix missed the subsystem pair");
    let a = link_args(&["/OSVERSION:10.00", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.os_version, Some((10, 0)), "/OSVERSION missed its pair");
    assert_eq!(a.subsystem_version, None, "/OSVERSION moved the subsystem pair");
    let a = link_args(&[
        "/SUBSYSTEM:CONSOLE,6.00",
        "/OSVERSION:5.02",
        "/ENTRY:answer",
        "/FIXED",
        "/OUT:a.exe",
        "a.obj",
    ]);
    assert_eq!(a.os_version, Some((5, 2)), "the two options overwrote one another");
    assert_eq!(a.subsystem_version, Some((6, 0)), "the two options overwrote one another");
    assert_eq!(a.operating_system_version(), (5, 2));
    assert_eq!(a.subsystem_version(), (6, 0));
    for (os, subsystem, want_os, want_subsystem) in [
        ("/OSVERSION:5.02", "/SUBSYSTEM:CONSOLE,6.00", (5, 2), (6, 0)),
        ("/OSVERSION:10.00", "/SUBSYSTEM:CONSOLE,6.01", (10, 0), (6, 1)),
    ] {
        let a = link_args(&[os, subsystem, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
        assert_eq!(a.os_version, Some(want_os), "the subsystem overwrote {os}");
        assert_eq!(a.operating_system_version(), want_os);
        assert_eq!(a.subsystem_version(), want_subsystem);
    }
    let err = parse(&["/SUBSYSTEM:CONSOLE,6.3", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("6.3"), "the value was not named: {err}");
    let err = parse(&["/SUBSYSTEM:CONSOLE,", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("/SUBSYSTEM:CONSOLE,"), "{err}");
    let err = parse(&["/OSVERSION:abc", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("abc"), "{err}");
    let a = link_args(&["/SUBSYSTEM:POSIX", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.subsystem, IMAGE_SUBSYSTEM_POSIX_CUI);
    let a = link_args(&["/SUBSYSTEM:console,6", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
    assert_eq!(a.operating_system_version(), (6, 0), "the lowercase name lost its version");
}

#[test]
fn whole_program_code_generation_is_taken_as_the_references_take_it() {
    // `lld-link` takes every `/LTCG` shape in silence and links the
    // plain image (`COFF-TEST coff-options-ltcg.sh`, (a)); the build
    // configurations that reach for it must not stop at the parser.
    // The e2e `ltcg.rs` compares the image fields with the reference.
    // The PGO derivatives part the references (`lld-link` takes them,
    // `link.exe` refuses) -- the lld side is kept, as the report allows.
    for option in ["/LTCG", "/LTCG:OFF", "/LTCG:ON", "/LTCG:NOINSTRUMENT", "/LTCG:PGINSTRUMENT"] {
        assert!(
            parse(&[option, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).is_ok(),
            "{option}: should be accepted as a no-op"
        );
    }
}

#[test]
fn force_takes_the_words_both_references_take() {
    for (options, duplicates, unresolved) in [
        (vec!["/FORCE"], true, true),
        (vec!["/FORCE:MULTIPLE"], true, false),
        (vec!["/FORCE:UNRESOLVED"], false, true),
        (vec!["/FORCE:unresolved"], false, true),
        (vec!["/FORCE:MULTIPLE", "/FORCE:UNRESOLVED"], true, true),
    ] {
        let mut line = options.clone();
        line.extend(["/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
        let args = link_args(&line);
        assert_eq!(args.force_duplicates, duplicates, "{options:?}");
        assert_eq!(args.force_unresolved, unresolved, "{options:?}");
    }
    for option in ["/FORCE:MAYBE", "/FORCE:UNRESOLVEDDEF", "/FORCE:", "/FORCE:UNRESOLVED,MULTIPLE"]
    {
        let err = parse(&[option, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains(option), "{err}");
        assert!(err.contains("MULTIPLE or UNRESOLVED only"), "{err}");
    }
}

#[test]
fn an_incremental_request_warns_only_while_it_stands() {
    // The warning belongs to the request that stands when the command
    // line ends: `/INCREMENTAL` followed by `/INCREMENTAL:NO` is silent
    // on both references (`COFF-TEST coff-options-ltcg.sh`, (b)), and
    // the reversed order warns because the last word asked for it.
    let asked = |options: &[&str]| link_args(options).incremental;
    let tail = ["/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"];
    let mut line = vec!["/INCREMENTAL"];
    line.extend(tail);
    assert!(asked(&line), "a standing request must be remembered");
    let mut line = vec!["/INCREMENTAL:NO", "/INCREMENTAL"];
    line.extend(tail);
    assert!(asked(&line), "the later bare request stands");
    let mut line = vec!["/INCREMENTAL", "/INCREMENTAL:NO"];
    line.extend(tail);
    assert!(!asked(&line), "a later NO cancelled the request");
    assert!(!asked(&tail), "an unsaid request says nothing");
}

#[test]
fn an_unsaid_output_is_named_after_the_first_input_like_the_references() {
    // Measured on `lld-link` line by line (`COFF-TEST
    // option-without-argument.sh`): an absolute and a relative input
    // both answer their file name, a library leads the naming exactly as
    // an object does, inner dots survive (`a.b.obj` → `a.b.exe`), a
    // `/DLL` ends `.dll` and every other link `.exe`, and the name is
    // taken as written -- into the directory the linker runs from.
    // Writing `/OUT:` and giving no name stays the mistake `link.exe`
    // calls it (`LNK1146`; `lld-link` falls back to the default here --
    // the references disagree, so the refusal stands), and no input at
    // all is still the first thing named.
    let asked = |options: &[&str]| link_args(options).output;
    assert_eq!(asked(&["C:\\build\\caller.obj"]), Path::new("caller.exe"));
    assert_eq!(asked(&["sub\\caller.obj", "first.obj"]), Path::new("caller.exe"));
    assert_eq!(asked(&["app.lib", "caller.obj"]), Path::new("app.exe"));
    assert_eq!(asked(&["a.b.obj"]), Path::new("a.b.exe"));
    assert_eq!(asked(&["caller"]), Path::new("caller.exe"), "an input with no extension");
    assert_eq!(asked(&["/DLL", "t.obj"]), Path::new("t.dll"), "a DLL answers `.dll`");
    assert_eq!(asked(&["/DLL", "a.lib", "t.obj"]), Path::new("a.dll"));
    // The unsaid-empty spelling is refused whichever side of the inputs
    // it was written on.
    let err = parse(&["/OUT:", "a.obj"]).unwrap_err();
    assert!(err.contains("/OUT:<file> is required"), "{err}");
    let err = parse(&["a.obj", "/OUT:"]).unwrap_err();
    assert!(err.contains("/OUT:<file> is required"), "{err}");
    // And an empty command line names the missing inputs first, with or
    // without the unsaid output (`lld-link` says `no input files` for
    // both).
    let err = parse(&["/ENTRY:answer", "/FIXED"]).unwrap_err();
    assert!(err.contains("no input files"), "{err}");
    let err = parse(&["/ENTRY:answer", "/FIXED", "/OUT:"]).unwrap_err();
    assert!(err.contains("no input files"), "{err}");
}

#[test]
fn asked_stack_and_heap_sizes_keep_the_reference_pair_rule() {
    // COFF-TEST coff-headers.sh, measured line by line against `lld-link`:
    // every mention sets both fields of the pair, an unsaid or
    // trailing-comma commit falls back to the default page, and the
    // numbers are stored whole.
    fn asked(options: &[&str]) -> Args {
        let mut args: Vec<String> = vec!["/OUT:a.exe".to_owned(), "a.obj".to_owned()];
        args.extend(options.iter().map(|s| (*s).to_owned()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        link_args(&args)
    }
    // Unsaid is unsaid: the link keeps writing the defaults.
    let a = asked(&[]);
    assert_eq!((a.stack, a.heap), (None, None));
    // A lone reserve keeps the default commit page; the comma sets both.
    assert_eq!(asked(&["/STACK:2097152"]).stack, Some((2097152, DEFAULT_COMMIT)));
    let a = asked(&["/HEAP:2097152,65536"]);
    assert_eq!((a.stack, a.heap), (None, Some((2097152, 65536))));
    // The spellings the reference reads as numbers, stored whole: hex
    // either case, a leading zero as octal, zero and one unrounded, the
    // 64-bit maximum intact.
    for (text, want) in [
        ("0x200000", 2097152u64),
        ("0X200000", 2097152),
        ("010", 8),
        ("0x0", 0),
        ("0", 0),
        ("1", 1),
        ("4294967296", 4294967296),
        ("18446744073709551615", u64::MAX),
    ] {
        let a = asked(&[&format!("/STACK:{text}")]);
        assert_eq!(a.stack, Some((want, DEFAULT_COMMIT)), "{text}");
    }
    // The last mention wins and recomputes both fields: a lone reserve
    // resets an earlier commit, and so does a trailing comma.
    let a = asked(&["/STACK:2097152,65536", "/STACK:4194304"]);
    assert_eq!(a.stack, Some((4194304, DEFAULT_COMMIT)));
    let a = asked(&["/STACK:1,65536", "/STACK:2,"]);
    assert_eq!(a.stack, Some((2, DEFAULT_COMMIT)));
    // An explicit zero commit stays zero, `commit > reserve` is accepted,
    // and a lowercase option name is the same option.
    assert_eq!(asked(&["/STACK:2097152,0"]).stack, Some((2097152, 0)));
    let a = asked(&["/STACK:4096,65536", "/HEAP:1"]);
    assert_eq!((a.stack, a.heap), (Some((4096, 65536)), Some((1, DEFAULT_COMMIT))));
    assert_eq!(asked(&["/stack:2097152"]).stack, Some((2097152, DEFAULT_COMMIT)));
}

#[test]
fn a_stack_size_that_is_not_a_plain_number_refuses_the_link_naming_it() {
    // Measured on `lld-link`: a sign, a space, a radix mistake, trailing
    // junk, an empty value or a magnitude past 2^64-1 all fail with the
    // words `invalid number` and the offending text, naming the option.
    for option in [
        "/STACK:",
        "/STACK:abc",
        "/STACK:08",       // octal holds no eights
        "/STACK:0x",       // a radix lead with no digits
        "/STACK:2097152x", // trailing junk
        "/STACK:+1024",    // the reference takes no sign
        "/STACK:-1",
        "/STACK: 1024",                // and no space
        "/STACK:18446744073709551616", // past the 64-bit field
        "/HEAP:",
        "/HEAP:abc",
    ] {
        let err = parse(&[option, "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("invalid number"), "{option}: {err}");
        let name = option.split(':').next().unwrap();
        assert!(err.contains(name), "{option}: {err}");
    }
    // A third comma-separated value fails as part of the commit: the
    // reference reads `/STACK:1,2,3` as `invalid number: 2,3`.
    let err = parse(&["/STACK:1,2,3", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("invalid number: 2,3"), "{err}");
}

#[test]
fn an_asked_base_is_carried_and_an_unloadable_one_is_refused_by_name() {
    // COFF-TEST coff-options-base.sh, measured against `lld-link` with
    // the refusals on the `link.exe` side: hexadecimal and decimal read
    // (the same grammar as `/STACK:`), a size after a comma is accepted
    // and ignored, and a base no loader can start an image at fails
    // naming the value rather than being written.
    let asked = |option: &str| link_args(&[option, "/OUT:a.exe", "a.obj"]).base;
    for (option, want) in [
        ("/BASE:0x20000000", 0x2000_0000u64),
        ("/BASE:536870912", 0x2000_0000),
        ("/BASE:0x7FF00000000", 0x7FF_0000_0000),
        ("/BASE:0x280000000", 0x2_8000_0000),
        ("/BASE:0X20000000", 0x2000_0000),
        ("/BASE:0x20000000,0x100000", 0x2000_0000), // the size is ignored
        ("/BASE:0x10000", MIN_IMAGE_BASE),          // the granularity itself
        ("/base:0x20000000", 0x2000_0000),
    ] {
        assert_eq!(asked(option), Some(want), "{option}");
    }
    // Unsaid keeps standing at the conventional address.
    assert_eq!(link_args(&["/OUT:a.exe", "a.obj"]).base, None);
    for option in ["/BASE:abc", "/BASE:", "/BASE:-1", "/BASE:+1", "/BASE: 0x10000"] {
        let err = parse(&[option, "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("invalid number"), "{option}: {err}");
        assert!(err.contains("/BASE"), "{option}: {err}");
    }
    for option in [
        "/BASE:0",                  // nothing to start at
        "/BASE:0x1000",             // below the 64 KB granularity
        "/BASE:0x20000001",         // not on it either
        "/BASE:0xFFFFFFFFFFFFFFFF", // past the canonical user range
        "/BASE:0x800000000000",
    ] {
        let err = parse(&[option, "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("invalid base address"), "{option}: {err}");
        assert!(err.contains(&option["/BASE:".len()..]), "{option}: {err}");
    }
}

#[test]
fn a_refused_library_stays_refused_however_it_was_asked_for() {
    fn asking() -> Args {
        Args {
            output: PathBuf::from("x.exe"),
            output_said: true,
            incremental: false,
            force_duplicates: false,
            force_unresolved: false,
            entry: None,
            entry_given: false,
            subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
            subsystem_given: true,
            is_fixed: true,
            driver_uponly: false,
            driver_wdm: false,
            timestamp: 0,
            dynamic_base: true,
            cet_compat: false,
            delay_loads: Vec::new(),
            dll: false,
            implib: None,
            dll_name: None,
            exports: Vec::new(),
            inputs: vec![PathBuf::from("x.obj")],
            default_libs: Vec::new(),
            aliases: Vec::new(),
            merge: Vec::new(),
            section_attributes: Vec::new(),
            disallow_libs: Vec::new(),
            include: Vec::new(),
            whole_archive: Vec::new(),
            whole_all: false,
            align: None,
            os_version: None,
            subsystem_version: None,
            library_paths: Vec::new(),
            no_default_libs: false,
            nx_compat: true,
            guard: None,
            guard_longjmp: false,
            guard_ehcont: false,
            stack: None,
            heap: None,
            base: None,
            debug: false,
            map: None,
            pdb: None,
            pdb_alt_path: None,
            pdb_page_size: 4096,
            opt_ref: None,
            opt_icf: None,
            manifest: false,
            manifest_inputs: Vec::new(),
            wx: false,
        }
    }
    // The static CRT's directives say `/disallowlib:msvcrt.lib` and
    // `/defaultlib:libcmt.lib` in the same section; a DLL runtime and a
    // static one in one image is the mistake that line prevents, so the
    // refusal has to win whatever the order of asking is.
    let mut defaults = DefaultLibraries::new(&asking());
    defaults.disallow("msvcrt.lib");
    defaults.ask("msvcrt.lib");
    assert!(defaults.queue.is_empty(), "a refused library was queued anyway");

    // Asking first, refusing second, drops it from what is waiting.
    let mut defaults = DefaultLibraries::new(&asking());
    defaults.ask("msvcrt");
    defaults.disallow("msvcrt.lib");
    assert!(defaults.queue.is_empty(), "a refusal did not clear the queue");

    // A directive carries both, in the order the CRT wrote them.
    let mut defaults = DefaultLibraries::new(&asking());
    let directive = "/defaultlib:kernel32.lib /disallowlib:msvcrt.lib /merge:.rtc=.rdata";
    defaults.note_options("libcmt.lib(initializers.obj)", directive.as_bytes());
    assert_eq!(defaults.queue.back().map(String::as_str), Some("kernel32.lib"));
    assert!(!defaults.queue.iter().any(|name| name == "msvcrt.lib"));
    // The option name arrives in lower case from a directive and is still
    // understood; the merge is remembered for the layout to apply, after the
    // fold of `.xdata` into `.rdata` that `link.exe` and `lld-link` do on
    // their own, and the `.bss` fold into `.data` that the layout applies
    // last, whichever order it was asked in (段階4-B-xxxv).
    assert_eq!(
        defaults.merges,
        vec![
            (b".xdata".to_vec(), b".rdata".to_vec()),
            (b".bss".to_vec(), b".data".to_vec()),
            (b".tls".to_vec(), b".data".to_vec()),
            (b".rtc".to_vec(), b".rdata".to_vec()),
        ],
        "a directive's /merge: was not understood"
    );
}

#[test]
fn the_output_sections_follow_the_reference_order() {
    // `lld-link` builds .text, then .bss, .rdata, .data, .pdata, .idata,
    // .edata, .rsrc, and anything else after them (段階4-B-xxxv, from
    // `createSections` in LLVM's Writer.cpp). The names a Rust or C link
    // actually produces are in that order even when the inputs listed them
    // differently.
    for (name, rank) in
        [(".text", 0u8), (".bss", 1), (".rdata", 2), (".data", 3), (".pdata", 4), (".mydata", 8)]
    {
        assert_eq!(section_rank(name.as_bytes()), rank, "{name} ranks wrong");
    }
    assert!(section_rank(b".rdata") < section_rank(b".data"), "read-only data comes first");
    assert!(section_rank(b".text") < section_rank(b".bss"), "code comes first");
}

#[test]
fn an_exception_table_that_is_not_a_run_of_records_is_refused() {
    // The loader binary-searches `.pdata` in units of 12 bytes, so a table
    // that does not divide by 12 is refused with the words `lld-link` uses.
    let mut sections = vec![writer::OutputSection::new(b".pdata".to_vec(), 0x4000_0040)];
    sections[0].contents = vec![0u8; 8];
    assert_eq!(
        check_pdata(&sections).unwrap_err(),
        "unexpected .pdata size: 8 is not a multiple of 12"
    );
    sections[0].contents = vec![0u8; 24];
    assert!(check_pdata(&sections).is_ok(), "two records must be accepted");
    let text = vec![writer::OutputSection::new(b".text".to_vec(), 0x20)];
    assert!(check_pdata(&text).is_ok(), "a link without .pdata is fine");
}

#[test]
fn the_argument_log_keeps_each_argument_on_its_own_line() {
    let args = [std::ffi::OsString::from("/OUT:a b.exe"), std::ffi::OsString::from("one.obj")];
    let text = argv_log_text(&args);
    assert_eq!(text, "/OUT:a b.exe\none.obj\n\n", "the log lost an argument or a break");
    // Two arguments, plus the blank line that ends one call's record.
    assert_eq!(text.lines().count(), 3, "the record is not one line per argument");
}

#[test]
fn a_merge_needs_both_section_names() {
    assert_eq!(parse_merge(".data=.text"), Ok((".data".to_owned(), ".text".to_owned())));
    assert!(parse_merge(".data").is_err(), "a merge with no target was accepted");
    assert!(parse_merge("=.text").is_err(), "a merge with no source was accepted");
    // A quoted pair is how a directive writes a name with a space in it.
    assert_eq!(parse_merge("\".text$mn\"=.text"), Ok((".text$mn".to_owned(), ".text".to_owned())));
}

#[test]
fn a_forced_name_is_asked_once_however_it_was_promised() {
    fn asking(default_libs: &[&str]) -> Args {
        Args {
            output: PathBuf::from("x.exe"),
            output_said: true,
            incremental: false,
            force_duplicates: false,
            force_unresolved: false,
            entry: None,
            entry_given: false,
            subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
            subsystem_given: true,
            is_fixed: true,
            driver_uponly: false,
            driver_wdm: false,
            timestamp: 0,
            dynamic_base: true,
            cet_compat: false,
            delay_loads: Vec::new(),
            dll: false,
            implib: None,
            dll_name: None,
            exports: Vec::new(),
            inputs: vec![PathBuf::from("x.obj")],
            default_libs: default_libs.iter().map(|s| (*s).to_owned()).collect(),
            aliases: Vec::new(),
            merge: Vec::new(),
            section_attributes: Vec::new(),
            disallow_libs: Vec::new(),
            include: Vec::new(),
            whole_archive: Vec::new(),
            whole_all: false,
            align: None,
            os_version: None,
            subsystem_version: None,
            library_paths: Vec::new(),
            no_default_libs: false,
            nx_compat: true,
            guard: None,
            guard_longjmp: false,
            guard_ehcont: false,
            stack: None,
            heap: None,
            base: None,
            debug: false,
            map: None,
            pdb: None,
            pdb_alt_path: None,
            pdb_page_size: 4096,
            opt_ref: None,
            opt_icf: None,
            manifest: false,
            manifest_inputs: Vec::new(),
            wx: false,
        }
    }
    let mut args = asking(&[]);
    args.include.push("from_command".to_owned());
    let mut defaults = DefaultLibraries::new(&args);
    // The CRT writes it in a member's directives, and `/NODEFAULTLIB` is a
    // word about libraries, not about what the link asks for.
    let directive = "/include:_tls_used /defaultlib:libvcruntime.lib";
    defaults.note_options("libvcruntime.lib(threads.obj)", directive.as_bytes());
    assert_eq!(
        defaults.forces,
        vec![b"from_command".to_vec(), b"_tls_used".to_vec()],
        "a forced name was lost or reordered"
    );
    // The same name promised twice is asked for once: asking again would
    // take a second definition and call it a duplicate.
    defaults.force(b"_tls_used");
    assert_eq!(defaults.forces.len(), 2, "a forced name was recorded twice");
}

#[test]
fn a_response_file_becomes_the_arguments_it_holds() {
    let dir = std::env::temp_dir().join(format!("mold-link-rsp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temporary directory");
    let inner = dir.join("inner.rsp");
    // Whitespace, newlines, and a quoted name with a space in it: what a
    // build system writes when it hands the linker a long command line.
    std::fs::write(&inner, "/ENTRY:answer  /OUT:\"my out.exe\"\n  a.obj\tb.obj\n/FIXED")
        .expect("a response file");
    let outer = dir.join("outer.rsp");
    std::fs::write(&outer, format!("\u{feff}@{}\nextra.obj", inner.to_string_lossy()))
        .expect("a nested response file");

    let a = link_args(&[&format!("@{}", outer.to_string_lossy())]);
    assert_eq!(a.entry.as_deref(), Some("answer"));
    assert_eq!(a.output, PathBuf::from("my out.exe"));
    assert!(a.is_fixed);
    assert_eq!(
        a.inputs,
        [PathBuf::from("a.obj"), PathBuf::from("b.obj"), PathBuf::from("extra.obj")],
        "a response file's arguments came out of order"
    );

    // A file naming itself is refused rather than followed around.
    let looped = dir.join("loop.rsp");
    std::fs::write(&looped, format!("@{}", looped.to_string_lossy())).expect("a file");
    let err = parse(&[&format!("@{}", looped.to_string_lossy())]).unwrap_err();
    assert!(err.contains("too deeply"), "{err}");
}

#[test]
fn quotes_hold_a_name_with_spaces_together() {
    assert_eq!(
        split_response(" /OUT:\"a b.exe\" \t x.obj \n"),
        vec!["/OUT:a b.exe".to_owned(), "x.obj".to_owned()]
    );
    // An empty file, and a file of nothing but whitespace, add nothing.
    assert!(split_response("").is_empty());
    assert!(split_response("  \n\t ").is_empty());
    // A NUL never joins a name (`lld-link` measured, COFF-TEST
    // response-file-nul.sh): outside a quotation it divides like a
    // space -- so a trailing one falls away and a mid-word one leaves
    // the next fragment to fail by its own short name -- and inside one
    // it drops out of the word without ending it.
    assert_eq!(split_response("a.obj\u{0}"), vec!["a.obj".to_owned()]);
    assert_eq!(split_response("a.obj\u{0}\u{0}"), vec!["a.obj".to_owned()]);
    assert_eq!(split_response("a.obj\u{0}b.obj"), vec!["a.obj".to_owned(), "b.obj".to_owned()]);
    assert_eq!(
        split_response("a.obj\u{0}x b.obj"),
        vec!["a.obj".to_owned(), "x".to_owned(), "b.obj".to_owned()]
    );
    assert_eq!(split_response("\"a\u{0} b.obj\""), vec!["a b.obj".to_owned()]);
    assert_eq!(
        split_response("\"a.obj\u{0}\" \"b.obj\""),
        vec!["a.obj".to_owned(), "b.obj".to_owned()]
    );
    assert_eq!(
        split_response("/DEFAULTLIB:providers\u{0}junk"),
        vec!["/DEFAULTLIB:providers".to_owned(), "junk".to_owned()]
    );
    assert!(split_response("\u{0}").is_empty());
    assert!(split_response("\u{0} \u{0}").is_empty());
}

#[test]
fn backslashes_before_a_quotation_mark_follow_the_reference_linker() {
    // COFF-TEST response-file-quoting.sh. Measured line by line against
    // `lld-link`: 2n backslashes before a quotation mark keep n copies
    // and toggle the quoted run, 2n+1 keep n copies plus one literal
    // quotation mark and do not close the run. The line below is one
    // `/LIBPATH:` argument on its own, so the archive it mentions never
    // becomes an input file.
    assert_eq!(
        split_response("/LIBPATH:\"C:\\lib\\\" \"C:\\lib\\providers.lib\""),
        vec!["/LIBPATH:C:\\lib\" C:\\lib\\providers.lib".to_owned()]
    );
    // Two names, the first holding the quotation mark `lld-link` names.
    assert_eq!(
        split_response("\"C:\\a\\\"b.obj\" \"second.obj\""),
        vec!["C:\\a\"b.obj".to_owned(), "second.obj".to_owned()]
    );
    // Two backslashes before the quote: one kept, the run closes, the
    // space separates (lld reports the first name as `C:\a\`).
    assert_eq!(
        split_response("\"C:\\a\\\\\" b.obj"),
        vec!["C:\\a\\".to_owned(), "b.obj".to_owned()]
    );
    // Three: one backslash plus a literal quotation mark, run open.
    assert_eq!(
        split_response("\"C:\\a\\\\\\\"b.obj\" second.obj"),
        vec!["C:\\a\\\"b.obj".to_owned(), "second.obj".to_owned()]
    );
    // Outside any quotes an escaped quotation mark is literal there too.
    assert_eq!(split_response("C:\\dir\\\"second.obj\""), vec!["C:\\dir\"second.obj".to_owned()]);
    // A backslash before a letter keeps every copy: a path survives.
    assert_eq!(
        split_response("\"C:\\dir\\r\\second.obj\" C:\\dir\\f\\first.obj"),
        vec!["C:\\dir\\r\\second.obj".to_owned(), "C:\\dir\\f\\first.obj".to_owned()]
    );
    // Before a space it is literal while the space still separates.
    assert_eq!(split_response("a\\ b"), vec!["a\\".to_owned(), "b".to_owned()]);
}

#[test]
fn an_installed_toolchain_is_found_by_its_highest_version() {
    // A plain shell has no `LIB`, no `WindowsSdkDir` and no `VCINSTALLDIR`,
    // so the published layout has to be walked. This is that layout,
    // written in a temporary directory, with two of each version to check
    // the comparison is numeric: `14.16` is newer than `14.9`, and
    // `10.0.26100.0` newer than `10.0.9`.
    let root = std::env::temp_dir().join(format!("mold-link-install-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mut made = Vec::new();
    for dir in [
        "Windows Kits\\10\\Lib\\10.0.9\\um\\x64",
        "Windows Kits\\10\\Lib\\10.0.9\\ucrt\\x64",
        "Windows Kits\\10\\Lib\\10.0.26100.0\\um\\x64",
        "Windows Kits\\10\\Lib\\10.0.26100.0\\ucrt\\x64",
        "Microsoft Visual Studio\\18\\Community\\VC\\Tools\\MSVC\\14.9.0\\lib\\x64",
        "Microsoft Visual Studio\\18\\Community\\VC\\Tools\\MSVC\\14.16.27023\\lib\\x64",
        "Microsoft Visual Studio\\2022\\BuildTools\\VC\\Tools\\MSVC\\14.5.0\\lib\\x64",
    ] {
        let path = root.join(dir);
        std::fs::create_dir_all(&path).expect("a directory");
        made.push(path);
    }
    // Something that is not a version at all must not be chosen.
    std::fs::create_dir_all(root.join("Windows Kits\\10\\Lib\\latest\\um\\x64")).expect("a dir");

    let dirs = DefaultLibraries::installed_library_dirs(std::slice::from_ref(&root));
    let found: Vec<String> = dirs.iter().map(|p| p.display().to_string()).collect();
    assert!(
        found.iter().any(|p| p.contains("10.0.26100.0") && p.ends_with("ucrt\\x64")),
        "the newest SDK ucrt was not found: {found:?}"
    );
    assert!(
        found.iter().any(|p| p.contains("10.0.26100.0") && p.ends_with("um\\x64")),
        "the newest SDK um was not found: {found:?}"
    );
    assert!(
        !found.iter().any(|p| p.contains("latest")),
        "a non-version directory was chosen: {found:?}"
    );
    assert!(
        found.iter().any(|p| p.contains("14.16.27023")),
        "the newest toolchain was not found: {found:?}"
    );
    assert!(
        !found.iter().any(|p| p.contains("14.9.0") || p.contains("14.5.0")),
        "an older toolchain was chosen: {found:?}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_version_number_sorts_as_numbers() {
    assert!(version_key("14.16.27023") > version_key("14.9.0"));
    assert!(version_key("10.0.26100.0") > version_key("10.0.9"));
    assert_eq!(version_key("latest"), Vec::<u64>::new());
    assert_eq!(version_key("10.0.beta"), Vec::<u64>::new());
}

#[test]
fn an_installed_toolchain_is_skipped_when_lib_names_one() {
    // Measured against `lld-link`: setting `LIB` to a directory that holds
    // nothing makes it fail to find the CRT, so an environment that speaks
    // for itself wins and the installed locations stay out.
    let named = [PathBuf::from("C:\\Kits\\um\\x64")];
    let installed = [PathBuf::from("C:\\Program Files\\VC\\lib\\x64")];
    let lib = std::ffi::OsString::from("C:\\elsewhere");
    assert_eq!(
        DefaultLibraries::search_dirs(&named, Some(&lib), &installed),
        vec![PathBuf::from("C:\\Kits\\um\\x64"), PathBuf::from("C:\\elsewhere")]
    );
    assert_eq!(
        DefaultLibraries::search_dirs(&named, None, &installed),
        vec![PathBuf::from("C:\\Kits\\um\\x64"), PathBuf::from("C:\\Program Files\\VC\\lib\\x64")]
    );
}

#[test]
fn an_argument_file_written_in_utf16_still_reads() {
    // `rustc` hands the linker an argument file when the command line gets
    // long, and writes it in UTF-16 with a byte-order mark (measured: it
    // begins `ff fe`, one quoted argument per line). A hand-written `.rsp`
    // is plain text, so both have to read.
    let dir = std::env::temp_dir().join(format!("mold-link-utf16-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a temporary directory");
    let wide = dir.join("wide.rsp");
    let mut bytes = vec![0xff, 0xfe];
    for unit in "/ENTRY:answer\n/OUT:\"wide out.exe\"\na.obj".encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    std::fs::write(&wide, &bytes).expect("a UTF-16 response file");

    let a = link_args(&[&format!("@{}", wide.to_string_lossy())]);
    assert_eq!(a.entry.as_deref(), Some("answer"));
    assert_eq!(a.output, PathBuf::from("wide out.exe"));
    assert_eq!(a.inputs, [PathBuf::from("a.obj")]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn asked_politely_it_says_what_it_is_and_what_it_takes() {
    for arg in ["/HELP", "/?", "-h", "--help"] {
        let text = message(&[arg]);
        assert!(text.starts_with("mold-link "), "{arg}: {text}");
        assert!(text.contains("/OUT:<file>"), "{arg}: {text}");
        // The stage limits belong in the message: a user of link.exe
        // should learn what is missing here, not by trial and error.
        assert!(text.contains("Not implemented yet"), "{arg}: {text}");
    }
    for arg in ["/VERSION", "--version"] {
        assert!(message(&[arg]).starts_with("mold-link "), "{arg}");
    }
}

#[test]
fn export_directives_are_read_as_written() {
    // The plain form, the alias, the pinned ordinal, and the attributes
    // in the spellings the two directive paths carry.
    assert_eq!(parse_export_spec("answer", false).unwrap().external, b"answer");
    let spec = parse_export_spec("\"a name\"=other@7,DATA,NONAME", false).unwrap();
    assert_eq!(spec.external, b"a name");
    assert_eq!(spec.internal, b"other");
    assert_eq!(spec.ordinal, Some(7));
    assert!(spec.data && spec.noname);
    // An ordinal alone names nothing and reserves its slot.
    assert_eq!(parse_export_spec("@4,NONAME", false).unwrap().ordinal, Some(4));
    // The name the Rust compiler exports from a proc-macro DLL, quoted
    // inside a single directive token exactly as `.drectve` writes it.
    let rust =
        parse_export_spec("\"__rustc_proc_macro_decls_934a09394868e7b6__\",DATA", false).unwrap();
    assert_eq!(rust.external, b"__rustc_proc_macro_decls_934a09394868e7b6__");
    assert!(rust.data);
    // A refused attribute and a nameless ordinal-less head say what is
    // wrong rather than exporting something surprising.
    assert!(parse_export_spec("answer,SHINY", false).unwrap_err().contains("SHINY"));
    assert!(parse_export_spec("@x", false).unwrap_err().contains("ordinal"));
    // MSVC C++ decorated names contain `@` inside the symbol name itself and
    // must not be split as inline ordinals.
    let cpp = parse_export_spec("?mysql_client_binlog_statement@@YAXPEAVTHD@@@Z", true).unwrap();
    assert_eq!(cpp.external, b"?mysql_client_binlog_statement@@YAXPEAVTHD@@@Z");
    assert_eq!(cpp.ordinal, None);
    let cpp_ord = parse_export_spec("?foo@bar@@YAXXZ,@12,DATA", false).unwrap();
    assert_eq!(cpp_ord.external, b"?foo@bar@@YAXXZ");
    assert_eq!(cpp_ord.ordinal, Some(12));
    assert!(cpp_ord.data);
    let (_, def_cpp, _) =
        parse_def("t.def", "EXPORTS\n  ?foo@bar@@YAXXZ @5\n  ?baz@@YAXXZ DATA\n").unwrap();
    assert_eq!(def_cpp.len(), 2);
    assert_eq!(def_cpp[0].external, b"?foo@bar@@YAXXZ");
    assert_eq!(def_cpp[0].ordinal, Some(5));
    assert_eq!(def_cpp[1].external, b"?baz@@YAXXZ");
    assert!(def_cpp[1].data);
}

#[test]
fn the_library_takes_its_name_from_the_output_when_said_no_other_way() {
    // A said `/IMPLIB:` stands, a `/DLL` with exports and no said name
    // gets the output wearing `.lib` -- the name MSBuild and CMake read
    // back --, an executable answers for no library, and a DLL exporting
    // nothing leaves the default unused (`COFF-TEST coff-implib.sh` 2).
    let dll = link_args(&["/DLL", "/OUT:d.dll", "/EXPORT:answer", "a.obj"]);
    assert_eq!(
        import_library_path(&dll),
        Some(PathBuf::from("d.lib")),
        "the default name does not follow the output"
    );
    let said = link_args(&["/DLL", "/OUT:d.dll", "/EXPORT:answer", "/IMPLIB:e.lib", "a.obj"]);
    assert_eq!(import_library_path(&said), Some(PathBuf::from("e.lib")), "the said name moved");
    let exe = link_args(&["/OUT:p.exe", "/IMPLIB:e.lib", "a.obj"]);
    assert_eq!(import_library_path(&exe), None, "an executable was given a library");
    let quiet = link_args(&["/DLL", "/OUT:d.dll", "a.obj"]);
    assert_eq!(import_library_path(&quiet), None, "a DLL exporting nothing got a default");
}

#[test]
fn a_comma_ordinal_pins_the_number_and_the_bad_ones_name_it() {
    // `,@3` is the form the specification writes and `lld-link` reads
    // (`COFF-TEST coff-exportspec.sh` item 1). Numbers outside the
    // table's range are refused as ordinal errors -- not as unknown
    // attributes -- and a NONAME without a number to answer with is
    // refused by the keyword (items 2 and 7).
    let spec = parse_export_spec("answer,@3", false).unwrap();
    assert_eq!((spec.external.as_slice(), spec.ordinal), (&b"answer"[..], Some(3)));
    let spec = parse_export_spec("take=answer,@2,NONAME", false).unwrap();
    assert_eq!(spec.ordinal, Some(2));
    assert!(spec.noname);
    // An inline number was said closer to the name and keeps its place.
    assert_eq!(parse_export_spec("answer@1,@2", false).unwrap().ordinal, Some(1));
    for (text, number) in [("answer,@0", "0"), ("answer,@65536", "65536")] {
        let err = parse_export_spec(text, false).unwrap_err();
        assert!(err.contains("ordinal") && err.contains(number), "{err}");
        assert!(!err.contains("attribute"), "the number is the reason, not an attribute: {err}");
    }
    let err = parse_export_spec("answer,NONAME", false).unwrap_err();
    assert!(err.contains("NONAME") && err.contains("ordinal"), "{err}");
}

#[test]
fn module_definition_files_are_read_by_section() {
    // The two-line file the Rust compiler writes: it says no DLL name
    // and lists no names, so the output's name stands and the directives
    // carry the exports.
    let (name, exports, warnings) = parse_def("t.def", "LIBRARY\nEXPORTS\n").unwrap();
    assert!(name.is_none());
    assert!(exports.is_empty());
    assert!(warnings.is_empty());
    // A fuller file: names, an alias, pinned ordinals, attributes,
    // comments, and a section keyword that closes the list. A `LIBRARY`
    // line's name goes nowhere (measured on `lld-link`); only `NAME`
    // names the image.
    let (name, exports, warnings) = parse_def(
        "t.def",
        concat!(
            "; a comment line\n",
            "LIBRARY other.dll\n",
            "NAME thing.dll\n",
            "EXPORTS\n",
            "  answer @1 NONAME   ; the ordinal answers, the name does not\n",
            "  shown = hidden @3 FUNCTION\n",
            "DATA\n",
        ),
    )
    .unwrap();
    assert_eq!(name.as_deref(), Some("thing.dll"));
    assert_eq!(exports.len(), 2, "the DATA section closed the export list");
    assert!(exports[0].noname && exports[0].ordinal == Some(1));
    assert_eq!(exports[1].external, b"shown");
    assert_eq!(exports[1].internal, b"hidden");
    assert_eq!(exports[1].ordinal, Some(3));
    assert!(exports.iter().all(|spec| spec.from_def));
    assert!(warnings.is_empty());
}

#[test]
fn import_statements_are_warned_line_by_line_and_ignored() {
    // Measured: `lld-link` refuses the `IMPORTS` keyword outright and
    // `link.exe` warns LNK4017 for the keyword line and every entry, on
    // x64 and x86 alike -- nothing resolves these lines, so the link
    // continues and a name only they asked for stays unresolved. This
    // linker follows `link.exe`: one warning per line, and the grammar
    // is never read (段階 FIELD-1C).
    let (name, exports, warnings) = parse_def(
        "t.def",
        concat!(
            "NAME thing.dll\n",
            "IMPORTS\n",
            "    answer = a.dll.answer\n",
            "    a.dll.other\n",
            "    answer = a.dll.answer@1\n",
            "EXPORTS\n",
            "    answer @1\n",
        ),
    )
    .expect("a definition file with an import list still reads");
    assert_eq!(name.as_deref(), Some("thing.dll"));
    assert_eq!(exports.len(), 1, "the EXPORTS section took over after IMPORTS");
    assert_eq!(warnings.len(), 4, "the keyword line and three entries");
    assert_eq!(
        warnings[0],
        "mold-link: t.def(2): IMPORTS statement is not supported for the target \
         platform and was ignored"
    );
    assert!(warnings[1].contains("t.def(3)") && warnings[1].contains("answer statement"));
    assert!(warnings[2].contains("t.def(4)") && warnings[2].contains("a.dll.other"));
    assert!(warnings[3].contains("t.def(5)") && warnings[3].contains("answer statement"));
    // The section closes on a real keyword, and only then is a stray
    // line the mistake it has always been.
    let err = parse_def("t.def", "IMPORTS\n  a = b.c\nNAME x\nDANGLE\n").unwrap_err();
    assert!(err.contains("DANGLE"), "{err}");
}

#[test]
fn a_module_definition_statement_written_with_a_equals_sign_reads_as_two_words() {
    // `link.exe` splits a statement's first word at an `=`, so the
    // keywords this linker takes with a space it takes with an `=` too
    // -- taken and ignored, nothing moving (COFF-TEST
    // coff-options-base.sh expectation 5; `lld-link` refuses both
    // spellings). A keyword it never knew stays the mistake it was.
    let (name, exports, warnings) = parse_def(
        "t.def",
        "BASE=0x20000000\nSTACKSIZE=4096\nHEAPSIZE=1024,4096\nENTRY=entry\nEXPORTS\n",
    )
    .expect("the `=` spellings of known keywords");
    assert_eq!(name, None);
    assert!(exports.is_empty());
    assert!(warnings.is_empty(), "{warnings:?}");
    // `NAME=foo` says the name the way `NAME foo` does.
    let (name, _, _) = parse_def("t.def", "NAME=app.dll\n").expect("an inline name");
    assert_eq!(name.as_deref(), Some("app.dll"));
    // An unnamed keyword with an `=` is still not a keyword.
    let err = parse_def("t.def", "NOTAKEY=1\nEXPORTS\n").unwrap_err();
    assert!(err.contains("NOTAKEY"), "{err}");
    assert!(err.contains("not a module definition keyword"), "{err}");
}

#[test]
fn guard_options_are_read_as_measured() {
    let guard_of = |options: &[&str]| {
        let mut argv: Vec<&str> = options.to_vec();
        argv.extend_from_slice(&["/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]);
        match parse(&argv) {
            Ok(Command::Link(args)) => (args.guard, args.guard_longjmp, args.guard_ehcont),
            Ok(_) => panic!("{options:?}: expected a link"),
            Err(err) => panic!("{options:?}: a valid spelling was refused: {err}"),
        }
    };
    assert_eq!(guard_of(&["/GUARD:CF"]), (Some(true), true, false));
    assert_eq!(guard_of(&["/guard:cf,ehcont"]), (Some(true), true, true));
    assert_eq!(guard_of(&["/GUARD:EHCONT"]), (None, false, true));
    assert_eq!(guard_of(&["/GUARD:CF,EHCONT,NOEHCONT"]), (Some(true), true, false));
    assert_eq!(guard_of(&["/GUARD:CF,EHCONT,NO"]), (Some(false), false, false));
    assert_eq!(guard_of(&["/GUARD:CF,NOLONGJMP"]), (Some(true), false, false));
    assert_eq!(guard_of(&["/GUARD:NOLONGJMP,CF"]), (Some(true), false, false));
    assert_eq!(guard_of(&["/GUARD:CF,NOLONGJMP", "/GUARD:LONGJMP"]), (Some(true), true, false));
    assert_eq!(
        guard_of(&["/GUARD:CF,NOLONGJMP", "/GUARD:NO", "/GUARD:CF"]),
        (Some(true), true, false)
    );
    assert_eq!(guard_of(&["/GUARD:LONGJMP"]), (None, false, false));

    let err =
        parse(&["/GUARD:LONGJUMP", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("invalid argument to /guard: LONGJUMP"), "{err}");
    let err = parse(&["/GUARD", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).unwrap_err();
    assert!(err.contains("a bare /GUARD"), "{err}");
}

#[test]
fn demangle_and_errorlimit_options_are_validated() {
    for ok in [
        &["/DEMANGLE", "/OUT:a.exe", "a.obj"][..],
        &["/DEMANGLE:YES", "/OUT:a.exe", "a.obj"],
        &["/DEMANGLE:NO", "/OUT:a.exe", "a.obj"],
        &["/ERRORLIMIT:0", "/OUT:a.exe", "a.obj"],
        &["/ERRORLIMIT:20", "/OUT:a.exe", "a.obj"],
    ] {
        assert!(matches!(parse(ok), Ok(Command::Link(_))), "{ok:?}");
    }
    assert!(parse(&["/DEMANGLE:BOGUS", "/OUT:a.exe", "a.obj"]).is_err());
    assert!(parse(&["/ERRORLIMIT:abc", "/OUT:a.exe", "a.obj"]).is_err());
    assert!(parse(&["/ERRORLIMIT", "/OUT:a.exe", "a.obj"]).is_err());
}

#[test]
fn def_file_exports_handle_cpp_mangled_names_and_asymmetric_equals() {
    let text = "\
NAME test.dll
EXPORTS
    ?foo@@YAXXZ
    ??1MyClass@@UEAA@XZ @10
    pub_left =?impl_left@@YAXXZ
    pub_right= ?impl_right@@YAXXZ
    pub_both = ?impl_both@@YAXXZ @5 DATA
";
    let (name, exports, warnings) = parse_def("cpp.def", text).expect("valid C++ .def");
    assert_eq!(name.as_deref(), Some("test.dll"));
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(exports.len(), 5);
    assert_eq!(exports[0].external, b"?foo@@YAXXZ");
    assert_eq!(exports[0].ordinal, None);
    assert_eq!(exports[1].external, b"??1MyClass@@UEAA@XZ");
    assert_eq!(exports[1].ordinal, Some(10));
    assert_eq!(exports[2].external, b"pub_left");
    assert_eq!(exports[2].internal, b"?impl_left@@YAXXZ");
    assert_eq!(exports[3].external, b"pub_right");
    assert_eq!(exports[3].internal, b"?impl_right@@YAXXZ");
    assert_eq!(exports[4].external, b"pub_both");
    assert_eq!(exports[4].internal, b"?impl_both@@YAXXZ");
    assert_eq!(exports[4].ordinal, Some(5));
    assert!(exports[4].data);
}

#[test]
fn ordinals_reserve_pinned_slots_and_names_sort() {
    // Explicit numbers hold their slots; the rest continue past the
    // highest pinned number in the order the names sort, so a hole
    // below a pinned number stays a hole (`COFF-TEST coff-exportspec.sh`
    // item 5; `lld-link` and MSVC agree).
    let table = build_export_table(
        &[
            parse_export_spec("b", false).unwrap(),
            parse_export_spec("a@4", false).unwrap(),
            parse_export_spec("c", false).unwrap(),
        ],
        b"t.dll",
        false,
    )
    .unwrap();
    let number = |at: usize| u32::from_le_bytes(table.bytes[at..at + 4].try_into().unwrap());
    assert_eq!(number(16), 4, "the lowest answered number is the base");
    assert_eq!(number(20), 3, "the table spans from the base to the highest");
    assert_eq!(number(24), 3, "three names");
    let names_at = 40 + 4 * 3;
    let ords_at = names_at + 4 * 3;
    // The ordinals speak zero-based from the base in the sorted-name
    // order: a kept 4 at slot 0, and b and c continue past it at 5 and 6.
    assert_eq!(&table.bytes[ords_at..ords_at + 6], &[0, 0, 1, 0, 2, 0]);
    // The name patches point at the strings, in sorted order.
    let mut listed = Vec::new();
    for (_, target) in table.patches.iter().filter(|(at, _)| (names_at..ords_at).contains(at)) {
        let ExportTarget::Inside(off) = target else {
            panic!("a name slot must point at a string");
        };
        let end = table.bytes[*off as usize..].iter().position(|b| *b == 0).unwrap();
        listed.push(table.bytes[*off as usize..*off as usize + end].to_vec());
    }
    assert_eq!(listed, vec![b"a".to_vec(), b"b".to_vec(), b"c".to_vec()]);
    // Two directives, one name: the first specification stands, the
    // later one drops with a warning (`COFF-TEST coff-exportspec.sh`
    // item 6), and the table holds the name once on the first free
    // number -- no second slot, no hole left by the dropped one.
    let table = build_export_table(
        &[parse_export_spec("x", false).unwrap(), parse_export_spec("x=y", false).unwrap()],
        b"t.dll",
        false,
    )
    .unwrap();
    let count = |at: usize| u32::from_le_bytes(table.bytes[at..at + 4].try_into().unwrap());
    assert_eq!(count(24), 1, "the duplicated name was listed twice");
    assert_eq!(count(20), 1, "the dropped specification left a hole");
    assert_eq!(table.named.len(), 1, "the dropped specification reached the rows");
    assert_eq!((table.named[0].name.as_slice(), table.named[0].ordinal), (&b"x"[..], 1));
}

#[test]
fn exports_from_directives_survive_nodefaultlib() {
    // The two names a proc-macro DLL gives out arrive in `symbols.obj`'s
    // `.drectve`; refusing the compiler's library choices must not
    // refuse the image's names with them.
    let mut defaults = DefaultLibraries::new(&directive_args());
    defaults.note_options(
        "symbols.obj",
        b"/EXPORT:\"__rustc_proc_macro_decls_x__\",DATA /EXPORT:\"rust_metadata_pm_x\",DATA",
    );
    assert_eq!(defaults.exports.len(), 2);
    assert_eq!(defaults.exports[0].external, b"__rustc_proc_macro_decls_x__");
    assert!(defaults.exports[1].data);
}

#[test]
fn hyphen_directives_match_slash_directives() {
    let mut args = directive_args();
    args.no_default_libs = false;
    let mut slash = DefaultLibraries::new(&args);
    let mut hyphen = DefaultLibraries::new(&args);
    slash.note_options("slash.obj", br#"/INCLUDE:foo /DEFAULTLIB:"bar.lib" /ALTERNATENAME:a=b"#);
    hyphen.note_options("hyphen.obj", br#"-INCLUDE:foo -DEFAULTLIB:"bar.lib" -ALTERNATENAME:a=b"#);
    assert_eq!(hyphen.forces, slash.forces);
    assert_eq!(hyphen.queue, slash.queue);
    assert_eq!(hyphen.aliases, slash.aliases);
    assert!(hyphen.forces.contains(&b"foo".to_vec()));
    assert!(hyphen.queue.contains(&"bar.lib".to_owned()));
    assert_eq!(hyphen.aliases.get(b"a".as_slice()), Some(&b"b".to_vec()));
}

#[test]
fn fail_if_mismatch_preserves_first_value_and_label() {
    let mut defaults = DefaultLibraries::new(&directive_args());
    defaults.note_options("first.obj", br#"/FAILIFMISMATCH:"RuntimeLibrary=MD_DynamicRelease""#);
    defaults.note_options("same.obj", br#"-FAILIFMISMATCH:"RuntimeLibrary=MD_DynamicRelease""#);
    let err =
        defaults.note_fail_if_mismatch("other.obj", "RuntimeLibrary=MT_StaticRelease").unwrap_err();
    for expected in
        ["RuntimeLibrary", "MD_DynamicRelease", "MT_StaticRelease", "first.obj", "other.obj"]
    {
        assert!(err.contains(expected), "missing {expected}: {err}");
    }
}

/// A command line that refuses libraries chosen by files, so a directive
/// export can be seen arriving despite `/NODEFAULTLIB`.
fn directive_args() -> Args {
    let Command::Link(a) = parse(&["/NODEFAULTLIB", "/OUT:t.dll", "t.obj"]).unwrap() else {
        panic!("a link")
    };
    *a
}

#[test]
fn a_dll_asks_for_the_library_defaults() {
    // Unsaid subsystem, unsaid entry: the library's shape -- subsystem 2
    // (measured on `lld-link`) and no forced entry name, so a CRT-less
    // DLL links.
    let Command::Link(a) = parse(&["/DLL", "/OUT:t.dll", "t.obj"]).unwrap() else {
        panic!("a link was expected");
    };
    assert!(a.dll);
    assert_eq!(a.subsystem, IMAGE_SUBSYSTEM_WINDOWS_GUI);
    assert!(a.entry.is_none());
    // Said options still win.
    let Command::Link(a) =
        parse(&["/DLL", "/SUBSYSTEM:CONSOLE", "/ENTRY:dllstart", "/OUT:t.dll", "t.obj"]).unwrap()
    else {
        panic!("a link was expected");
    };
    assert_eq!(a.subsystem, IMAGE_SUBSYSTEM_WINDOWS_CUI);
    assert_eq!(a.entry.as_deref(), Some("dllstart"));
    // An executable keeps the program default.
    let Command::Link(a) = parse(&["/OUT:a.exe", "a.obj"]).unwrap() else {
        panic!("a link was expected");
    };
    assert!(!a.dll);
    assert_eq!(a.entry.as_deref(), Some("mainCRTStartup"));
}
