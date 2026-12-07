//! All ICF ignores address-significance metadata; safe ICF requires it.
mod common;

use std::path::Path;

use common::{link_ours_optioned, link_reference_optioned, run_image, tools, work};

fn bodies(image: &[u8]) -> usize {
    const NEEDLE: [u8; 6] = [0xb8, 0x2a, 0, 0, 0, 0xc3];
    image.windows(NEEDLE.len()).filter(|w| *w == NEEDLE).count()
}

#[test]
fn safe_icf_requires_addrsig_but_all_icf_does_not() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let work = work(&tools, "icf").expect("assemble the ICF fixtures");
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/coff/fixtures/icf");
    for addrsig in [false, true] {
        let flag = if addrsig { "-faddrsig" } else { "-fno-addrsig" };
        let objects: Vec<_> = ["a", "b"]
            .iter()
            .map(|stem| {
                let object = work.dir.join(format!("{stem}-{addrsig}.obj"));
                let source = fixture.join(format!("{stem}.cpp"));
                let log = work.dir.join(format!("{stem}-{addrsig}.log"));
                let (code, text) = common::run(
                    &tools.clang,
                    &[
                        "--target=x86_64-pc-windows-msvc",
                        "-c",
                        // At -O0 Clang marks direct callees address-significant.
                        // Optimize that metadata while retaining both COMDATs.
                        "-O1",
                        "-fno-inline",
                        flag,
                        source.to_str().unwrap(),
                        "-o",
                        object.to_str().unwrap(),
                    ],
                    &log,
                );
                assert_eq!(code, Some(0), "compile {source:?}: {text}");
                object
            })
            .collect();
        let entry = work.object("entry");
        let inputs = [entry.as_path(), objects[0].as_path(), objects[1].as_path()];
        for (index, (option, want)) in [
            ("/OPT:NOICF", 2),
            ("/OPT:ICF", 1),
            ("/OPT:ICF=2", 1),
            ("/OPT:SAFEICF", if addrsig { 1 } else { 2 }),
            ("/OPT:ICF,SAFEICF", if addrsig { 1 } else { 2 }),
            ("/OPT:SAFEICF,ICF", 1),
            ("/OPT:NOREF", 2),
        ]
        .into_iter()
        .enumerate()
        {
            let out = work.dir.join(format!("safeicf-{addrsig}-{index}.exe"));
            link_ours_optioned(&work, &out, &[option], &inputs);
            assert_eq!(bodies(&std::fs::read(&out).unwrap()), want, "{flag} {option}");
            assert_eq!(run_image(&out), Some(84), "{flag} {option}");
            if tools.lld_link.is_some() {
                let reference = out.with_file_name(format!("lld-{addrsig}-{index}.exe"));
                assert!(link_reference_optioned(&tools, &work, &reference, &[option], &inputs));
                assert_eq!(
                    bodies(&std::fs::read(&reference).unwrap()),
                    want,
                    "lld-link {flag} {option}"
                );
                assert_eq!(run_image(&reference), Some(84), "lld-link {flag} {option}");
            }
        }
    }
}
