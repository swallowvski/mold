//! Stage 2's `/MERGE:` check: a link can be asked to put one output section's
//! bytes inside another, and the result still has to run. The CRT asks for
//! this itself (`/MERGE:.rtc=.rdata` in `initsect.obj`), so the option is
//! measured against `lld-link` rather than guessed.

mod common;

use common::*;

fn names(loaded: &Loaded) -> Vec<String> {
    loaded.sections.iter().map(|s| String::from_utf8_lossy(&s.0).into_owned()).collect()
}

#[test]
fn a_merged_section_holds_both_and_names_only_one() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "merge") else {
        eprintln!("skipped: the merge fixtures could not be assembled");
        return;
    };
    let paths = [work.object("piece")];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    // Without the merge the image has the two sections the assembler made.
    let plain_out = work.dir.join("plain.exe");
    link_ours(&work, &plain_out, &inputs);
    let (plain, _) = load(&plain_out);
    let plain_names = names(&plain);
    assert!(
        plain_names.contains(&".text".to_string()) && plain_names.contains(&".data".to_string()),
        "sections: {plain_names:?}"
    );
    assert_eq!(run_image(&plain_out), Some(42), "the unmerged program did not run");

    // With it, one section holds both, and the program still reads its data.
    let out = work.dir.join("merged.exe");
    link_ours_optioned(&work, &out, &["/MERGE:.data=.text"], &inputs);
    assert_eq!(run_image(&out), Some(42), "the merged program did not run");
    let (merged, bytes) = load(&out);
    let merged_names = names(&merged);
    assert!(
        merged_names.contains(&".text".to_string()),
        "no .text after the merge: {merged_names:?}"
    );
    assert!(!merged_names.contains(&".data".to_string()), ".data survived: {merged_names:?}");

    // The data is still where the code reads it: the last four bytes of the
    // merged section are the value the object carried.
    let text = merged.sections.iter().find(|s| s.0 == b".text").unwrap();
    let at = merged
        .offset_of(text.1 + text.4 - 4)
        .unwrap_or_else(|| panic!("the end of .text is not in the file: {text:?}"));
    let value = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    assert_eq!(value, 21, "the merged section does not end with the data");

    // The reference linker, asked the same question.
    let ref_out = work.dir.join("merge-ref.exe");
    if link_reference_optioned(&tools, &work, &ref_out, &["/MERGE:.data=.text"], &inputs) {
        let (reference, _) = load(&ref_out);
        assert_eq!(names(&reference), merged_names, "lld names a different set of sections");
        assert_eq!(run_image(&ref_out), Some(42));
    }
}

#[test]
fn a_merge_naming_nothing_present_changes_nothing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "merge") else {
        eprintln!("skipped: the merge fixtures could not be assembled");
        return;
    };
    let paths = [work.object("piece")];
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    // A directive for a section this link does not have is nothing to do, not
    // an error and not an empty section.
    let out = work.dir.join("nothing.exe");
    link_ours_optioned(&work, &out, &["/MERGE:.never=.text"], &inputs);
    let (loaded, _) = load(&out);
    let merged_names = names(&loaded);
    assert!(
        !merged_names.contains(&".never".to_string()),
        "an empty merged section appeared: {merged_names:?}"
    );
    assert_eq!(run_image(&out), Some(42), "the program stopped running");
}
