//! The options a real Cargo command line carries (3B measured them): none of
//! them may stop the link, and an unsaid `/ENTRY:` has to be answered the way
//! `lld-link` answers it.

mod common;

use common::{link_ours_entryless, link_reference_entryless, load, run_image, tools, work};

#[test]
fn an_unsaid_entry_point_follows_the_subsystem() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "entrydefault") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let starts = work.object("starts");
    let inputs = [starts.as_path()];

    // Console, with the option set a Cargo link brings along: none of these
    // may stop the link, and the entry has to be the CRT's console startup.
    let out = work.dir.join("console.exe");
    link_ours_entryless(
        &work,
        &out,
        &["/NXCOMPAT", "/DEBUG", "/OPT:REF,NOICF", "/NATVIS:x.natvis", "/PDBALTPATH:%_PDB%"],
        &inputs,
        false,
    );
    let (loaded, _) = load(&out);
    assert_eq!(run_image(&out), Some(42), "the console default entry ran wrong");
    let text = loaded.sections.iter().find(|s| s.0 == b".text").expect("no .text in the image");
    assert_eq!(loaded.entry_rva, text.1, "the entry is not the start of .text");

    // WINDOWS: the other name, which the fixture puts one instruction along.
    let gui = work.dir.join("gui.exe");
    link_ours_entryless(&work, &gui, &[], &inputs, true);
    let (gui_loaded, _) = load(&gui);
    let gui_text = gui_loaded.sections.iter().find(|s| s.0 == b".text").expect("no .text");
    assert_eq!(
        gui_loaded.entry_rva,
        gui_text.1 + 0x10,
        "the WINDOWS default entry is not `WinMainCRTStartup`"
    );

    // `lld-link` picks the same name for the same object.
    let reference = work.dir.join("ref-console.exe");
    let extra = ["/NXCOMPAT", "/DEBUG", "/OPT:REF,NOICF"];
    if link_reference_entryless(&tools, &work, &reference, &extra, &inputs, false) {
        let (reference_loaded, _) = load(&reference);
        assert_eq!(reference_loaded.entry_rva, loaded.entry_rva, "lld entered elsewhere");
    }
}

#[test]
fn nxcompat_no_clears_the_declaration_lld_clears() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "entrydefault") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let starts = work.object("starts");
    let inputs = [starts.as_path()];

    let on = work.dir.join("nx-on.exe");
    link_ours_entryless(&work, &on, &["/NXCOMPAT"], &inputs, false);
    let (on_loaded, _) = load(&on);

    let off = work.dir.join("nx-off.exe");
    link_ours_entryless(&work, &off, &["/NXCOMPAT:NO"], &inputs, false);
    let (off_loaded, _) = load(&off);

    // 0x100 is the DEP declaration. `lld-link` shows `0x8160` with the option
    // unsaid or on, and `0x8060` for `/NXCOMPAT:NO`.
    assert_eq!(on_loaded.dll_characteristics & 0x100, 0x100, "/NXCOMPAT must keep the bit");
    assert_eq!(off_loaded.dll_characteristics & 0x100, 0, "/NXCOMPAT:NO must clear the bit");

    let reference = work.dir.join("nx-ref.exe");
    let extra = ["/NXCOMPAT:NO"];
    if link_reference_entryless(&tools, &work, &reference, &extra, &inputs, false) {
        let (reference_loaded, _) = load(&reference);
        assert_eq!(
            reference_loaded.dll_characteristics, off_loaded.dll_characteristics,
            "lld's declaration differs after /NXCOMPAT:NO"
        );
    }
}
