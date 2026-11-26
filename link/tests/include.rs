//! Stage 2's `/INCLUDE:` check: a link can be told to ask for a name that no
//! object refers to, and that alone has to pull the member which defines it
//! out of a library. The CRT uses this for its thread-local support
//! (`/INCLUDE:_tls_used` in `libvcruntime.lib(threads.obj)`).

mod common;

use common::*;

const MARK: &[u8] = b"ANCHOR-PULLED";

#[test]
fn a_forced_reference_pulls_the_member_that_answers_it() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "include") else {
        eprintln!("skipped: the include fixtures could not be assembled");
        return;
    };
    let lib = work.dir.join("anchor.lib");
    assert!(
        archive(&tools, &lib, &[&work.object("anchor")]),
        "the test library could not be built"
    );

    // Nothing in `asking.obj` refers to `anchor`; its `.drectve` section does
    // the asking.
    let out = work.dir.join("forced.exe");
    let inputs = [work.object("asking").clone(), lib.clone()];
    let inputs: Vec<&std::path::Path> = inputs.iter().map(std::path::PathBuf::as_path).collect();
    link_ours(&work, &out, &inputs);
    let (loaded, bytes) = load(&out);
    assert!(
        holds_pattern(&bytes, MARK),
        "the forced reference did not pull its member: {:?}",
        loaded
            .sections
            .iter()
            .map(|s| String::from_utf8_lossy(&s.0).into_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(run_image(&out), Some(42), "the program did not run");

    // The reference is asked once: a second pass must not take the member
    // again, which would be a duplicate definition.
    let again = work.dir.join("forced-twice.exe");
    let inputs2 = [work.object("asking").clone(), work.object("anchor").clone(), lib.clone()];
    let inputs2: Vec<&std::path::Path> = inputs2.iter().map(std::path::PathBuf::as_path).collect();
    let log = link_ours_extra(&work, &again, &[], &inputs2);
    assert!(
        !log.contains("duplicate symbol") && !log.contains("fatal"),
        "an already-defined forced name was asked again: {log}"
    );

    // The reference linker agrees on both halves.
    let reference = work.dir.join("forced-ref.exe");
    if link_reference(&tools, &work, &reference, &inputs) {
        let (ref_loaded, ref_bytes) = load(&reference);
        assert!(holds_pattern(&ref_bytes, MARK), "lld did not pull it either: {ref_loaded:?}");
        assert_eq!(run_image(&reference), Some(42));
    }
}

#[test]
fn nothing_is_pulled_without_the_directive() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "include") else {
        eprintln!("skipped: the include fixtures could not be assembled");
        return;
    };
    let lib = work.dir.join("anchor2.lib");
    assert!(
        archive(&tools, &lib, &[&work.object("anchor")]),
        "the test library could not be built"
    );

    // `quiet.s` carries no `.drectve` at all, so the member stays in the
    // library: a library is not a basket the linker raids without being asked.
    let out = work.dir.join("quiet.exe");
    let inputs = [work.object("quiet").clone(), lib.clone()];
    let inputs: Vec<&std::path::Path> = inputs.iter().map(std::path::PathBuf::as_path).collect();
    link_ours(&work, &out, &inputs);
    let (loaded, bytes) = load(&out);
    assert!(
        !holds_pattern(&bytes, MARK),
        "a member was pulled with nothing asking: {:?}",
        loaded
            .sections
            .iter()
            .map(|s| String::from_utf8_lossy(&s.0).into_owned())
            .collect::<Vec<_>>()
    );
    assert_eq!(run_image(&out), Some(42), "the quiet program did not run");

    // A forced name nobody answers is reported by name rather than quietly
    // dropped: the directive was the only reason the name was asked for.
    let asked_alone = work.dir.join("unanswered.exe");
    let only_object = [work.object("asking").clone()];
    let only_object: Vec<&std::path::Path> =
        only_object.iter().map(std::path::PathBuf::as_path).collect();
    let log = link_ours_extra(&work, &asked_alone, &[], &only_object);
    assert!(log.contains("anchor"), "an unanswered forced reference was not named: {log}");
    assert!(!asked_alone.exists(), "the link pretended to succeed: {log}");
}
