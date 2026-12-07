//! Behaviours that were reported as divergences and have since been verified
//! fixed against the reference linkers, collected here so they cannot drift
//! back. Every test names the report case it pins (see `COFF_TEST_REPORTS.md`);
//! the numbers come from independent measurement of `lld-link` and, where the
//! two references part, `link.exe`.
//!
//! Where a rule is one this linker keeps for itself -- refusing what a
//! reference linker would write as an image the operating system cannot start
//! -- the test says so and runs against `mold` alone.

mod common;

use common::{Tools, Work, load, run, run_image, tools, work};
use std::path::{Path, PathBuf};

fn mold_and_lld(tools: &Tools) -> Vec<(&'static str, PathBuf)> {
    let mut out = vec![("mold", std::path::PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        out.push(("lld-link", lld));
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
    out
}

/// A file-name safe spelling of an option, for naming the outputs of a test
/// that walks over options.
fn tag(option: &str) -> String {
    option
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '_' })
        .collect()
}

/// One link of the two fixtures, with `extra` inserted before the outputs.
fn link(
    inputs: &Work,
    program: &Path,
    who: &str,
    stem: &str,
    extra: &[&str],
) -> (Option<i32>, PathBuf, String) {
    let mut options =
        vec!["/MACHINE:X64", "/SUBSYSTEM:CONSOLE", "/ENTRY:entry", "/NODEFAULTLIB", "/FIXED"];
    options.extend_from_slice(extra);
    link_raw(inputs, program, who, stem, &options)
}

/// Link the two fixtures with the exact option list supplied by the caller
/// (without injecting a leading `/SUBSYSTEM:CONSOLE`).
fn link_raw(
    inputs: &Work,
    program: &Path,
    who: &str,
    stem: &str,
    options: &[&str],
) -> (Option<i32>, PathBuf, String) {
    let entry = inputs.object("entry");
    let answer = inputs.object("answer");
    link_inputs(&inputs.dir, program, who, stem, options, &[&entry, &answer])
}

/// Link explicit object files with the exact option list supplied by the caller.
fn link_inputs(
    dir: &Path,
    program: &Path,
    who: &str,
    stem: &str,
    options: &[&str],
    objects: &[&Path],
) -> (Option<i32>, PathBuf, String) {
    let exe = dir.join(format!("{stem}-{who}.exe"));
    let log = dir.join(format!("{stem}-{who}-log"));
    let mut args: Vec<String> = options.iter().map(|argument| (*argument).to_string()).collect();
    args.push(format!("/OUT:{}", exe.display()));
    args.extend(objects.iter().map(|path| path.display().to_string()));
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(program, &owned, &log);
    (code, exe, message)
}

fn optional_header(bytes: &[u8]) -> usize {
    usize::try_from(u32::from_le_bytes(bytes[0x3C..0x40].try_into().expect("the PE pointer")))
        .expect("the PE pointer is out of range")
        + 24
}

fn u16_at(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(bytes[offset..offset + 2].try_into().expect("the header is too short"))
}

fn u32_at(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(bytes[offset..offset + 4].try_into().expect("the header is too short"))
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(bytes[offset..offset + 8].try_into().expect("the header is too short"))
}

fn file_characteristics(path: &Path) -> u16 {
    let bytes = std::fs::read(path).expect("the image could not be read back");
    let opt = optional_header(&bytes);
    u16_at(&bytes, opt - 2)
}

fn dll_characteristics(path: &Path) -> u16 {
    let bytes = std::fs::read(path).expect("the image could not be read back");
    let opt = optional_header(&bytes);
    u16_at(&bytes, opt + 70)
}

fn fields(path: &Path) -> (u64, u32, u32, u16, (u16, u16), (u16, u16)) {
    let bytes = std::fs::read(path).expect("the image could not be read back");
    let opt = optional_header(&bytes);
    (
        u64_at(&bytes, opt + 24),
        u32_at(&bytes, opt + 32),
        u32_at(&bytes, opt + 36),
        u16_at(&bytes, opt + 68),
        (u16_at(&bytes, opt + 40), u16_at(&bytes, opt + 42)),
        (u16_at(&bytes, opt + 48), u16_at(&bytes, opt + 50)),
    )
}

/// `COFF-TEST/coff-options-latest.sh/LATESTで要求OSバージョンを現行に合わせる`.
/// `link.exe` takes the option and every sub-value, warns that it is obsolete,
/// and changes nothing; `lld-link` does not know the name, so this side of the
/// comparison is with `link.exe` alone. The empty sub-value stays refused.
#[test]
fn a_latest_option_is_taken_and_leaves_the_declaration_alone() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));

    for option in ["/LATEST", "/LATEST:NO", "/LATEST:YES", "/LATEST:BOGUS"] {
        let (code, exe, message) = link(&inputs, &mold, "latest", &tag(option), &[option]);
        assert_eq!(code, Some(0), "`{option}` was refused: {message}");
        let (_, _, _, _, operating_system, subsystem) = fields(&exe);
        assert_eq!(operating_system, (6, 0), "`{option}` moved the operating system");
        assert_eq!(subsystem, (6, 0), "`{option}` moved the subsystem version");
        assert_eq!(run_image(&exe), Some(42), "`{option}` produced an image that does not run");
    }
}

/// `COFF-TEST/coff-options-base.sh/BASEで配置アドレスと予約サイズを受ける`.
/// Both reference linkers honour hexadecimal, decimal, and the
/// `<address>,<size>` form whose second value is ignored; the address reaches
/// the image and the image still runs.
#[test]
fn a_base_option_moves_the_preferred_address() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        for option in ["/BASE:0x20000000", "/BASE:536870912", "/BASE:0x20000000,0x100000"] {
            let (code, exe, message) = link(&inputs, &program, who, &tag(option), &[option]);
            assert_eq!(code, Some(0), "`{option}` was refused: {message}");
            let (base, _, _, _, _, _) = fields(&exe);
            assert_eq!(base, 0x2000_0000, "`{option}` wrote base {base:#x} for {who}");
            assert_eq!(run_image(&exe), Some(42), "`{option}` produced a dead image");
        }
    }
}

/// The same case, the half where the references part: `lld-link` writes an
/// image the operating system cannot start for `0x1000` and for `0`
/// (`0xC0000018` measured), and silently falls back for the all-ones value,
/// while `link.exe` refuses. This linker names the value and writes nothing,
/// which is stricter than `lld-link` by the standing rule that a linker does
/// not hand out an image that cannot load.
#[test]
fn a_preferred_address_that_cannot_load_is_refused_without_an_image() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));

    for option in
        ["/BASE:0x1000", "/BASE:0", "/BASE:-1", "/BASE:0xFFFFFFFFFFFFFFFF", "/BASE:abc", "/BASE:"]
    {
        let (code, exe, message) = link(&inputs, &mold, "mold", &tag(option), &[option]);
        assert_ne!(code, Some(0), "`{option}` was accepted");
        assert!(!exe.exists(), "`{option}` wrote an image after refusing");
        assert!(
            message.contains(option.trim_end_matches(':')) || option == "/BASE:",
            "`{option}` was refused without naming it: {message}"
        );
    }
}

/// `COFF-TEST/coff-options-align.sh/ALIGNでセクションとファイルのアラインメントを受ける`.
/// Both reference linkers move `SectionAlignment`, keep `FileAlignment` at the
/// page fraction they chose, and ignore a second value; the image still runs.
#[test]
fn an_align_option_moves_the_section_alignment() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        for option in ["/ALIGN:0x2000", "/ALIGN:8192", "/ALIGN:0x2000,0x400"] {
            let (code, exe, message) = link(&inputs, &program, who, &tag(option), &[option]);
            assert_eq!(code, Some(0), "`{option}` was refused: {message}");
            let (_, section, file, _, _, _) = fields(&exe);
            assert_eq!(section, 0x2000, "`{option}` wrote SectionAlignment {section:#x} for {who}");
            assert_eq!(file, 0x200, "`{option}` wrote FileAlignment {file:#x} for {who}");
            assert_eq!(run_image(&exe), Some(42), "`{option}` produced a dead image");
        }
    }
}

/// The same case, the refusing half. An alignment that is not a power of two
/// and an empty argument are refused by both references. An alignment below
/// what a section needs is written by `lld-link` as an image that cannot start
/// and refused by `link.exe` (`LNK1164`), so the refusal is asserted for this
/// linker only, by the standing rule again.
#[test]
fn an_alignment_that_cannot_be_met_is_refused() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        for option in ["/ALIGN:100", "/ALIGN:", "/ALIGN:abc"] {
            let (code, exe, message) = link(&inputs, &program, who, &tag(option), &[option]);
            assert_ne!(code, Some(0), "`{option}` was accepted by {who}");
            assert!(!exe.exists(), "`{option}` wrote an image after refusing for {who}: {message}");
        }
    }

    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));
    let (code, exe, message) = link(&inputs, &mold, "mold", "align-one", &["/ALIGN:1"]);
    assert_ne!(code, Some(0), "`/ALIGN:1` was accepted");
    assert!(!exe.exists(), "`/ALIGN:1` wrote an image after refusing: {message}");
    assert!(message.contains("alignment"), "`/ALIGN:1` was refused without a reason: {message}");
}

/// `COFF-TEST/coff-options-driver.sh/DRIVERを受理して画像に何をさせるか決める`.
/// Both reference linkers take the bare option, and both link it together with
/// `/ALIGN:`; neither sets `TERMINAL_SERVER_AWARE` for an executable, and the
/// image runs.
#[test]
fn a_driver_option_is_taken_and_the_image_runs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let (code, exe, message) = link(&inputs, &program, who, "driver", &["/DRIVER"]);
        assert_eq!(code, Some(0), "`/DRIVER` was refused by {who}: {message}");
        assert_eq!(run_image(&exe), Some(42), "`/DRIVER` produced a dead image for {who}");

        let (code, exe, message) =
            link(&inputs, &program, who, "driver-align", &["/DRIVER", "/ALIGN:0x2000"]);
        assert_eq!(code, Some(0), "`/DRIVER /ALIGN:0x2000` was refused by {who}: {message}");
        let (_, section, _, _, _, _) = fields(&exe);
        assert_eq!(section, 0x2000, "`/DRIVER /ALIGN:0x2000` wrote {section:#x} for {who}");
        assert_eq!(run_image(&exe), Some(42), "`/DRIVER /ALIGN:0x2000` produced a dead image");
    }
}

/// `COFF-TEST/coff-options-driver.sh/DRIVERのサブ値UPONLYを参照どおり受理する`.
/// Both reference linkers take `/DRIVER:UPONLY` case-insensitively and still
/// run the image, alone and together with `/ALIGN:`, while refusing unknown
/// sub-values with no image written.
#[test]
fn a_driver_uponly_subvalue_is_taken_and_unknown_subvalues_are_refused() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        for option in ["/DRIVER:UPONLY", "/DRIVER:uponly", "/DRIVER:UpOnly"] {
            let (code, exe, message) = link(&inputs, &program, who, &tag(option), &[option]);
            assert_eq!(code, Some(0), "`{option}` was refused by {who}: {message}");
            assert_eq!(run_image(&exe), Some(42), "`{option}` produced a dead image for {who}");
        }

        let (code, exe, message) = link(
            &inputs,
            &program,
            who,
            "driver-uponly-align",
            &["/DRIVER:UPONLY", "/ALIGN:0x2000"],
        );
        assert_eq!(code, Some(0), "`/DRIVER:UPONLY /ALIGN:0x2000` was refused by {who}: {message}");
        let (_, section, _, _, _, _) = fields(&exe);
        assert_eq!(section, 0x2000, "`/DRIVER:UPONLY /ALIGN:0x2000` wrote {section:#x} for {who}");
        assert_eq!(
            run_image(&exe),
            Some(42),
            "`/DRIVER:UPONLY /ALIGN:0x2000` produced a dead image for {who}"
        );

        for option in [
            "/DRIVER:NOFLOAT",
            "/DRIVER:HAL",
            "/DRIVER:NO",
            "/DRIVER:WINDOWS",
            "/DRIVER:UPONLYX",
            "/DRIVER:",
        ] {
            let (code, exe, message) = link(&inputs, &program, who, &tag(option), &[option]);
            assert_ne!(code, Some(0), "`{option}` was accepted by {who}");
            assert!(!exe.exists(), "`{option}` wrote an image after refusing for {who}: {message}");
            if who == "mold" {
                assert!(
                    message.contains(option.trim_end_matches(':')) || option == "/DRIVER:",
                    "`{option}` was refused without naming it: {message}"
                );
            }
        }
    }
}

/// `COFF-TEST/coff-options-driver.sh/DRIVERのUPONLYでFileHeaderのUP_SYSTEM_ONLYビットを立てる`.
/// Both reference linkers set `IMAGE_FILE_UP_SYSTEM_ONLY` (`0x4000`) in
/// `FileHeader.Characteristics` whenever `/DRIVER:UPONLY` is given, and leave
/// it clear for plain links and bare `/DRIVER`.
#[test]
fn a_driver_uponly_subvalue_sets_up_system_only_in_the_file_header() {
    const UP_SYSTEM_ONLY: u16 = 0x4000;

    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        for (stem, extra) in [("plain-fc", &[][..]), ("bare-driver-fc", &["/DRIVER"][..])] {
            let (code, exe, message) = link(&inputs, &program, who, stem, extra);
            assert_eq!(code, Some(0), "`{extra:?}` was refused by {who}: {message}");
            let characteristics = file_characteristics(&exe);
            assert_eq!(
                characteristics & UP_SYSTEM_ONLY,
                0,
                "`{extra:?}` unexpectedly set UP_SYSTEM_ONLY ({characteristics:#06x}) for {who}"
            );
            assert_eq!(run_image(&exe), Some(42), "`{extra:?}` produced a dead image for {who}");
        }

        for (stem, extra) in [
            ("uponly-fc", &["/DRIVER:UPONLY"][..]),
            ("uponly-lower-fc", &["/DRIVER:uponly"][..]),
            ("bare-then-uponly-fc", &["/DRIVER", "/DRIVER:UPONLY"][..]),
            ("uponly-then-bare-fc", &["/DRIVER:UPONLY", "/DRIVER"][..]),
        ] {
            let (code, exe, message) = link(&inputs, &program, who, stem, extra);
            assert_eq!(code, Some(0), "`{extra:?}` was refused by {who}: {message}");
            let characteristics = file_characteristics(&exe);
            assert_ne!(
                characteristics & UP_SYSTEM_ONLY,
                0,
                "`{extra:?}` did not set UP_SYSTEM_ONLY ({characteristics:#06x}) for {who}"
            );
            assert_eq!(run_image(&exe), Some(42), "`{extra:?}` produced a dead image for {who}");
        }

        let nofixed_opts = [
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:entry",
            "/NODEFAULTLIB",
            "/DRIVER:UPONLY",
        ];
        let (code, exe, message) =
            link_raw(&inputs, &program, who, "uponly-nofixed-fc", &nofixed_opts);
        assert_eq!(code, Some(0), "nofixed `/DRIVER:UPONLY` was refused by {who}: {message}");
        let characteristics = file_characteristics(&exe);
        assert_ne!(
            characteristics & UP_SYSTEM_ONLY,
            0,
            "nofixed `/DRIVER:UPONLY` did not set UP_SYSTEM_ONLY ({characteristics:#06x}) for {who}"
        );
        assert_eq!(
            run_image(&exe),
            Some(42),
            "nofixed `/DRIVER:UPONLY` produced a dead image for {who}"
        );
    }
}

/// `COFF-TEST/coff-options-driver.sh/DRIVERのWDMと複数サブ値を受理しWDM_DRIVERビットを立てる`.
/// Under `/SUBSYSTEM:NATIVE`, both reference linkers take `/DRIVER:WDM`
/// case-insensitively as well as comma-combined and repeated `UPONLY`/`WDM`
/// combinations, setting `IMAGE_DLLCHARACTERISTICS_WDM_DRIVER` (`0x2000`) and
/// (when `UPONLY` is included) `IMAGE_FILE_UP_SYSTEM_ONLY` (`0x4000`), while
/// refusing malformed comma forms without writing an image. Do not execute
/// `/SUBSYSTEM:NATIVE` images in user mode.
#[test]
fn a_driver_wdm_and_multi_subvalues_set_the_expected_bits() {
    const IMAGE_SUBSYSTEM_NATIVE: u16 = 1;
    const UP_SYSTEM_ONLY: u16 = 0x4000;
    const WDM_DRIVER: u16 = 0x2000;

    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let rsp = inputs.dir.join("wdm.rsp");
    std::fs::write(&rsp, "/DRIVER:WDM\n").expect("the WDM response file could not be written");
    let at_rsp = format!("@{}", rsp.display());

    let valid_cases: &[(&str, bool, &[&str], bool, bool)] = &[
        ("native-plain", true, &[], false, false),
        ("native-bare-driver", true, &["/DRIVER"], false, false),
        ("native-uponly", true, &["/DRIVER:UPONLY"], true, false),
        ("native-wdm", true, &["/DRIVER:WDM"], false, true),
        ("native-wdm-lower", true, &["/DRIVER:wdm"], false, true),
        ("native-wdm-mixed", true, &["/DRIVER:Wdm"], false, true),
        ("native-wdm-dash", true, &["-DRIVER:WDM"], false, true),
        ("native-wdm-nofixed", false, &["/DRIVER:WDM"], false, true),
        ("native-wdm-align", true, &["/DRIVER:WDM", "/ALIGN:0x2000"], false, true),
        ("native-wdm-rsp", true, &[at_rsp.as_str()], false, true),
        ("native-wdm-then-bare", true, &["/DRIVER:WDM", "/DRIVER"], false, true),
        ("native-uponly-wdm-comma", true, &["/DRIVER:UPONLY,WDM"], true, true),
        ("native-wdm-uponly-comma", true, &["/DRIVER:WDM,UPONLY"], true, true),
        ("native-uponly-wdm-lower", true, &["/DRIVER:uponly,wdm"], true, true),
        ("native-uponly-then-wdm", true, &["/DRIVER:UPONLY", "/DRIVER:WDM"], true, true),
        ("native-wdm-then-uponly", true, &["/DRIVER:WDM", "/DRIVER:UPONLY"], true, true),
    ];

    for (who, program) in mold_and_lld(&tools) {
        for &(stem, fixed, extra, want_uponly, want_wdm) in valid_cases {
            let mut opts =
                vec!["/MACHINE:X64", "/SUBSYSTEM:NATIVE", "/ENTRY:entry", "/NODEFAULTLIB"];
            if fixed {
                opts.push("/FIXED");
            }
            opts.extend_from_slice(extra);

            let (code, exe, message) = link_raw(&inputs, &program, who, stem, &opts);
            assert_eq!(
                code,
                Some(0),
                "`{extra:?}` (fixed={fixed}) was refused by {who}: {message}"
            );

            let (_, section_alignment, _, subsystem, _, _) = fields(&exe);
            assert_eq!(
                subsystem, IMAGE_SUBSYSTEM_NATIVE,
                "`{extra:?}` wrote subsystem {subsystem} instead of NATIVE for {who}"
            );
            if extra.contains(&"/ALIGN:0x2000") {
                assert_eq!(
                    section_alignment, 0x2000,
                    "`/DRIVER:WDM /ALIGN:0x2000` wrote {section_alignment:#x} for {who}"
                );
            }

            let fc = file_characteristics(&exe);
            assert_eq!(
                fc & UP_SYSTEM_ONLY != 0,
                want_uponly,
                "`{extra:?}` wrote FileHeader.Characteristics={fc:#06x} for {who}"
            );
            let dc = dll_characteristics(&exe);
            assert_eq!(
                dc & WDM_DRIVER != 0,
                want_wdm,
                "`{extra:?}` wrote DllCharacteristics={dc:#06x} for {who}"
            );
        }

        for option in ["/DRIVER:WDM,NOFLOAT", "/DRIVER:WDM,", "/DRIVER:,WDM", "/DRIVER:UPONLY,,WDM"]
        {
            let opts = [
                "/MACHINE:X64",
                "/SUBSYSTEM:NATIVE",
                "/ENTRY:entry",
                "/NODEFAULTLIB",
                "/FIXED",
                option,
            ];
            let (code, exe, message) = link_raw(&inputs, &program, who, &tag(option), &opts);
            assert_ne!(code, Some(0), "`{option}` was accepted by {who}");
            assert!(!exe.exists(), "`{option}` wrote an image after refusing for {who}: {message}");
            if who == "mold" {
                assert!(
                    message.contains(option),
                    "`{option}` was refused without naming it: {message}"
                );
            }
        }
    }
}

/// `COFF-TEST/coff-subsystem-version.sh/SUBSYSTEMの値とバージョン宣言およびOSVERSIONを受ける`.
/// Both references write the version into the subsystem pair and, with nothing
/// else said, into the operating-system pair too, and the image runs. An
/// operating-system version named on its own moves only its own pair.
#[test]
fn a_subsystem_version_reaches_both_fields_and_the_image_runs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        for (option, version) in
            [("/SUBSYSTEM:CONSOLE,6.01", (6u16, 1u16)), ("/SUBSYSTEM:CONSOLE,5.02", (5, 2))]
        {
            let (code, exe, message) = link(&inputs, &program, who, &tag(option), &[option]);
            assert_eq!(code, Some(0), "`{option}` was refused by {who}: {message}");
            let (base, _, _, subsystem, operating_system, declared) = fields(&exe);
            assert_eq!(base, 0x1_4000_0000, "the base moved for {who}");
            assert_eq!(subsystem, 3, "`{option}` did not name a console image for {who}");
            assert_eq!(
                declared, version,
                "`{option}` wrote subsystem version {declared:?} for {who}"
            );
            assert_eq!(
                operating_system, version,
                "`{option}` wrote operating system {operating_system:?} for {who}"
            );
            assert_eq!(run_image(&exe), Some(42), "`{option}` produced a dead image for {who}");
        }

        let extra = ["/SUBSYSTEM:CONSOLE", "/OSVERSION:10.00"];
        let (code, exe, message) = link(&inputs, &program, who, "osversion", &extra);
        assert_eq!(code, Some(0), "`/OSVERSION:10.00` was refused by {who}: {message}");
        let (_, _, _, _, operating_system, declared) = fields(&exe);
        assert_eq!(operating_system, (10, 0), "`/OSVERSION:` did not move its own field for {who}");
        assert_eq!(declared, (6, 0), "`/OSVERSION:` moved the subsystem version for {who}");
        assert_eq!(run_image(&exe), Some(42), "`/OSVERSION:10.00` produced a dead image for {who}");
    }
}

/// The same case, naming half: `POSIX`, `NATIVE` and `EFI_APPLICATION` are
/// subsystems the references write down (the images they produce do not start
/// on this machine, which is not what is being pinned here).
#[test]
fn the_named_subsystems_reach_the_field_the_references_write() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        for (option, code) in [
            ("/SUBSYSTEM:POSIX", 7u16),
            ("/SUBSYSTEM:NATIVE", 1),
            ("/SUBSYSTEM:EFI_APPLICATION", 10),
        ] {
            let (status, exe, message) = link(&inputs, &program, who, &tag(option), &[option]);
            assert_eq!(status, Some(0), "`{option}` was refused by {who}: {message}");
            let (_, _, _, subsystem, _, _) = fields(&exe);
            assert_eq!(subsystem, code, "`{option}` wrote {subsystem} for {who}");
        }
    }
}

/// The same case, the half this linker keeps for itself: a declared subsystem
/// version at or above 6.3 names a Windows that will not start the image
/// (measured `0xC000007B` for what `lld-link` writes), so it is refused with
/// the value named and no image left behind. `link.exe` answers the same values
/// by refusing the subsystem version option outright.
#[test]
fn a_subsystem_version_that_would_not_start_the_image_is_refused() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));

    for option in ["/SUBSYSTEM:CONSOLE,6.3", "/SUBSYSTEM:CONSOLE,7.0", "/SUBSYSTEM:CONSOLE,11.0"] {
        let (code, exe, message) = link(&inputs, &mold, "mold", &tag(option), &[option]);
        assert_ne!(code, Some(0), "`{option}` was accepted");
        assert!(!exe.exists(), "`{option}` wrote an image after refusing");
        let version = option.rsplit(',').next().expect("the option carries a version");
        assert!(message.contains(version), "`{option}` was refused without naming it: {message}");
    }
}

/// `COFF-TEST/coff-subsystem-version.sh/SUBSYSTEMの値とバージョン宣言およびOSVERSIONを受ける`.
/// An explicit `/OSVERSION:` keeps the operating-system version pair even when
/// it appears before a versioned `/SUBSYSTEM:<name>,<version>` option.
#[test]
fn an_os_version_before_a_subsystem_version_is_kept() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    let cases: &[(&str, &[&str], u16, (u16, u16), (u16, u16))] = &[
        ("rev-502-600", &["/OSVERSION:5.02", "/SUBSYSTEM:CONSOLE,6.00"], 3, (5, 2), (6, 0)),
        ("rev-1000-601", &["/OSVERSION:10.00", "/SUBSYSTEM:CONSOLE,6.01"], 3, (10, 0), (6, 1)),
        ("fwd-600-502", &["/SUBSYSTEM:CONSOLE,6.00", "/OSVERSION:5.02"], 3, (5, 2), (6, 0)),
        ("rev-win-502-602", &["/OSVERSION:5.02", "/SUBSYSTEM:WINDOWS,6.02"], 2, (5, 2), (6, 2)),
        (
            "multi-osv-rev",
            &["/OSVERSION:5.02", "/OSVERSION:10.00", "/SUBSYSTEM:CONSOLE,6.00"],
            3,
            (10, 0),
            (6, 0),
        ),
    ];

    for (who, program) in mold_and_lld(&tools) {
        for &(stem, extra, expected_subsystem, expected_os, expected_subsysver) in cases {
            let mut options = vec!["/MACHINE:X64", "/ENTRY:entry", "/NODEFAULTLIB", "/FIXED"];
            options.extend_from_slice(extra);
            let (code, exe, message) = link_raw(&inputs, &program, who, stem, &options);
            assert_eq!(code, Some(0), "`{extra:?}` was refused by {who}: {message}");
            let (_, _, _, subsystem, operating_system, declared) = fields(&exe);
            assert_eq!(
                (subsystem, operating_system, declared),
                (expected_subsystem, expected_os, expected_subsysver),
                "`{extra:?}` wrote different declarations for {who}"
            );
            assert_eq!(run_image(&exe), Some(42), "`{extra:?}` produced a dead image for {who}");
        }
    }
}

/// `COFF-TEST/coff-options-base.sh/BASEで配置アドレスと予約サイズを受ける`, the module
/// definition half: `link.exe` reads a statement it does not support and warns
/// it away (`LNK4017`); `lld-link` refuses the `BASE` directive as unknown.
/// This linker takes the statement, changes nothing, and still links.
#[test]
fn a_module_definition_statement_with_an_equals_sign_is_taken_and_changes_nothing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let mold = PathBuf::from(env!("CARGO_BIN_EXE_mold-link"));

    let def = inputs.dir.join("statements.def");
    std::fs::write(&def, "BASE=0x20000000\r\nSTACKSIZE=0x2000\r\nHEAPSIZE=0x4000\r\n")
        .expect("the module definition file could not be written");
    let option = format!("/DEF:{}", def.display());
    let (code, exe, message) = link(&inputs, &mold, "mold", "def-statements", &[&option]);
    assert_eq!(code, Some(0), "the statements were refused: {message}");
    let (base, _, _, _, _, _) = fields(&exe);
    assert_eq!(base, 0x1_4000_0000, "a statement this linker ignores moved the base to {base:#x}");
    assert_eq!(run_image(&exe), Some(42), "the statements produced a dead image");
}

/// `COFF-TEST/response-file-nul.sh/応答ファイルに NUL バイトが含まれると失敗する`. A response
/// file whose last byte is a null, and one whose last two bytes are nulls, are
/// both read by the reference linker; the arguments before them are used.
#[test]
fn a_response_file_ending_in_null_bytes_is_read() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    let body = format!(
        "\"{}\" \"{}\"",
        inputs.object("entry").display(),
        inputs.object("answer").display()
    );
    for (who, program) in mold_and_lld(&tools) {
        for nulls in 1..=2 {
            let rsp = inputs.dir.join(format!("nul{nulls}-{who}.rsp"));
            let mut bytes = body.as_bytes().to_vec();
            bytes.extend(std::iter::repeat_n(0u8, nulls));
            std::fs::write(&rsp, &bytes).expect("the response file could not be written");
            let response = format!("@{}", rsp.display());
            let (code, exe, message) =
                link(&inputs, &program, who, &format!("nul{nulls}"), &[&response]);
            assert_eq!(
                code,
                Some(0),
                "{who} refused a response file with {nulls} null bytes: {message}"
            );
            assert_eq!(
                run_image(&exe),
                Some(42),
                "the image linked from a null-terminated response file does not run"
            );
        }
    }
}

/// `COFF-TEST/response-file-quoting.sh/引用符とバックスラッシュで守られた名前を1つの引数として展開する`.
/// A name spelled `C:\dir\"second.obj` keeps its quotation mark as a literal
/// character, so the name that is looked for -- and named in the diagnostic --
/// is `C:\dir"second.obj`, which does not exist.
#[test]
fn an_escaped_quotation_mark_inside_a_name_is_kept_literally() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(inputs) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };

    for (who, program) in mold_and_lld(&tools) {
        let rsp = inputs.dir.join(format!("escape-{who}.rsp"));
        std::fs::write(&rsp, "C:\\dir\\\"second.obj\"")
            .expect("the response file could not be written");
        let response = format!("@{}", rsp.display());
        let (code, _, message) =
            link(&inputs, &program, who, &format!("escape-{who}"), &[&response]);
        assert_ne!(code, Some(0), "{who} accepted an escaped quotation mark");
        assert!(
            message.contains("C:\\dir\"second.obj"),
            "{who} did not name `C:\\dir\"second.obj`: {message}"
        );
    }
}

/// `COFF-TEST/coff-options-force.sh/FORCEのUNRESOLVED綴りで未定義を0埋めする`.
/// Both reference linkers and mold accept `/FORCE:UNRESOLVED` case-insensitively
/// (as well as bare `/FORCE`), combine it with `/FORCE:MULTIPLE` for both
/// duplicate and unresolved inputs, fail under `/WX`, keep non-`/FIXED` images
/// free of base relocations on unresolved `ADDR64` slots, and refuse
/// `/FORCE:UNRESOLVEDDEF`, `/FORCE:MAYBE`, and malformed colon/comma spellings
/// without writing an image. Do not execute `entry.obj`-only images whose
/// entry jumps to an unresolved symbol.
#[test]
fn a_force_unresolved_option_allows_undefined_symbols_and_rejects_bad_subvalues() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(rel32) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let Some(dupsym) = work(&tools, "dupsym") else {
        eprintln!("skipped: the dupsym fixtures could not be assembled");
        return;
    };

    let safe_src = rel32.dir.join("safe_unres.s");
    let safe_obj = rel32.dir.join("safe_unres.obj");
    std::fs::write(
        &safe_src,
        "    .text\n    .globl entry\nentry:\n    movl $42, %eax\n    ret\ndead_fn:\n    jmp missing_target\n    .section .rdata,\"dr\"\n    .quad missing_data\n",
    )
    .expect("the safe_unres assembly source could not be written");
    let assembled = std::process::Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(&safe_src)
        .arg("-o")
        .arg(&safe_obj)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .expect("clang should run on safe_unres.s");
    assert!(assembled.success(), "clang failed to assemble safe_unres.s");

    let rsp = rel32.dir.join("force.rsp");
    std::fs::write(&rsp, "/FORCE:UNRESOLVED\n")
        .expect("the force response file could not be written");
    let at_rsp = format!("@{}", rsp.display());

    let entry = rel32.object("entry");
    let answer = rel32.object("answer");
    let one = dupsym.object("one");
    let two = dupsym.object("two");
    fn opts<'a>(fixed: bool, extra: &[&'a str]) -> Vec<&'a str> {
        let mut v = vec!["/MACHINE:X64", "/SUBSYSTEM:CONSOLE", "/ENTRY:entry", "/NODEFAULTLIB"];
        if fixed {
            v.push("/FIXED");
        }
        v.extend_from_slice(extra);
        v
    }

    for (who, program) in mold_and_lld(&tools) {
        for (stem, extra) in [
            ("unres-plain", &[][..]),
            ("unres-mult-only", &["/FORCE:MULTIPLE"][..]),
            ("unres-wx", &["/FORCE:UNRESOLVED", "/WX"][..]),
        ] {
            let (code, exe, message) =
                link_inputs(&rel32.dir, &program, who, stem, &opts(true, extra), &[&entry]);
            assert_ne!(code, Some(0), "`{extra:?}` unexpectedly linked `entry.obj` for {who}");
            assert!(
                !exe.exists(),
                "`{extra:?}` left an image behind after failing for {who}: {message}"
            );
        }

        for (stem, extra) in [
            ("unres-upper", &["/FORCE:UNRESOLVED"][..]),
            ("unres-lower", &["/FORCE:unresolved"][..]),
            ("unres-dash", &["-FORCE:UNRESOLVED"][..]),
            ("unres-bare", &["/FORCE"][..]),
            ("unres-rsp", &[at_rsp.as_str()][..]),
        ] {
            let (code, exe, message) =
                link_inputs(&rel32.dir, &program, who, stem, &opts(true, extra), &[&entry]);
            assert_eq!(code, Some(0), "`{extra:?}` failed on `entry.obj` for {who}: {message}");
            assert!(exe.exists(), "`{extra:?}` wrote no image for {who}");
            let (loaded, bytes) = load(&exe);
            assert_eq!(loaded.entry_rva, 0x1000, "`{extra:?}` moved entry RVA for {who}");
            if who == "mold" {
                let text = loaded.section_bytes(&bytes, b".text");
                assert_eq!(
                    &text[..5],
                    &[0xe9, 0, 0, 0, 0],
                    "`{extra:?}` did not zero-fill unresolved REL32 for {who}"
                );
            }
        }

        let (code, exe, message) = link_inputs(
            &rel32.dir,
            &program,
            who,
            "safe-unres-nofixed",
            &opts(false, &["/FORCE:UNRESOLVED"]),
            &[&safe_obj],
        );
        assert_eq!(code, Some(0), "`safe_unres.obj` failed for {who}: {message}");
        let (loaded, bytes) = load(&exe);
        assert_eq!(
            &loaded.section_bytes(&bytes, b".rdata")[..8],
            &[0u8; 8],
            "unresolved `.rdata` ADDR64 was not zeroed for {who}"
        );
        assert!(
            !loaded.directories.iter().any(|(idx, _, _)| *idx == 5),
            "unresolved ADDR64 emitted a base relocation directory for {who}"
        );
        if who == "mold" {
            assert_eq!(
                &loaded.section_bytes(&bytes, b".text")[6..11],
                &[0xe9, 0, 0, 0, 0],
                "`safe_unres.obj` did not zero-fill unresolved REL32 for {who}"
            );
        }
        assert_eq!(
            run_image(&exe),
            Some(42),
            "`safe_unres.obj` did not return 42 under `/FORCE:UNRESOLVED` for {who}"
        );

        for (stem, extra) in [
            ("dup-unres-only", &["/FORCE:UNRESOLVED"][..]),
            ("dup-mult-wx", &["/FORCE:MULTIPLE", "/WX"][..]),
        ] {
            let (code, exe, message) =
                link_inputs(&dupsym.dir, &program, who, stem, &opts(true, extra), &[&one, &two]);
            assert_ne!(code, Some(0), "`{extra:?}` unexpectedly allowed duplicate for {who}");
            assert!(!exe.exists(), "`{extra:?}` left an image behind for {who}: {message}");
        }

        for (stem, extra) in [
            ("dup-unres-then-mult", &["/FORCE:UNRESOLVED", "/FORCE:MULTIPLE"][..]),
            ("dup-mult-then-unres", &["/FORCE:MULTIPLE", "/FORCE:UNRESOLVED"][..]),
            ("dup-bare-force", &["/FORCE"][..]),
        ] {
            let (code, exe, message) =
                link_inputs(&dupsym.dir, &program, who, stem, &opts(true, extra), &[&one, &two]);
            assert_eq!(code, Some(0), "`{extra:?}` failed on duplicates for {who}: {message}");
            assert_eq!(
                run_image(&exe),
                Some(42),
                "`{extra:?}` duplicate image did not return 42 for {who}"
            );
        }

        let (code, exe, message) = link_inputs(
            &rel32.dir,
            &program,
            who,
            "unres-include",
            &opts(true, &["/INCLUDE:no_such_sym", "/FORCE:UNRESOLVED"]),
            &[&entry, &answer],
        );
        assert_eq!(
            code,
            Some(0),
            "`/INCLUDE:no_such_sym /FORCE:UNRESOLVED` failed for {who}: {message}"
        );
        assert_eq!(
            run_image(&exe),
            Some(42),
            "`/INCLUDE:no_such_sym /FORCE:UNRESOLVED` image did not return 42 for {who}"
        );

        for (stem, extra, bad_word) in [
            ("bad-force-maybe", &["/FORCE:MAYBE"][..], "/FORCE:MAYBE"),
            ("bad-force-unresdef", &["/FORCE:UNRESOLVEDDEF"][..], "/FORCE:UNRESOLVEDDEF"),
            ("bad-force-empty", &["/FORCE:"][..], "/FORCE:"),
            ("bad-force-trail", &["/FORCE:UNRESOLVED,"][..], "/FORCE:UNRESOLVED,"),
            ("bad-force-lead", &["/FORCE:,UNRESOLVED"][..], "/FORCE:,UNRESOLVED"),
            ("bad-force-unresx", &["/FORCE:UNRESOLVEDX"][..], "/FORCE:UNRESOLVEDX"),
            ("bad-force-after-good", &["/FORCE:UNRESOLVED", "/FORCE:MAYBE"][..], "/FORCE:MAYBE"),
        ] {
            let (code, exe, message) =
                link_inputs(&rel32.dir, &program, who, stem, &opts(true, extra), &[&entry]);
            assert_ne!(code, Some(0), "`{extra:?}` was accepted by {who}");
            assert!(
                !exe.exists(),
                "`{extra:?}` wrote an image after refusing for {who}: {message}"
            );
            if who == "mold" {
                assert!(
                    message.contains(bad_word),
                    "`{extra:?}` was refused without naming `{bad_word}`: {message}"
                );
            }
        }
    }
}
