//! A name that an earlier pass already answered must not pull a second member
//! out of another library. The real case: `libcmt.lib` and `libucrt.lib` both
//! hold a guard object defining `_guard_dispatch_icall`, and the search took
//! both, because the set of names answered so far was rebuilt for every pass
//! (段階4-LAZYDEFECT).

mod common;

use std::fs;

use common::*;

/// `movl $42, %eax; ret` -- the whole body of `answer`, counted in the image.
const ANSWER: &[u8] = &[0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3];

fn count(image: &[u8], pattern: &[u8]) -> usize {
    image.windows(pattern.len()).filter(|window| *window == pattern).count()
}

#[test]
fn a_name_already_answered_does_not_take_a_second_member() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "archive") else {
        eprintln!("skipped: the archive fixtures could not be assembled");
        return;
    };
    if tools.ar.is_none() {
        eprintln!("skipped: no archiver found (set MOLD_COFF_LLVM_AR to llvm-ar)");
        return;
    }

    // Two libraries offering the same name, each in its own member.
    let first = work.dir.join("first-member.obj");
    fs::copy(work.object("hidden"), &first).expect("copy the first member");
    let second = work.dir.join("second-member.obj");
    fs::copy(work.object("hidden"), &second).expect("copy the second member");
    let one = work.dir.join("first.lib");
    let other = work.dir.join("second.lib");
    assert!(archive(&tools, &one, &[&first]), "the first library failed");
    assert!(archive(&tools, &other, &[&second]), "the second library failed");

    // `entry` asks for `answer`, which only the libraries hold.
    let out = work.dir.join("dup.exe");
    link_ours(&work, &out, &[&work.object("entry"), &one, &other]);
    let image = fs::read(&out).expect("read the image");
    assert_eq!(
        count(&image, ANSWER),
        1,
        "the image holds the answer body more than once: a second member was taken"
    );

    // The reference linker makes the same decision on the same inputs.
    let reference = work.dir.join("dup-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("entry"), &one, &other]) {
        let image = fs::read(&reference).expect("read the reference image");
        assert_eq!(count(&image, ANSWER), 1, "lld-link took both members too");
    }
}
