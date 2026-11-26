//! The exception table has to be in address order, not name order: the loader
//! binary-searches `.pdata` by the function's address. Measured on a real Rust
//! program, a name-ordered table left 56 of 2023 records out of place and a
//! panic escaped its handler (exit 0xE06D7363 where `lld-link` exits 101).

mod common;

use common::{link_ours, load, run_image, tools, unwind_records, work};

#[test]
fn the_exception_records_are_written_in_address_order() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "unwindorder") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let two = work.object("two");
    let inputs = [two.as_path()];

    let out = work.dir.join("unwind.exe");
    link_ours(&work, &out, &inputs);
    assert_eq!(run_image(&out), Some(42), "the program did not run");

    let (loaded, bytes) = load(&out);
    let records = unwind_records(&loaded, &bytes);
    assert_eq!(records.len(), 2, "the two records did not survive: {records:?}");
    assert!(
        records.windows(2).all(|pair| pair[0].0 < pair[1].0),
        ".pdata is not in ascending address order: {records:?}"
    );
    // `zzz_fn` sits at the start of `.text` and `aaa_fn` 16 bytes along, so the
    // pair must read (0, 16). Ordering the group by piece name would write the
    // opposite -- `.pdata$aaa` sorts before `.pdata$zzz`.
    assert_eq!(
        records.iter().map(|r| r.0).collect::<Vec<_>>(),
        vec![0, 16],
        "the records are not the pair in address order"
    );
}
