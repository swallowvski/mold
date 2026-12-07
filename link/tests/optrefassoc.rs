//! Reachability includes the entire associative COMDAT component.
mod common;

use common::{link_ours_optioned, link_reference_optioned, run_image, tools, work};
use mold_coff::{coff::IMAGE_SYM_CLASS_STATIC, reader};
use std::{fs, process::Command};

fn check_association(grandchild: bool) {
    let tools = tools().expect("COFF clang is required");
    let work = work(&tools, "rel32").expect("assemble initial fixtures");
    // Put descendants before parents to also exercise layout propagation
    // independently of section order. Patch only the section-definition aux
    // records: the assembler cannot express a nested association directly.
    let source = if grandchild {
        ".section .rdata$g,\"dr\",discard,grandchild\n.globl grandchild\ngrandchild:\n .quad target_data\n\
         .section .rdata$c,\"dr\",discard,child\n.globl child\nchild:\n .quad 0\n\
         .section .text$p,\"xr\",discard,parent\n.globl parent\nparent:\n movl $42, %eax\n ret\n\
         .section .rdata$t,\"dr\",discard,target_data\n.globl target_data\ntarget_data:\n .quad 42\n\
         .text\n.globl entry\nentry:\n jmp parent\n"
    } else {
        ".section .text$c,\"xr\",discard,child_fn\n.globl child_fn\nchild_fn:\n movl $42, %eax\n ret\n\
         .section .rdata$p,\"dr\",discard,parent\n.globl parent\nparent:\n .quad 0\n\
         .text\n.globl entry\nentry:\n jmp child_fn\n"
    };
    let input = work.dir.join("assoc.s");
    let object_path = work.dir.join("assoc.obj");
    fs::write(&input, source).unwrap();
    let output = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(input)
        .arg("-o")
        .arg(&object_path)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let mut bytes = fs::read(&object_path).unwrap();
    let patches = {
        let object = reader::parse("assoc.obj", &bytes).unwrap();
        let associations: &[(&[u8], &[u8])] = if grandchild {
            &[(b".rdata$g", b".rdata$c"), (b".rdata$c", b".text$p")]
        } else {
            &[(b".text$c", b".rdata$p")]
        };
        associations
            .iter()
            .map(|&(child, parent)| {
                let child = object.sections.iter().position(|s| s.name == child).unwrap() + 1;
                let parent = object.sections.iter().position(|s| s.name == parent).unwrap() + 1;
                let symbol = object
                    .symbols
                    .iter()
                    .find(|s| {
                        s.record.storage_class == IMAGE_SYM_CLASS_STATIC
                            && s.record.section_number.get() as usize == child
                            && !s.aux.is_empty()
                    })
                    .unwrap();
                (symbol.index, parent as u16)
            })
            .collect::<Vec<_>>()
    };
    let symtab = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    for (index, parent) in patches {
        let aux = symtab + (index + 1) * 18;
        bytes[aux + 12..aux + 14].copy_from_slice(&parent.to_le_bytes());
        bytes[aux + 14] = 5; // IMAGE_COMDAT_SELECT_ASSOCIATIVE
    }
    fs::write(&object_path, &bytes).unwrap();
    let options = ["/OPT:REF", "/OPT:NOICF"];
    let ours = work.dir.join("mold.exe");
    link_ours_optioned(&work, &ours, &options, &[&object_path]);
    if grandchild {
        // LLD rejects nested associations as an invalid reference. Compare
        // execution with the equivalent flattened component, while mold above
        // must traverse the original two-level chain.
        let object = reader::parse("assoc.obj", &bytes).unwrap();
        let parent = object.sections.iter().position(|s| s.name == b".text$p").unwrap() + 1;
        let grandchild = object.sections.iter().position(|s| s.name == b".rdata$g").unwrap() + 1;
        let symbol = object
            .symbols
            .iter()
            .find(|s| {
                s.record.storage_class == IMAGE_SYM_CLASS_STATIC
                    && s.record.section_number.get() as usize == grandchild
                    && !s.aux.is_empty()
            })
            .unwrap();
        let aux = symtab + (symbol.index + 1) * 18;
        bytes[aux + 12..aux + 14].copy_from_slice(&(parent as u16).to_le_bytes());
        fs::write(&object_path, bytes).unwrap();
    }
    let reference = work.dir.join("lld.exe");
    let has_reference =
        link_reference_optioned(&tools, &work, &reference, &options, &[&object_path]);
    if cfg!(windows) {
        assert_eq!(run_image(&ours), Some(42));
        if has_reference {
            assert_eq!(run_image(&reference), Some(42));
        }
    }
}

#[test]
fn optref_walks_associative_grandchild_relocations() {
    check_association(true);
}

#[test]
fn optref_direct_reference_to_associative_child_keeps_component() {
    check_association(false);
}

#[test]
fn optref_keeps_associative_child_of_bss_comdat() {
    let tools = tools().expect("COFF clang is required");
    let work = work(&tools, "rel32").expect("assemble initial fixtures");
    let input = work.dir.join("bss-assoc.s");
    let object = work.dir.join("bss-assoc.obj");
    fs::write(
        &input,
        r#"
        .section .bss$registration,"bw",discard,registration
        .globl registration
        registration:
            .zero 1

        .section .CRT$XCA,"dr"
        initializer_begin:
            .quad 0
        .section .CRT$XCU,"dr",associative,registration
            .quad initialize
        .section .CRT$XCZ,"dr"
            .quad 0

        .text
        .globl entry
        entry:
            movq initializer_begin+8(%rip), %rax
            testq %rax, %rax
            je no_initializer
            jmp *%rax
        no_initializer:
            ret
        initialize:
            movl $42, %eax
            ret
        "#,
    )
    .unwrap();
    let output = Command::new(&tools.clang)
        .args(["--target=x86_64-pc-windows-msvc", "-c"])
        .arg(input)
        .arg("-o")
        .arg(&object)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let bytes = fs::read(&object).unwrap();
    let parsed = reader::parse("bss-assoc.obj", &bytes).unwrap();
    let bss = parsed.sections.iter().find(|section| section.name == b".bss$registration").unwrap();
    assert!(bss.contents.is_empty());
    assert_eq!(bss.record.size_of_raw_data.get(), 1);

    let options = ["/OPT:REF", "/OPT:NOICF", "/INCLUDE:registration"];
    let reference = work.dir.join("lld.exe");
    if link_reference_optioned(&tools, &work, &reference, &options, &[&object]) && cfg!(windows) {
        assert_eq!(run_image(&reference), Some(42));
    }
    let ours = work.dir.join("mold.exe");
    link_ours_optioned(&work, &ours, &options, &[&object]);
    let (loaded, bytes) = common::load(&ours);
    let initializers = loaded.section_bytes(&bytes, b".CRT");
    assert_ne!(&initializers[8..16], &[0; 8], "initializer pointer was dropped");
    if cfg!(windows) {
        assert_eq!(run_image(&ours), Some(42));
    }
}
