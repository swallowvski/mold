// Prints each `.llvm_addrsig` entry of a COFF object and what it names,
// the way `lld-link`'s `findKeepUniqueSections` reads it (段階4-ICF1).
use mold_coff::reader;

fn main() {
    let path = std::env::args().nth(1).expect("usage: inspect-addrsig FILE");
    let bytes = std::fs::read(&path).expect("read");
    let object = reader::parse(&path, &bytes).expect("parse");
    let Some(section) = object
        .sections
        .iter()
        .find(|s| s.name.split(|&b| b == b'$').next().unwrap_or(s.name) == b".llvm_addrsig")
    else {
        println!("no .llvm_addrsig");
        return;
    };
    let mut at = 0;
    while at < section.contents.len() {
        let mut value: usize = 0;
        let mut shift = 0;
        loop {
            let byte = *section.contents.get(at).expect("truncated uleb");
            at += 1;
            value |= ((byte & 0x7f) as usize) << shift;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        match object.symbol_at(value) {
            Some(sym) => println!(
                "index {value}: '{}' section={} value={} storage={}",
                String::from_utf8_lossy(sym.name),
                sym.record.section_number.get(),
                sym.record.value.get(),
                sym.record.storage_class
            ),
            None => println!("index {value}: (aux or past the table)"),
        }
    }
}
