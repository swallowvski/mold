//! `/LTCG` and the `/INCREMENTAL` warning (`COFF-TEST coff-options-ltcg.sh`).
//! Whole-program code generation is not what this linker does, but both
//! references take the request and produce the plain image -- `lld-link` in
//! silence -- so the option may not stop a build that passes it. And the
//! warning a bare `/INCREMENTAL` earns belongs to the request that stands at
//! the end of the command line: a later `/INCREMENTAL:NO` withdraws it, and
//! the references say nothing then.

mod common;

use common::{options, run, run_image, tools, work};
use std::path::Path;

/// The optional-header fields the report reads: `DllCharacteristics`,
/// `SizeOfImage`, and the debug data directory -- everything an LTCG
/// implementation would be tempted to add.
fn fields(path: &Path) -> (u16, u32, u32, u32) {
    let bytes = std::fs::read(path).expect("the image");
    let opt = u32::from_le_bytes(bytes[0x3C..0x40].try_into().expect("e_lfanew")) as usize + 24;
    let at = |offset: usize| {
        u32::from_le_bytes(bytes[opt + offset..opt + offset + 4].try_into().expect("field"))
    };
    (u16::try_from(at(70) & 0xffff).expect("DllCharacteristics"), at(56), at(160), at(164))
}

#[test]
fn the_code_generation_options_leave_the_image_as_it_was() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let inputs = [work.object("entry"), work.object("answer")];

    let baseline = work.dir.join("plain.exe");
    let mut args = options(&baseline);
    for input in &inputs {
        args.push(input.to_string_lossy().into_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(ours, &args, &work.dir.join("plain.log"));
    assert_eq!(code, Some(0), "the plain link broke: {message}");
    let want = fields(&baseline);

    for option in ["/LTCG", "/LTCG:OFF"] {
        let name = option.trim_start_matches("/LTCG").replace(':', "-");
        let out = work.dir.join(format!("ltcg{name}.exe"));
        let mut args = options(&out);
        args.push(option.to_owned());
        for input in &inputs {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(ours, &args, &work.dir.join("ltcg.log"));
        assert_eq!(code, Some(0), "mold refused `{option}`: {message}");
        assert_eq!(fields(&out), want, "`{option}` changed the image fields");
        assert_eq!(run_image(&out), Some(42), "the `{option}` image does not run");
    }

    // The shape a Chromium/MSBuild link writes: LTCG with the incremental
    // request withdrawn.
    let out = work.dir.join("ltcg-incno.exe");
    let mut args = options(&out);
    args.push("/LTCG".to_owned());
    args.push("/INCREMENTAL:NO".to_owned());
    for input in &inputs {
        args.push(input.to_string_lossy().into_owned());
    }
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(ours, &args, &work.dir.join("ltcg-incno.log"));
    assert_eq!(code, Some(0), "mold refused `/LTCG /INCREMENTAL:NO`: {message}");
    assert_eq!(fields(&out), want, "`/LTCG /INCREMENTAL:NO` changed the image");
    assert_eq!(run_image(&out), Some(42), "the `/LTCG /INCREMENTAL:NO` image does not run");

    // The reference's side of the same line, recorded: same exit, same
    // fields, image runs.
    if let Some(lld) = tools.lld_link.as_ref() {
        for option in ["/LTCG", "/LTCG:OFF"] {
            let out = work.dir.join(format!(
                "ltcg{}-lld.exe",
                option.trim_start_matches("/LTCG").replace(':', "")
            ));
            let mut args = options(&out);
            args.push(option.to_owned());
            for input in &inputs {
                args.push(input.to_string_lossy().into_owned());
            }
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (code, message) = run(lld, &args, &work.dir.join("ltcg-lld.log"));
            assert_eq!(code, Some(0), "the reference refused `{option}`: {message}");
            assert_eq!(fields(&out), want, "the reference changed fields for `{option}`");
        }
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}

#[test]
fn a_cancelled_incremental_request_links_in_silence() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the rel32 fixtures could not be assembled");
        return;
    };
    let ours = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let inputs = [work.object("entry"), work.object("answer")];

    let link = |program: &Path, extra: &[&str], out: &Path, log: &Path| -> (Option<i32>, String) {
        let mut args = options(out);
        for option in extra {
            args.push((*option).to_owned());
        }
        for input in &inputs {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run(program, &args, log)
    };

    // Asked then withdrawn: exit 0, image runs, and not one word said --
    // `lld-link` and `link.exe` are both silent on this order.
    let (code, message) = link(
        ours,
        &["/INCREMENTAL", "/INCREMENTAL:NO"],
        &work.dir.join("cancel.exe"),
        &work.dir.join("cancel.log"),
    );
    assert_eq!(code, Some(0), "the cancelled request was refused: {message}");
    assert_eq!(message.trim(), "", "the cancelled request still warned: {message}");
    assert_eq!(run_image(&work.dir.join("cancel.exe")), Some(42), "cancel.exe does not run");

    // Withdrawn then asked again: the standing request earns the warning.
    let (code, message) = link(
        ours,
        &["/INCREMENTAL:NO", "/INCREMENTAL"],
        &work.dir.join("warnlast.exe"),
        &work.dir.join("warnlast.log"),
    );
    assert_eq!(code, Some(0), "the standing request was refused: {message}");
    assert!(
        message.contains("ignoring '/incremental' because REF is enabled"),
        "the standing request said nothing: {message}"
    );

    if let Some(lld) = tools.lld_link.as_ref() {
        let (code, message) = link(
            lld,
            &["/INCREMENTAL", "/INCREMENTAL:NO"],
            &work.dir.join("cancel-lld.exe"),
            &work.dir.join("cancel-lld.log"),
        );
        assert_eq!(code, Some(0), "the reference refused the cancelled request");
        assert_eq!(message.trim(), "", "the reference warned on the cancelled request: {message}");
    } else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
    }
}
