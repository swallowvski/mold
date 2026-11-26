//! Stage 2's weak-external check: a symbol table can ask for a name and
//! name, in the same record, what to fall back on. Two spellings occur in
//! objects built on this machine, and both are checked against `lld-link`.

mod common;

use std::fs;

use common::*;
use mold_coff::coff::{FileHeader, IMAGE_SYM_CLASS_WEAK_EXTERNAL, SymbolRecord, record_from_bytes};

/// `.weak wanted`, as an assembler writes it: the object asks for `wanted`
/// and leaves a marker naming what it would fall back on, which lives in a
/// section of no kind. A definition elsewhere answers the name.
#[test]
fn a_weak_reference_is_answered_by_a_real_definition() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "weakext") else {
        eprintln!("skipped: the weak-external fixtures could not be assembled");
        return;
    };

    let out = work.dir.join("weakref.exe");
    link_ours(
        &work,
        &out,
        &[&work.object("entry"), &work.object("weakref"), &work.object("definewanted")],
    );
    assert_eq!(run_image(&out), Some(42), "the weak reference was not answered");

    let reference = work.dir.join("weakref-ref.exe");
    if link_reference(
        &tools,
        &work,
        &reference,
        &[&work.object("entry"), &work.object("weakref"), &work.object("definewanted")],
    ) {
        assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
    }
}

/// The same shape with nothing to answer it. Both `link.exe` and `lld-link`
/// produce an image whose call goes to RVA 0, which crashes when run; a link
/// that reports the name is the answer here, so this checks the message
/// rather than agreeing with a broken image.
#[test]
fn a_weak_reference_with_no_answer_is_named() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "weakext") else {
        eprintln!("skipped: the weak-external fixtures could not be assembled");
        return;
    };

    let out = work.dir.join("weaknone.exe");
    let text = link_ours_failing(&work, &out, &[&work.object("entry"), &work.object("weakref")]);
    assert!(text.contains("wanted"), "the message was: {text}");
    assert!(!out.exists(), "a failed link left an output file behind");
}

/// `cl.exe`'s spelling, which is what `libcmt.lib` uses: the auxiliary
/// record of the weak external names the alternate symbol by its index in
/// the same object's symbol table. This adds that pair to a real object
/// rather than describing it in prose, because the reader has to agree with
/// what `lld-link` does with the same bytes.
#[test]
fn a_weak_external_naming_its_alternate_answers_the_name() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "weakext") else {
        eprintln!("skipped: the weak-external fixtures could not be assembled");
        return;
    };

    let weak_obj = work.dir.join("weakalt.obj");
    add_weak_external(&work.object("provider"), &weak_obj, b"wanted", b"real");

    let out = work.dir.join("weakalt.exe");
    link_ours(&work, &out, &[&work.object("entry"), &weak_obj]);
    assert_eq!(run_image(&out), Some(42), "the alternate did not answer the weak name");

    let reference = work.dir.join("weakalt-ref.exe");
    if link_reference(&tools, &work, &reference, &[&work.object("entry"), &weak_obj]) {
        assert_eq!(run_image(&reference), Some(42), "the reference disagrees");
    }
}

/// Copies `from` and appends two symbol records to its symbol table: a weak
/// external named `weak`, whose auxiliary record points at the record of
/// `alternate` -- already in that table.
fn add_weak_external(from: &std::path::Path, to: &std::path::Path, weak: &[u8], alternate: &[u8]) {
    let bytes = fs::read(from).expect("the fixture object could not be read");
    let header = record_from_bytes::<FileHeader>(&bytes);
    let table = header.pointer_to_symbol_table.get() as usize;
    let count = header.number_of_symbols.get() as usize;
    assert_ne!(table, 0, "the fixture has no symbol table");

    // The reader numbers records the way the format does, counting the
    // auxiliary records that follow a symbol, which is what an index in an
    // auxiliary record refers to.
    let object = mold_coff::reader::parse("provider.obj", &bytes).expect("the fixture object");
    let Some(target) = object.symbols.iter().find(|sym| sym.name == alternate) else {
        panic!("{} does not define {}", from.display(), String::from_utf8_lossy(alternate));
    };
    let index = target.index as u32;

    let mut record = [0u8; 18];
    record[0..weak.len().min(8)].copy_from_slice(&weak[..weak.len().min(8)]);
    record[16] = IMAGE_SYM_CLASS_WEAK_EXTERNAL;
    record[17] = 1;
    let mut aux = [0u8; 18];
    aux[0..4].copy_from_slice(&index.to_le_bytes());

    let table_end = table + count * size_of::<SymbolRecord>();
    let mut out = bytes[..table_end].to_vec();
    out.extend_from_slice(&record);
    out.extend_from_slice(&aux);
    out.extend_from_slice(&bytes[table_end..]);

    // The count lives at a fixed offset of the file header, which is the
    // only number the copy has to change.
    out[12..16].copy_from_slice(&((count + 2) as u32).to_le_bytes());

    fs::write(to, &out).expect("the weak-external object could not be written");
}
