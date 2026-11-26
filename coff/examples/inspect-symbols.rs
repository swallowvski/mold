// Dumps every symbol record of a COFF object with its raw table index (the
// number relocations and `lld-link`'s addrsig reader count), skipping aux
// records the way `llvm-readobj` does (段階4-ICF1).
use mold_coff::reader;

fn main() {
    let path = std::env::args().nth(1).expect("usage: inspect-symbols FILE");
    let bytes = std::fs::read(&path).expect("read");
    let object = reader::parse(&path, &bytes).expect("parse");
    let mut record = 0usize;
    for sym in &object.symbols {
        println!(
            "raw {record:>3} (idx {}) '{}' section={} value={} storage={} aux={}",
            sym.index,
            String::from_utf8_lossy(sym.name),
            sym.record.section_number.get(),
            sym.record.value.get(),
            sym.record.storage_class,
            sym.record.number_of_aux_symbols
        );
        record += 1 + usize::from(sym.record.number_of_aux_symbols);
    }
}
