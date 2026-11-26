//! `/OPT:ICF`: the linker folds COMDAT groups whose bytes and references
//! match, and the folded name keeps answering at the survivor. The reference
//! measurements (段階4-ICF1) pinned the rule to `lld-link`'s: two inline
//! functions of different names and identical bodies fold under `/OPT:ICF`
//! and under the default, `/OPT:NOICF` keeps both copies, and `/DEBUG` moves
//! the default off exactly as it does for `/OPT:REF`.

mod common;

use common::{link_ours_optioned, link_reference_optioned, tools, work};

/// How many times `mov eax, 42; ret` -- the whole body of both twins --
/// stands in the image.
fn bodies(image: &[u8]) -> usize {
    const NEEDLE: [u8; 6] = [0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3];
    image.windows(NEEDLE.len()).filter(|w| *w == NEEDLE).count()
}

#[test]
fn identical_comdat_groups_fold_only_when_asked_or_by_default() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "icf") else {
        eprintln!("skipped: the folding fixtures could not be assembled");
        return;
    };
    let inputs = [work.object("entry").clone(), work.object("a").clone(), work.object("b").clone()];
    let inputs: Vec<&std::path::Path> = inputs.iter().map(std::path::Path::new).collect();

    // (extra options, copies expected). The default folds -- measured against
    // `lld-link`, which folds with no `/OPT` flag at all -- and `/DEBUG` alone
    // keeps both copies, the same default exception `/OPT:REF` follows.
    let cases: [(&[&str], usize); 4] =
        [(&["/OPT:NOICF"], 2), (&["/OPT:ICF"], 1), (&[], 1), (&["/DEBUG"], 2)];
    for (extra, want) in cases {
        let out = work.dir.join(format!(
            "icf-{}.exe",
            if extra.is_empty() {
                "default".to_string()
            } else {
                extra.join("_").replace(['/', ':'], "-")
            }
        ));
        let mut options: Vec<&str> = Vec::new();
        options.extend(extra);
        link_ours_optioned(&work, &out, &options, &inputs);
        let image = std::fs::read(&out).expect("the image");
        assert_eq!(
            bodies(&image),
            want,
            "ours with {extra:?} kept {} copies of the twin body",
            bodies(&image)
        );
        assert_eq!(
            common::run_image(&out),
            Some(84),
            "ours with {extra:?} no longer adds both calls"
        );
        if tools.lld_link.is_some() {
            let ref_out = out.with_file_name("icf-lld.exe");
            link_reference_optioned(&tools, &work, &ref_out, &options, &inputs);
            let reference = std::fs::read(&ref_out).expect("the reference image");
            assert_eq!(
                bodies(&reference),
                want,
                "`lld-link` with {extra:?} disagrees with the measured rule"
            );
            assert_eq!(common::run_image(&ref_out), Some(84));
        }
    }
}
