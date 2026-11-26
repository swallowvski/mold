//! Prints the CodeView of one object file: the subsection chain of `.debug$S`,
//! the records of the sections that hold symbol records (with the four-byte
//! fields named for the kinds we have to rewrite), and the section's
//! relocations mapped onto those fields. This is the tool that found the
//! `end`-field layout and the still unexplained site in 段階4-B-xxvii; it reads
//! through the same `mold_coff::pdb` functions the linker uses, so what it
//! prints is what the linker sees.
//!
//!     cargo run -p mold-coff --example inspect-cv -- path\to\one.obj
use mold_coff::coff::*;
use mold_coff::{pdb, reader};
use std::path::Path;

/// Fields, in bytes, after a record's kind word, for the kinds whose values the
/// linker has to know about. An empty list means the record is printed raw.
fn fields(kind: u16) -> &'static [(&'static str, usize)] {
    match kind {
        // Parent, end, and the local base are symbol indices into the module
        // stream; then the address (offset and section), the extent, flags and
        // the type index.
        0x1110 | 0x110f => &[
            ("parent", 4),
            ("end", 4),
            ("local", 4),
            ("symsize", 4),
            ("offset", 4),
            ("section", 2),
            ("length", 4),
            ("flags", 1),
            ("type", 4),
        ],
        0x0006 => &[("parent", 4)],
        // A thunk names the address of the function it jumps to: a section
        // relative offset and the section itself, which is what the
        // SECREL/SECTION pair relocates (measured in 段階4-B-xxvii).
        0x1012 => &[("parent", 4), ("offset", 4), ("section", 2), ("length", 4)],
        // A frame-pointer relative range: the frame slot, the procedure it
        // belongs to, and the variable handle.
        0x1142 => &[("frame offset", 4), ("parent", 4), ("var handle", 4)],
        0x1107 => &[
            ("frame size", 4),
            ("padding size", 4),
            ("prologue size", 4),
            ("epilogue size", 4),
            ("epilogue start", 4),
            ("frame pointer register", 2),
            ("flags", 2),
        ],
        0x113c => &[("compiler flags", 1), ("machine", 2), ("frontend", 2), ("backend", 2)],
        _ => &[],
    }
}

fn main() {
    let Some(arg) = std::env::args().nth(1) else {
        eprintln!("usage: inspect-cv <object>");
        std::process::exit(2);
    };
    let path = Path::new(&arg);
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            eprintln!("{arg}: {err}");
            std::process::exit(2);
        }
    };
    let object = match reader::parse(&arg, &bytes) {
        Ok(object) => object,
        Err(err) => {
            eprintln!("{arg}: {err}");
            std::process::exit(1);
        }
    };
    // The type section, reported through the same function the linker uses, so
    // a parse refusal is visible rather than silently dropping the types
    // (段階4-B-xxxiv).
    for section in object.sections.iter().filter(|sec| sec.name == b".debug$T") {
        match pdb::type_records(section.contents) {
            Ok(records) => {
                println!(".debug$T {} B: {} records", section.contents.len(), records.len());
                for (i, record) in records.iter().enumerate() {
                    let len = u16::from_le_bytes([record[0], record[1]]);
                    let kind = u16::from_le_bytes([record[2], record[3]]);
                    println!(
                        "  0x{:04x}: len={len} kind=0x{kind:04x} extent={}",
                        0x1000 + i,
                        record.len()
                    );
                }
            }
            Err(err) => println!(".debug$T {} B: refused: {err}", section.contents.len()),
        }
    }
    let Some(section) = object.sections.iter().find(|sec| sec.name == b".debug$S") else {
        println!("{arg}: no .debug$S section");
        return;
    };
    println!(
        "{arg}: .debug$S {} B, {} relocations",
        section.contents.len(),
        section.relocations.len()
    );
    println!("  source files named: {}", pdb::count_source_files(section.contents));
    let subs = match pdb::subsections(section.contents) {
        Ok(subs) => subs,
        Err(err) => {
            println!("  refused: {err}");
            return;
        }
    };
    for sub in subs.iter() {
        println!(
            "  subsection kind={:#04x} offset={} bytes={}",
            sub.kind,
            sub.offset,
            sub.bytes.len()
        );
    }
    // Copy as the linker does, keeping the map from source bytes to the copy.
    let mut column = Vec::new();
    let mut maps: Vec<(usize, usize, usize)> = Vec::new(); // subsection offset, from, to
    for sub in subs.iter().filter(|sub| sub.kind == CV_SECTION_SYMBOL_RECORDS) {
        let base = column.len();
        match pdb::copy_records(&mut column, sub.bytes) {
            Some(records) => {
                for record in records {
                    maps.push((sub.offset + record.from, record.to, record.len));
                }
                println!(
                    "  copied {} records from offset {} into {}..{}",
                    maps.iter().rev().count(),
                    sub.offset,
                    base,
                    column.len()
                );
            }
            None => println!("  subsection at {} does not walk as records", sub.offset),
        }
    }
    println!("  column {} B", column.len());
    // Records of the copy, with named fields.
    let mut records: Vec<(usize, usize, u16)> = Vec::new(); // (column offset, len, kind)
    let mut at = 0;
    while at + 4 <= column.len() {
        let len = u16::from_le_bytes([column[at], column[at + 1]]) as usize;
        let kind = u16::from_le_bytes([column[at + 2], column[at + 3]]);
        let body = at + 4;
        let mut named = Vec::new();
        let mut cursor = body;
        for (name, size) in fields(kind) {
            let value = match *size {
                1 => column[cursor] as u32,
                2 => u16::from_le_bytes([column[cursor], column[cursor + 1]]) as u32,
                _ => u32::from_le_bytes([
                    column[cursor],
                    column[cursor + 1],
                    column[cursor + 2],
                    column[cursor + 3],
                ]),
            };
            named.push(format!("{name}={value:#x}"));
            cursor += size;
        }
        println!("    rec {at:>5}: len={len:<5} kind={kind:#06x}  {}", named.join(" "));
        records.push((at, len, kind));
        if len < 2 || at + 2 + len > column.len() {
            break;
        }
        at += 2 + len;
    }
    // Relocations, mapped onto the copy: the record they land in and the field
    // at that position.
    for reloc in section.relocations {
        let where_ = reloc.virtual_address.get() as usize;
        let symbol = object.symbol_at(reloc.symbol_table_index.get() as usize);
        let name = symbol
            .map_or_else(|| "?".to_owned(), |sym| String::from_utf8_lossy(sym.name).into_owned());
        let mapped = maps.iter().find(|(from, _, len)| where_ >= *from && where_ < *from + *len);
        match mapped {
            Some((from, to, _)) => {
                let site = to + (where_ - from);
                let record = records
                    .iter()
                    .find(|(start, len, _)| *start + 2 <= site && site < *start + 2 + *len);
                let (at, kind) = record.map_or((0, 0), |&(start, _, kind)| (start, kind));
                let field = fields(kind)
                    .iter()
                    .scan(at + 4, |cursor, (name, size)| {
                        let from = *cursor;
                        *cursor += size;
                        Some((from, *cursor, *name))
                    })
                    .find(|(from, to, _)| *from <= site && site < *to)
                    .map_or_else(|| "?".to_owned(), |(_, _, name)| name.to_owned());
                println!(
                    "    reloc at {where_:>5}: kind={:#04x} symbol={name:<16} -> column {site:>5} (rec {at} kind {kind:#06x} field {field})",
                    reloc.symbol_type.get()
                );
            }
            None => println!(
                "    reloc at {where_:>5}: kind={:#04x} symbol={name:<16} -> not inside a copied record",
                reloc.symbol_type.get()
            ),
        }
    }
}
