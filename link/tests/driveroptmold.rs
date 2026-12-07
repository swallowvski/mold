//! `/DRIVER` — the option `coff-options-driver.sh` found refused in every
//! spelling. The bare form joins the silent accepts: the two references
//! disagree on what it does, so the report asks only that the call not fail
//! and the image run, the same treatment `/LTCG` and `/INCREMENTAL` get. It
//! combines with `/ALIGN:`, and the sub-value family is refused naming the
//! option and the sub-value (the lld diagnostic that opens it as an input
//! file is not imitated). `driveropt.rs` keeps the empty-sub-value refusal
//! and the `/FIXED`-less baseline; this file pins the acceptance.

mod common;

use common::{load, run, run_image, tools, work};
use std::path::{Path, PathBuf};

fn mold_and_lld(tools: &common::Tools) -> Vec<(&'static str, PathBuf)> {
    let mut cases = vec![("mold", PathBuf::from(env!("CARGO_BIN_EXE_mold-link")))];
    if let Some(lld) = tools.lld_link.clone() {
        cases.push(("lld", lld));
    }
    cases
}

/// One EXE link over the fixture's base options plus whatever the case adds.
fn link_exe(
    program: &Path,
    work: &common::Work,
    tag: &str,
    extra: &[&str],
    fixed: bool,
) -> (Option<i32>, String) {
    let log = work.dir.join(format!("{tag}.log"));
    let mut args: Vec<String> = vec![
        "/MACHINE:X64".into(),
        "/SUBSYSTEM:CONSOLE".into(),
        "/ENTRY:entry".into(),
        "/NODEFAULTLIB".into(),
        format!("/OUT:{}.exe", work.dir.join(tag).display()),
    ];
    if fixed {
        args.insert(4, "/FIXED".into());
    }
    args.extend(extra.iter().map(|s| (*s).to_owned()));
    args.push(work.object("entry").to_string_lossy().into_owned());
    args.push(work.object("answer").to_string_lossy().into_owned());
    let owned: Vec<&str> = args.iter().map(String::as_str).collect();
    run(program, &owned, &log)
}

#[test]
fn a_bare_driver_option_leaves_the_plain_running_image() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    for (who, program) in mold_and_lld(&tools) {
        let (code, message) = link_exe(&program, &work, "drv", &["/DRIVER"], true);
        assert_eq!(code, Some(0), "{who}: the bare /DRIVER was refused: {message}");
        assert_eq!(
            run_image(&work.dir.join("drv.exe")),
            Some(42),
            "{who}: /DRIVER left an unrunnable image"
        );
        // /DRIVER combines with /ALIGN: (condition 2, the pair the report
        // says now passes with the alignment fix).
        let (code, message) =
            link_exe(&program, &work, "drv-al", &["/DRIVER", "/ALIGN:0x2000"], true);
        assert_eq!(code, Some(0), "{who}: /DRIVER with /ALIGN was refused: {message}");
        let image = work.dir.join("drv-al.exe");
        assert_eq!(load(&image).0.section_alignment, 0x2000, "{who}: /ALIGN lost next to /DRIVER");
        assert_eq!(run_image(&image), Some(42), "{who}: /DRIVER undid the aligned image");
        // A /DRIVER link that never said /FIXED still runs (the same box the
        // reference measurements were taken on).
        let (code, message) = link_exe(&program, &work, "drv-nofix", &["/DRIVER"], false);
        assert_eq!(code, Some(0), "{who}: /DRIVER without /FIXED was refused: {message}");
        assert_eq!(
            run_image(&work.dir.join("drv-nofix.exe")),
            Some(42),
            "{who}: the /DRIVER non-fixed image did not run"
        );
    }
}

#[test]
fn a_driver_dll_answers_the_consumer_built_against_it() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "impliblink") else { return };
    let Some(lld) = tools.lld_link.clone() else { return };
    for (who, program) in mold_and_lld(&tools) {
        let tag = format!("dll-{who}");
        let log = work.dir.join(format!("{tag}.log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/NODEFAULTLIB".into(),
            "/ENTRY:dllentry".into(),
            "/DLL".into(),
            "/EXPORT:answer".into(),
            "/DRIVER".into(),
            format!("/IMPLIB:{}.lib", work.dir.join(&tag).display()),
            format!("/OUT:{}.dll", work.dir.join(&tag).display()),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who}: the /DRIVER DLL failed: {message}");
        let exe = work.dir.join(format!("{tag}-use.exe"));
        let use_log = work.dir.join(format!("{tag}-use.log"));
        let cargs: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:entry".into(),
            "/NODEFAULTLIB".into(),
            format!("/OUT:{}", exe.display()),
            work.object("consumer").to_string_lossy().into_owned(),
            work.dir.join(format!("{tag}.lib")).to_string_lossy().into_owned(),
        ];
        let consumer: Vec<&str> = cargs.iter().map(String::as_str).collect();
        let (code, message) = run(&lld, &consumer, &use_log);
        assert_eq!(code, Some(0), "{who}: the consumer did not link: {message}");
        assert_eq!(run_image(&exe), Some(42), "{who}: the consumer did not run");
    }
}

#[test]
fn driver_subvalues_are_refused_naming_the_option_and_the_value() {
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    for (who, program) in mold_and_lld(&tools) {
        // Condition 3: all three refuse the family. mold is also asked to
        // name the option and the sub-value (lld's input-file diagnostic is
        // not imitated, so the naming is only asserted for mold).
        for (spec, said, tag) in [
            ("/DRIVER:NOFLOAT", "NOFLOAT", "nofloat"),
            ("/DRIVER:HAL", "HAL", "hal"),
            ("/DRIVER:NO", "NO", "no"),
            ("/DRIVER:", "/DRIVER:", "empty"),
        ] {
            let (code, message) = link_exe(&program, &work, &format!("sub-{tag}"), &[spec], true);
            assert_eq!(code, Some(1), "{who}: {spec} was accepted");
            if who == "mold" {
                assert!(message.contains("DRIVER"), "the option was not named: {message}");
                assert!(message.contains(said), "the sub-value was not named: {message}");
            }
            assert!(
                !work.dir.join(format!("sub-{tag}.exe")).exists(),
                "{who} wrote an image for {spec}"
            );
        }
    }
}

fn file_characteristics(path: &Path) -> u16 {
    let bytes = std::fs::read(path).expect("read PE image");
    let lfanew = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
    u16::from_le_bytes(bytes[lfanew + 22..lfanew + 24].try_into().unwrap())
}

fn dll_characteristics(path: &Path) -> u16 {
    let bytes = std::fs::read(path).expect("read PE image");
    let lfanew = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
    u16::from_le_bytes(bytes[lfanew + 24 + 70..lfanew + 24 + 72].try_into().unwrap())
}

#[test]
fn driver_wdm_and_multi_subvalues_set_expected_bits_under_native() {
    const UP_SYSTEM_ONLY: u16 = 0x4000;
    const WDM_DRIVER: u16 = 0x2000;
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    let rsp = work.dir.join("wdm.rsp");
    std::fs::write(&rsp, "/DRIVER:WDM\n").unwrap();
    let rsp_arg = format!("@{}", rsp.display());

    for (who, program) in mold_and_lld(&tools) {
        let link_native =
            |tag: &str, extra: &[&str], fixed: bool| -> (Option<i32>, String, PathBuf) {
                let log = work.dir.join(format!("{tag}.log"));
                let out = work.dir.join(format!("{tag}.exe"));
                let mut args: Vec<String> = vec![
                    "/MACHINE:X64".into(),
                    "/SUBSYSTEM:NATIVE".into(),
                    "/ENTRY:entry".into(),
                    "/NODEFAULTLIB".into(),
                    format!("/OUT:{}", out.display()),
                ];
                if fixed {
                    args.insert(4, "/FIXED".into());
                }
                args.extend(extra.iter().map(|s| (*s).to_owned()));
                args.push(work.object("entry").to_string_lossy().into_owned());
                args.push(work.object("answer").to_string_lossy().into_owned());
                let owned: Vec<&str> = args.iter().map(String::as_str).collect();
                let (code, msg) = run(&program, &owned, &log);
                (code, msg, out)
            };

        // Plain & bare /DRIVER under /SUBSYSTEM:NATIVE must NOT set 0x2000 or 0x4000.
        for (tag, extra) in
            [(format!("nat-plain-{who}"), &[][..]), (format!("nat-bare-{who}"), &["/DRIVER"][..])]
        {
            let (code, msg, out) = link_native(&tag, extra, true);
            assert_eq!(code, Some(0), "{who}: {tag} failed: {msg}");
            assert_eq!(file_characteristics(&out) & UP_SYSTEM_ONLY, 0, "{who}: {tag}");
            assert_eq!(dll_characteristics(&out) & WDM_DRIVER, 0, "{who}: {tag}");
        }

        // Accepted /DRIVER:WDM and combined UPONLY+WDM forms.
        let accepted: Vec<(String, Vec<&str>, bool, bool, bool, u32)> = vec![
            (format!("nat-wdm-upper-{who}"), vec!["/DRIVER:WDM"], true, false, true, 0x1000),
            (format!("nat-wdm-lower-{who}"), vec!["/DRIVER:wdm"], true, false, true, 0x1000),
            (format!("nat-wdm-nofixed-{who}"), vec!["/DRIVER:WDM"], false, false, true, 0x1000),
            (format!("nat-up-wdm-{who}"), vec!["/DRIVER:UPONLY,WDM"], true, true, true, 0x1000),
            (format!("nat-wdm-up-{who}"), vec!["/DRIVER:WDM,UPONLY"], true, true, true, 0x1000),
            (
                format!("nat-sep-up-wdm-{who}"),
                vec!["/DRIVER:UPONLY", "/DRIVER:WDM"],
                true,
                true,
                true,
                0x1000,
            ),
            (
                format!("nat-sep-wdm-up-{who}"),
                vec!["/DRIVER:WDM", "/DRIVER:UPONLY"],
                true,
                true,
                true,
                0x1000,
            ),
            (
                format!("nat-wdm-align-{who}"),
                vec!["/DRIVER:WDM", "/ALIGN:0x2000"],
                true,
                false,
                true,
                0x2000,
            ),
            (format!("nat-wdm-rsp-{who}"), vec![rsp_arg.as_str()], true, false, true, 0x1000),
        ];
        for (tag, extra, fixed, want_up, want_wdm, want_align) in accepted {
            let (code, msg, out) = link_native(&tag, &extra, fixed);
            assert_eq!(code, Some(0), "{who}: {tag} failed: {msg}");
            let fc = file_characteristics(&out);
            let dc = dll_characteristics(&out);
            assert_eq!(
                fc & UP_SYSTEM_ONLY != 0,
                want_up,
                "{who}: {tag}: unexpected UP_SYSTEM_ONLY ({fc:#06x})"
            );
            assert_eq!(
                dc & WDM_DRIVER != 0,
                want_wdm,
                "{who}: {tag}: unexpected WDM_DRIVER ({dc:#06x})"
            );
            assert_eq!(load(&out).0.section_alignment, want_align, "{who}: {tag}: align");
        }

        // Invalid combinations must be rejected with no image written.
        for (tag, spec) in [
            (format!("nat-bad-combo-{who}"), "/DRIVER:WDM,NOFLOAT"),
            (format!("nat-bad-trail-{who}"), "/DRIVER:WDM,"),
            (format!("nat-bad-up-trail-{who}"), "/DRIVER:UPONLY,"),
        ] {
            let (code, msg, out) = link_native(&tag, &[spec], true);
            assert_eq!(code, Some(1), "{who}: {spec} was unexpectedly accepted: {msg}");
            assert!(!out.exists(), "{who}: {spec} left an image behind");
        }
    }

    // /SUBSYSTEM:NATIVE /DLL /DRIVER:WDM sets 0x2000 in DllCharacteristics.
    let Some(dll_work) = common::work(&tools, "impliblink") else { return };
    for (who, program) in mold_and_lld(&tools) {
        let tag = format!("nat-wdm-dll-{who}");
        let log = dll_work.dir.join(format!("{tag}.log"));
        let dll = dll_work.dir.join(format!("{tag}.dll"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:NATIVE".into(),
            "/NODEFAULTLIB".into(),
            "/ENTRY:dllentry".into(),
            "/DLL".into(),
            "/EXPORT:answer".into(),
            "/DRIVER:WDM".into(),
            format!("/IMPLIB:{}.lib", dll_work.dir.join(&tag).display()),
            format!("/OUT:{}", dll.display()),
            dll_work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, msg) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who}: native /DLL /DRIVER:WDM failed: {msg}");
        let dc = dll_characteristics(&dll);
        assert_eq!(
            dc & WDM_DRIVER,
            WDM_DRIVER,
            "{who}: native /DLL /DRIVER:WDM missing WDM_DRIVER ({dc:#06x})"
        );
    }
}

#[test]
fn driver_uponly_sets_up_system_only_in_file_header_and_runs() {
    const UP_SYSTEM_ONLY: u16 = 0x4000;
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "rel32") else { return };
    let rsp = work.dir.join("uponly.rsp");
    std::fs::write(&rsp, "/DRIVER:UPONLY\n").unwrap();
    let rsp_arg = format!("@{}", rsp.display());
    for (who, program) in mold_and_lld(&tools) {
        // Plain and bare /DRIVER must NOT set IMAGE_FILE_UP_SYSTEM_ONLY.
        for (tag, extra) in
            [(format!("plain-{who}"), &[][..]), (format!("bare-{who}"), &["/DRIVER"][..])]
        {
            let (code, message) = link_exe(&program, &work, &tag, extra, true);
            assert_eq!(code, Some(0), "{who}: {tag} failed: {message}");
            let image = work.dir.join(format!("{tag}.exe"));
            assert_eq!(
                file_characteristics(&image) & UP_SYSTEM_ONLY,
                0,
                "{who}: {tag} unexpectedly set IMAGE_FILE_UP_SYSTEM_ONLY ({:#06x})",
                file_characteristics(&image)
            );
            assert_eq!(run_image(&image), Some(42), "{who}: {tag} did not return 42");
        }
        // /DRIVER:UPONLY in uppercase, lowercase, hyphen, and via response file,
        // both with and without /FIXED, must set IMAGE_FILE_UP_SYSTEM_ONLY (0x4000).
        for (spec, fixed, tag) in [
            ("/DRIVER:UPONLY", true, format!("uponly-upper-fixed-{who}")),
            ("/DRIVER:uponly", true, format!("uponly-lower-fixed-{who}")),
            ("-DRIVER:UPONLY", true, format!("uponly-dash-fixed-{who}")),
            (rsp_arg.as_str(), true, format!("uponly-rsp-fixed-{who}")),
            ("/DRIVER:UPONLY", false, format!("uponly-nofixed-{who}")),
        ] {
            let (code, message) = link_exe(&program, &work, &tag, &[spec], fixed);
            assert_eq!(code, Some(0), "{who}: {spec} was refused: {message}");
            let image = work.dir.join(format!("{tag}.exe"));
            let ch = file_characteristics(&image);
            assert_eq!(
                ch & UP_SYSTEM_ONLY,
                UP_SYSTEM_ONLY,
                "{who}: {spec} (fixed={fixed}) missing IMAGE_FILE_UP_SYSTEM_ONLY: {ch:#06x}"
            );
            assert_eq!(run_image(&image), Some(42), "{who}: {spec} left an unrunnable image");
        }
    }
}

#[test]
fn driver_uponly_dll_sets_up_system_only_and_answers_consumer() {
    const UP_SYSTEM_ONLY: u16 = 0x4000;
    const IMAGE_FILE_DLL: u16 = 0x2000;
    let Some(tools) = tools() else { return };
    let Some(work) = work(&tools, "impliblink") else { return };
    let Some(lld) = tools.lld_link.clone() else { return };
    for (who, program) in mold_and_lld(&tools) {
        let tag = format!("uponly-dll-{who}");
        let log = work.dir.join(format!("{tag}.log"));
        let args: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/NODEFAULTLIB".into(),
            "/ENTRY:dllentry".into(),
            "/DLL".into(),
            "/EXPORT:answer".into(),
            "/DRIVER:UPONLY".into(),
            format!("/IMPLIB:{}.lib", work.dir.join(&tag).display()),
            format!("/OUT:{}.dll", work.dir.join(&tag).display()),
            work.object("answer").to_string_lossy().into_owned(),
        ];
        let owned: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(&program, &owned, &log);
        assert_eq!(code, Some(0), "{who}: /DRIVER:UPONLY DLL failed: {message}");
        let dll = work.dir.join(format!("{tag}.dll"));
        let ch = file_characteristics(&dll);
        assert_eq!(
            ch & (UP_SYSTEM_ONLY | IMAGE_FILE_DLL),
            UP_SYSTEM_ONLY | IMAGE_FILE_DLL,
            "{who}: /DRIVER:UPONLY DLL characteristics wrong: {ch:#06x}"
        );
        let exe = work.dir.join(format!("{tag}-use.exe"));
        let use_log = work.dir.join(format!("{tag}-use.log"));
        let cargs: Vec<String> = vec![
            "/MACHINE:X64".into(),
            "/SUBSYSTEM:CONSOLE".into(),
            "/ENTRY:entry".into(),
            "/NODEFAULTLIB".into(),
            format!("/OUT:{}", exe.display()),
            work.object("consumer").to_string_lossy().into_owned(),
            work.dir.join(format!("{tag}.lib")).to_string_lossy().into_owned(),
        ];
        let consumer: Vec<&str> = cargs.iter().map(String::as_str).collect();
        let (code, message) = run(&lld, &consumer, &use_log);
        assert_eq!(code, Some(0), "{who}: the consumer did not link: {message}");
        assert_eq!(run_image(&exe), Some(42), "{who}: the consumer did not run");
    }
}
