//! Prints the relocations of every section of a member, with the symbol each
//! one names. The COFF object model attaches relocations to sections, so this
//! is how to see whether a reference the linker should ask about is actually
//! readable: an archive member whose `.xdata` names an imported function, for
//! instance, only counts as a request if the relocation and its symbol record
//! can both be found.
//!
//! Run: `cargo run -p mold-coff --example inspect-relocs -- <file.obj|file.lib> <needle>`

use mold_coff::{archive::Archive, reader, relocate};
use std::fs;
use std::io;

fn main() -> io::Result<()> {
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: inspect-relocs <file.obj|file.lib> [needle]");
        return Ok(());
    };
    let needle = args.next().unwrap_or_default();
    let bytes = fs::read(&path)?;

    if path.ends_with(".obj") {
        dump(&path, &bytes, &needle);
        return Ok(());
    }

    let archive = match Archive::parse(&path, &bytes) {
        Ok(archive) => archive,
        Err(err) => {
            eprintln!("{path}: refused: {err}");
            return Ok(());
        }
    };
    println!(
        "{path}: {} members, {} objects, {} import stubs",
        archive.members.len(),
        archive.objects().count(),
        archive.members.iter().filter(|m| m.is_import).count()
    );
    for member in archive.objects() {
        let name = String::from_utf8_lossy(&member.name).into_owned();
        if !needle.is_empty() && !name.contains(&needle) {
            continue;
        }
        dump(&name, member.data, "");
    }
    Ok(())
}

/// One member's sections, and every relocation with the name it refers to.
fn dump(label: &str, data: &[u8], _needle: &str) {
    let object = match reader::parse(label, data) {
        Ok(object) => object,
        Err(err) => {
            println!("--- {label}: refused: {err}");
            return;
        }
    };
    println!("--- {label}: {} sections", object.sections.len());
    for section in &object.sections {
        println!(
            "  {} chars={:08x} relocations={}",
            String::from_utf8_lossy(section.name),
            section.record.characteristics.get(),
            section.relocations.len()
        );
        for reloc in section.relocations {
            let kind = reloc.symbol_type.get();
            let kind_name = relocate::type_name(kind).unwrap_or("?");
            let index = reloc.symbol_table_index.get() as usize;
            match object.symbol_at(index) {
                Some(sym) => println!(
                    "    {:#08x} {kind_name} ({kind:#x}) -> {} [storage {}, section {}]",
                    reloc.virtual_address.get(),
                    String::from_utf8_lossy(sym.name),
                    sym.record.storage_class,
                    sym.record.section_number.get()
                ),
                None => println!(
                    "    {:#08x} {kind_name} ({kind:#x}) -> symbol record {index} not found",
                    reloc.virtual_address.get()
                ),
            }
        }
    }
}
