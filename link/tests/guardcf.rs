//! Guard CF validates relocated load configurations, including `.00cfg`.
//! Hand-written zero flags still warn.

mod common;

use common::{Tools, load, run_image, tools, work};
use std::path::Path;
use std::process::Command;

const GUARD_CF_BIT: u16 = 0x4000;

/// mold-link on these arguments, answering with everything it printed.
/// The warnings are most of what this option is, so the text comes back.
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

/// The image's `DllCharacteristics`, read at its offset in the PE32+
/// optional header. The guard bit is the only thing this option changes
/// outside the messages.
fn dll_characteristics(image: &Path) -> u16 {
    let (_loaded, bytes) = load(image);
    let lfanew = u32::from_le_bytes([bytes[0x3c], bytes[0x3d], bytes[0x3e], bytes[0x3f]]) as usize;
    u16::from_le_bytes([bytes[lfanew + 24 + 70], bytes[lfanew + 24 + 71]])
}

/// The reference linker on the same arguments, answering with its text --
/// the parity here is about what it says as much as what it writes.
#[track_caller]
fn link_reference_text(
    tools: &Tools,
    out: &Path,
    extra: &[&str],
    inputs: &[&Path],
) -> Option<String> {
    let lld = tools.lld_link.as_ref()?;
    let mut command = Command::new(lld);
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
    Some(text)
}

#[test]
fn guard_cf_marks_the_image_and_warns_as_the_references_do() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no assembler found");
        return;
    };
    let Some(work) = work(&tools, "guardcf") else {
        eprintln!("skipped: could not prepare the work directory");
        return;
    };
    let answer = work.object("answer");
    let small = work.object("loadcfg");
    let large = work.object("loadcfgbig");
    let helpers = work.object("helpers");
    let cfgsec = work.object("cfgsec");
    let guard = ["/SUBSYSTEM:CONSOLE", "/ENTRY:answer", "/NODEFAULTLIB", "/GUARD:CF"];
    let flags_line = "GuardFlags not set correctly in '_load_config_used'";

    // A configuration of the old size and inputs with nothing to list:
    // `lld-link` names the flags field, touches nothing, and the bit goes
    // up. Measured on blobs whose table and count were wrong on purpose:
    // those fields stay unspoken while no unwind records are present.
    let ours = work.dir.join("ours_small.exe");
    let text = link_ours_text(&ours, &guard, &[&answer, &small]);
    assert!(text.contains(flags_line), "{text}");
    assert!(!text.contains("GuardCFFunctionTable"), "{text}");
    assert!(!text.contains("GuardCFFunctionCount"), "{text}");
    assert!(dll_characteristics(&ours) & GUARD_CF_BIT != 0, "the guard bit stayed down");
    assert_eq!(run_image(&ours), Some(42), "the guarded program");

    // No configuration at all: the reference says the well-known name by
    // itself, links anyway, and still sets the bit.
    let ours = work.dir.join("ours_missing.exe");
    let text = link_ours_text(&ours, &guard, &[&answer]);
    assert!(
        text.contains("Control Flow Guard is enabled but '_load_config_used' is missing"),
        "{text}"
    );
    assert!(dll_characteristics(&ours) & GUARD_CF_BIT != 0, "the guard bit stayed down");
    assert_eq!(run_image(&ours), Some(42), "the guarded program");

    // The CRT's modern size with nothing to list is still only the flags
    // line: measured, the reference does not edit the larger struct
    // either, so there is nothing stale about linking it.
    let ours = work.dir.join("ours_large.exe");
    let text = link_ours_text(&ours, &guard, &[&answer, &large]);
    assert!(text.contains(flags_line), "{text}");
    assert!(!text.contains("GuardCFFunctionTable"), "{text}");
    assert!(dll_characteristics(&ours) & GUARD_CF_BIT != 0, "the guard bit stayed down");
    assert_eq!(run_image(&ours), Some(42), "the guarded program");

    // The reference names the table and count as well once it has
    // functions to list -- measured: an entry in a C-compiled object
    // calls another and brings three lines, while the same helper left
    // unreferenced behind an assembly entry gets the flags line alone.
    // That listing arrives with the guard function collection, the unit
    // that also reads `.00cfg`; until then this linker pins the one line
    // here, so the divergence is at least a recorded one.
    let ours = work.dir.join("ours_unwind.exe");
    let text = link_ours_text(&ours, &guard, &[&answer, &small, &helpers]);
    assert!(text.contains(flags_line), "{text}");
    assert!(!text.contains("GuardCFFunctionTable"), "{text}");
    assert!(dll_characteristics(&ours) & GUARD_CF_BIT != 0, "the guard bit stayed down");
    assert_eq!(run_image(&ours), Some(42), "the guarded program");

    // A .00cfg section is accepted; the hand-written zero flags still warn.
    let ours = work.dir.join("ours_cfgsec.exe");
    let text = link_ours_text(&ours, &guard, &[&answer, &small, &cfgsec]);
    assert!(text.contains(flags_line), "{text}");
    assert!(dll_characteristics(&ours) & GUARD_CF_BIT != 0);
    assert_eq!(run_image(&ours), Some(42));

    // `/GUARD:NO` accepts, says nothing, and leaves the bit down.
    let ours = work.dir.join("ours_no.exe");
    let text = link_ours_text(
        &ours,
        &["/SUBSYSTEM:CONSOLE", "/ENTRY:answer", "/NODEFAULTLIB", "/GUARD:NO"],
        &[&answer, &small],
    );
    assert!(!text.contains("warning"), "{text}");
    assert!(dll_characteristics(&ours) & GUARD_CF_BIT == 0, "the bit rose without being asked");
    assert_eq!(run_image(&ours), Some(42), "the unguarded program");

    // The reference, same inputs: the same warnings in substance, the same
    // bit, the same working program.
    let reference = work.dir.join("lld_small.exe");
    let borrowed: Vec<&Path> = [answer.as_path(), small.as_path()].to_vec();
    match link_reference_text(&tools, &reference, &guard, &borrowed) {
        Some(text) => {
            assert!(text.contains(flags_line), "lld-link flags warning: {text}");
            assert!(!text.contains("GuardCFFunctionTable"), "lld-link: {text}");
            assert!(
                dll_characteristics(&reference) & GUARD_CF_BIT != 0,
                "the reference left its bit down"
            );
            assert_eq!(run_image(&reference), Some(42), "the reference's guarded program");
        }
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK)"),
    }
}
