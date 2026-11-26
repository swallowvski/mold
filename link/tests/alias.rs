//! Stage 2's alias check: `/ALTERNATENAME:A=B` lets a name the program asks
//! for be answered by another name. Three places declare it -- the command
//! line, a positional object's `.drectve`, and a library member's `.drectve`
//! (the shape the CRT uses) -- and `lld-link` agrees on all three.

mod common;

use common::*;

#[test]
fn a_name_the_command_line_aliases_is_answered_by_the_other_name() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "alias") else {
        eprintln!("skipped: the alias fixtures could not be assembled");
        return;
    };

    // `entry.obj` asks for `wanted`, which nothing defines. The library
    // defines `real`, and the option says the two names are one name.
    let provider = work.dir.join("provider-option.lib");
    assert!(archive(&tools, &provider, &[&work.object("provider")]), "provider lib failed");

    let extra = ["/ALTERNATENAME:wanted=real"];
    let out = work.dir.join("alias-option.exe");
    link_ours_optioned(&work, &out, &extra, &[&work.object("entry"), &provider]);
    assert_eq!(run_image(&out), Some(42), "the aliased call did not link");

    let reference = work.dir.join("alias-option-ref.exe");
    if link_reference_optioned(
        &tools,
        &work,
        &reference,
        &extra,
        &[&work.object("entry"), &provider],
    ) {
        assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
    }
}

#[test]
fn an_object_declares_the_alias_in_its_own_directives() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "alias") else {
        eprintln!("skipped: the alias fixtures could not be assembled");
        return;
    };
    let provider = work.dir.join("provider-object.lib");
    assert!(archive(&tools, &provider, &[&work.object("provider")]), "provider lib failed");

    // No option here: the object carries the promise itself.
    let out = work.dir.join("alias-object.exe");
    link_ours(&work, &out, &[&work.object("declaring_entry"), &provider]);
    assert_eq!(run_image(&out), Some(42), "the object's directive was not honoured");

    let reference = work.dir.join("alias-object-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("declaring_entry"), &provider]) {
        assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
    }
}

#[test]
fn a_library_members_directive_answers_a_name_the_link_needed() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "alias") else {
        eprintln!("skipped: the alias fixtures could not be assembled");
        return;
    };

    // The CRT's shape: the entry needs `anchor`, which takes the member that
    // carries the directive, and the directive is what answers `wanted`.
    let declarer = work.dir.join("declarer.lib");
    let provider = work.dir.join("provider-member.lib");
    assert!(archive(&tools, &declarer, &[&work.object("declarer")]), "declarer lib failed");
    assert!(archive(&tools, &provider, &[&work.object("provider")]), "provider lib failed");

    let out = work.dir.join("alias-member.exe");
    link_ours(&work, &out, &[&work.object("needing_anchor"), &declarer, &provider]);
    assert_eq!(run_image(&out), Some(42), "the member's directive did not answer the name");

    let reference = work.dir.join("alias-member-ref.exe");
    if link_reference(
        &tools,
        &work,
        &reference,
        &[&work.object("needing_anchor"), &declarer, &provider],
    ) {
        assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
    }
}

#[test]
fn an_alias_that_points_at_nothing_leaves_the_name_unanswered() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "alias") else {
        eprintln!("skipped: the alias fixtures could not be assembled");
        return;
    };

    // A promise cannot invent code. With no `real` anywhere, the link still
    // fails, and the name it reports is one the user can look for.
    let out = work.dir.join("alias-nothing.exe");
    let text = link_ours_failing(&work, &out, &[&work.object("declaring_entry")]);
    assert!(text.contains("undefined symbol"), "the message was: {text}");
    assert!(!out.exists(), "a failed link left an output file behind");
}
