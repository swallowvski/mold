//! Reads an AMD64 COFF object file.
//!
//! The layout is the one Microsoft documents in the "PE Format" article: a
//! file header, a table of section headers right after it, a table of
//! symbol records near the end of the file, and a string table after the
//! symbols. Relocation records sit elsewhere in the file, one table per
//! section. Everything is read in place, and every offset the headers give
//! is checked against the length of the file before it is used, because a
//! linker reads files it did not write.
//!
//! Auxiliary symbol records and line-number records are stepped over
//! rather than interpreted: their meaning depends on the kind of symbol
//! (a section definition's aux record describes that section, a weak
//! external's names its target), and the passes that need them -- COMDAT
//! selection, PDB output -- decode them. Their bytes are kept, so those
//! passes read them without another pass over the file. An object that
//! asks for something the backend does not implement yet is refused with a
//! message naming the file and the field at fault, never quietly accepted.

use std::borrow::Cow;
use std::fmt;

use mold_common::bytes::cstr_at;

use crate::coff::*;

/// Why an input is not a COFF object mold can read. The message names the
/// file, as mold's other diagnostics do, so a driver prints it as it is.
#[derive(Debug)]
pub struct ReadError(String);

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for ReadError {}

macro_rules! read_error {
    ($name:expr, $($arg:tt)*) => {
        ReadError(format!("{}: {}", $name, format_args!($($arg)*)))
    };
}

/// An AMD64 COFF object read from the bytes of a file. The sections,
/// symbols and relocations are views into those bytes, which therefore
/// have to outlive the object, as in the ELF and Mach-O readers.
#[derive(Debug)]
pub struct Object<'a> {
    pub machine: u16,
    pub characteristics: u16,
    /// The section headers, in file order. A section's COFF number is its
    /// index plus one, since zero names the undefined pseudo-section that
    /// a symbol record uses for a symbol this file does not define.
    pub sections: Vec<Section<'a>>,
    /// The symbol table's records, with each symbol's auxiliary records
    /// folded into it. `index` is a symbol's position in the raw table,
    /// counting auxiliary records, which is what a relocation's
    /// `symbol_table_index` counts.
    pub symbols: Vec<Symbol<'a>>,
    /// The string table, which holds names too long for a record.
    pub string_table: &'a [u8],
}

impl<'a> Object<'a> {
    /// The symbol a record index names -- a relocation's
    /// `symbol_table_index`, or an auxiliary record's reference to another
    /// symbol. The index counts every record, auxiliary ones included,
    /// while `symbols` folds those into the symbol they belong to, so a
    /// lookup cannot index `symbols` directly.
    ///
    /// None when the index is past the table or names an auxiliary record.
    /// Only the record a symbol begins with names that symbol: an object
    /// whose relocation points into the middle of one is malformed, and
    /// reading the auxiliary bytes as a symbol would invent a name and a
    /// section out of them.
    pub fn symbol_at(&self, record_index: usize) -> Option<&Symbol<'a>> {
        // Symbols are kept in record order, so the last one beginning at or
        // before this record is the only candidate.
        let i = self.symbols.partition_point(|sym| sym.index <= record_index);
        if i == 0 {
            return None;
        }
        let sym = &self.symbols[i - 1];
        (sym.index == record_index).then_some(sym)
    }
}

/// One section of an object file, with its contents and relocations.
#[derive(Debug)]
pub struct Section<'a> {
    /// The section number as the records use it: 1-based.
    pub index: usize,
    pub name: &'a [u8],
    pub record: &'a SectionHeader,
    /// The section's bytes. Empty for a section such as `.bss`, which
    /// occupies space but stores none in the file.
    pub contents: &'a [u8],
    pub relocations: &'a [Relocation],
}

impl Section<'_> {
    /// The alignment the section header asks for, in bytes.
    pub fn alignment(&self) -> usize {
        section_alignment(self.record.characteristics.get())
    }
}

/// One symbol of an object file: its record, its name resolved out of the
/// string table when needed, and the bytes of any auxiliary records.
#[derive(Debug)]
pub struct Symbol<'a> {
    /// The record's index in the symbol table, counting auxiliary records.
    pub index: usize,
    pub name: &'a [u8],
    pub record: &'a SymbolRecord,
    pub aux: &'a [u8],
}

/// Whether a symbol is defined by this file: an external symbol naming a
/// section other than zero is, and one left undefined names section zero.
#[inline]
pub fn is_defined(sym: &Symbol<'_>) -> bool {
    sym.record.section_number.get() != IMAGE_SYM_UNDEFINED
}

/// Reads the object in `bytes`, quoting `name` in diagnostics.
pub fn parse<'a>(name: &str, bytes: &'a [u8]) -> Result<Object<'a>, ReadError> {
    if bytes.len() < size_of::<FileHeader>() {
        return Err(read_error!(
            name,
            "truncated: {} bytes, less than a COFF file header",
            bytes.len()
        ));
    }

    let file = record_from_bytes::<FileHeader>(bytes);
    let machine = file.machine.get();
    if machine != IMAGE_FILE_MACHINE_AMD64 {
        let known = machine_name(machine).unwrap_or("unknown");
        return Err(read_error!(
            name,
            "unsupported machine {known} ({machine:#06x}): the COFF backend reads AMD64 objects"
        ));
    }
    let characteristics = file.characteristics.get();
    if characteristics & (IMAGE_FILE_BYTES_REVERSED_LO | IMAGE_FILE_BYTES_REVERSED_HI) != 0 {
        return Err(read_error!(name, "byte-reversed COFF objects are not supported"));
    }
    // An image has an optional header and an object has its symbol table at
    // the end of the file; that is how the two are told apart, since an
    // object file starts with no magic number to recognize it by.
    let optional_size = file.size_of_optional_header.get();
    if optional_size != 0 {
        return Err(read_error!(
            name,
            "not an object file: a COFF image, whose {optional_size}-byte optional header follows \
             the file header"
        ));
    }

    let num_sections = file.number_of_sections.get() as usize;
    let shdrs = records_from_bytes::<SectionHeader>(slice_at(
        name,
        bytes,
        size_of::<FileHeader>(),
        num_sections * size_of::<SectionHeader>(),
        "the section header table",
    )?);

    let sym_off = file.pointer_to_symbol_table.get() as usize;
    let num_syms = file.number_of_symbols.get() as usize;
    let sym_len = num_syms.checked_mul(size_of::<SymbolRecord>()).ok_or_else(|| {
        read_error!(name, "the symbol count {} is too large", file.number_of_symbols.get())
    })?;

    let (sym_bytes, string_table) = if sym_off == 0 && num_syms == 0 {
        (&[][..], &[][..])
    } else {
        let sym_bytes = slice_at(name, bytes, sym_off, sym_len, "the symbol table")?;
        let table_off = sym_off + sym_len;
        let len_field = slice_at(name, bytes, table_off, 4, "the string table's length field")?;
        let table_len =
            u32::from_le_bytes([len_field[0], len_field[1], len_field[2], len_field[3]]) as usize;
        if table_len < size_of::<u32>() {
            return Err(read_error!(
                name,
                "the string table's length of {table_len} bytes is less than that of its own \
                 length field"
            ));
        }
        (sym_bytes, slice_at(name, bytes, table_off, table_len, "the string table")?)
    };

    let records = records_from_bytes::<SymbolRecord>(sym_bytes);
    let symbols = read_symbols(name, sym_bytes, records, string_table)?;
    let sections = read_sections(name, bytes, shdrs, records.len(), string_table)?;

    Ok(Object { machine, characteristics, sections, symbols, string_table })
}

/// Walks the symbol records, taking each symbol's auxiliary records with it
/// and resolving the names the string table holds.
fn read_symbols<'a>(
    name: &str,
    sym_bytes: &'a [u8],
    records: &'a [SymbolRecord],
    string_table: &'a [u8],
) -> Result<Vec<Symbol<'a>>, ReadError> {
    let mut symbols = Vec::new();
    let mut i = 0;
    while i < records.len() {
        let record = &records[i];
        let num_aux = record.number_of_aux_symbols as usize;
        if i + num_aux >= records.len() {
            return Err(read_error!(
                name,
                "the symbol {} has {num_aux} auxiliary records, but only {} records are left in \
                 the symbol table",
                display(symbol_name(name, record, string_table)?),
                records.len() - i - 1
            ));
        }
        // The aux follow the record, each one SymbolRecord bytes: view
        // them as bytes, since which fields they hold depends on the kind.
        let aux = &sym_bytes
            [(i + 1) * size_of::<SymbolRecord>()..(i + 1 + num_aux) * size_of::<SymbolRecord>()];
        symbols.push(Symbol {
            index: i,
            name: symbol_name(name, record, string_table)?,
            record,
            aux,
        });
        i += num_aux + 1;
    }
    Ok(symbols)
}

/// Reads each section's contents and relocations, checked against the file.
fn read_sections<'a>(
    name: &str,
    bytes: &'a [u8],
    shdrs: &'a [SectionHeader],
    num_symbol_records: usize,
    string_table: &'a [u8],
) -> Result<Vec<Section<'a>>, ReadError> {
    let mut sections = Vec::new();
    for (i, record) in shdrs.iter().enumerate() {
        let sec_name = section_name(name, record, string_table)?;
        // Diagnostics name the file and the section, as mold's ELF and
        // Mach-O readers do.
        let label = format!("{name}({})", display(sec_name));

        let size = record.size_of_raw_data.get() as usize;
        let off = record.pointer_to_raw_data.get() as usize;
        let contents = if size == 0 {
            &[][..]
        } else if off == 0 {
            return Err(read_error!(
                label,
                "{size} bytes of data are declared with no position in the file"
            ));
        } else {
            slice_at(&label, bytes, off, size, "the section's data")?
        };

        let num_relocs = record.number_of_relocations.get() as usize;
        if (record.characteristics.get() & IMAGE_SCN_LNK_NRELOC_OVFL) != 0 {
            return Err(read_error!(
                label,
                "the overflowed relocation count (LNK_NRELOC_OVFL) is not supported yet"
            ));
        }
        let relocations = if num_relocs == 0 {
            &[][..]
        } else {
            let roff = record.pointer_to_relocations.get() as usize;
            records_from_bytes::<Relocation>(slice_at(
                &label,
                bytes,
                roff,
                num_relocs * size_of::<Relocation>(),
                "the relocation table",
            )?)
        };
        for reloc in relocations {
            let idx = reloc.symbol_table_index.get() as usize;
            if idx >= num_symbol_records {
                return Err(read_error!(
                    label,
                    "the relocation at {:#x} names symbol {idx}, which the symbol table does not \
                     have",
                    reloc.virtual_address.get()
                ));
            }
        }

        sections.push(Section { index: i + 1, name: sec_name, record, contents, relocations });
    }
    Ok(sections)
}

/// The name a section header carries, resolved through the string table
/// when the eight bytes of the field only hold a `/` and an offset.
fn section_name<'a>(
    name: &str,
    record: &'a SectionHeader,
    string_table: &'a [u8],
) -> Result<&'a [u8], ReadError> {
    let field = padded_name(&record.name);
    let Some(digits) = field.strip_prefix(b"/") else { return Ok(field) };
    long_name(name, digits, string_table)
}

/// The name a symbol record carries: its eight bytes, or an offset into the
/// string table when they are all zero and the value field holds the
/// offset.
fn symbol_name<'a>(
    name: &str,
    record: &'a SymbolRecord,
    string_table: &'a [u8],
) -> Result<&'a [u8], ReadError> {
    // A name longer than eight bytes is stored as four zero bytes and a
    // four-byte offset into the string table, inside the name field itself.
    // The record's Value field is a separate thing: reading the offset from
    // there, or treating only an all-zero name field as long, gives a symbol
    // an empty name -- and an empty name matches whatever asks for nothing.
    if record.name[..4] != [0, 0, 0, 0] {
        return Ok(padded_name(&record.name));
    }
    let offset =
        u32::from_le_bytes([record.name[4], record.name[5], record.name[6], record.name[7]])
            as usize;
    if offset < string_table.len() {
        Ok(cstr_at(string_table, offset))
    } else {
        Err(read_error!(
            name,
            "a symbol's long-name offset {offset} is not a position in the {}-byte string table",
            string_table.len()
        ))
    }
}

/// The string at `digits`' decimal offset in the string table.
fn long_name<'a>(name: &str, digits: &[u8], string_table: &'a [u8]) -> Result<&'a [u8], ReadError> {
    let offset = std::str::from_utf8(digits).ok().and_then(|s| s.parse::<usize>().ok());
    match offset.filter(|off| *off < string_table.len()) {
        Some(off) => Ok(cstr_at(string_table, off)),
        None => Err(read_error!(
            name,
            "a long name's offset '{}' is not a position in the {}-byte string table",
            display(digits),
            string_table.len()
        )),
    }
}

/// Formats bytes for a message; names need not be UTF-8, and an object
/// file is not trusted to hold any particular encoding.
fn display(bytes: &[u8]) -> Cow<'_, str> {
    mold_common::bytes::display(bytes)
}

/// `bytes[offset..offset + len]`, or a diagnostic saying what was asked for
/// and how large the file is.
fn slice_at<'a>(
    name: &str,
    bytes: &'a [u8],
    offset: usize,
    len: usize,
    what: &str,
) -> Result<&'a [u8], ReadError> {
    let Some(end) = offset.checked_add(len) else {
        return Err(read_error!(name, "{what} at {offset:#x} asks for a length that overflows"));
    };
    bytes.get(offset..end).ok_or_else(|| {
        read_error!(
            name,
            "{what} at {offset:#x} runs past the end of the file: it would end at {end}, but the \
             file is {} bytes",
            bytes.len()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    static SEQ: AtomicUsize = AtomicUsize::new(0);

    /// The assembler that makes the fixtures: `MOLD_COFF_CLANG` names it if
    /// set, else `clang` from PATH. None when neither runs, as on a host
    /// with no COFF assembler, where these tests skip rather than fail.
    fn clang() -> Option<OsString> {
        [env_var("MOLD_COFF_CLANG"), env_var("CLANG"), Some(OsString::from("clang"))]
            .into_iter()
            .flatten()
            .find(|prog| runs(prog, &["--target=x86_64-pc-windows-msvc", "--version"]))
    }

    fn env_var(name: &str) -> Option<OsString> {
        std::env::var_os(name).filter(|value| !value.is_empty())
    }

    fn runs(prog: &OsStr, args: &[&str]) -> bool {
        Command::new(prog)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The stage-1 fixtures, assembled into a fresh temporary directory:
    /// the tree holds the two sources and no generated object, so each test
    /// makes what it reads.
    struct Fixtures {
        dir: PathBuf,
        entry: Vec<u8>,
        answer: Vec<u8>,
        long_name: Vec<u8>,
    }

    impl Drop for Fixtures {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn fixtures() -> Option<Fixtures> {
        let clang = clang()?;
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/coff/fixtures/rel32");
        let dir = std::env::temp_dir().join(format!(
            "mold-coff-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).ok()?;
        let entry = assemble(&clang, &src.join("entry.s"), &dir.join("entry.obj"))?;
        let answer = assemble(&clang, &src.join("answer.s"), &dir.join("answer.obj"))?;
        let long_name = assemble(&clang, &src.join("longname.s"), &dir.join("longname.obj"))?;
        Some(Fixtures { dir, entry, answer, long_name })
    }

    fn assemble(clang: &OsStr, src: &Path, obj: &Path) -> Option<Vec<u8>> {
        let ok = Command::new(clang)
            .arg("--target=x86_64-pc-windows-msvc")
            .arg("-c")
            .arg(src)
            .arg("-o")
            .arg(obj)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success());
        ok.then(|| fs::read(obj).ok()).flatten()
    }

    fn skip_without_assembler() {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
    }

    #[test]
    fn entry_obj_is_read() {
        let Some(fix) = fixtures() else {
            skip_without_assembler();
            return;
        };
        let obj = parse("entry.obj", &fix.entry).unwrap();
        assert_eq!(obj.machine, IMAGE_FILE_MACHINE_AMD64);

        let names: Vec<&[u8]> = obj.sections.iter().map(|s| s.name).collect();
        assert_eq!(names, [b".text".as_slice(), b".data".as_slice(), b".bss".as_slice()]);

        let text = &obj.sections[0];
        assert_eq!(text.index, 1);
        // `jmp answer`: an opcode and a displacement the relocation fills.
        assert_eq!(text.contents, &[0xe9u8, 0x00, 0x00, 0x00, 0x00][..]);
        assert_eq!(text.alignment(), 4);
        assert_eq!(text.relocations.len(), 1);
        let reloc = &text.relocations[0];
        // The displacement starts one byte into the instruction.
        assert_eq!(reloc.virtual_address.get(), 1);
        assert_eq!(reloc.symbol_type.get(), IMAGE_REL_AMD64_REL32);

        let answer = obj.symbols.iter().find(|s| s.name == b"answer").unwrap();
        assert_eq!(reloc.symbol_table_index.get() as usize, answer.index);
        assert_eq!(answer.record.section_number.get(), IMAGE_SYM_UNDEFINED);
        assert_eq!(answer.record.storage_class, IMAGE_SYM_CLASS_EXTERNAL);
        assert!(!is_defined(answer));

        let entry = obj.symbols.iter().find(|s| s.name == b"entry").unwrap();
        assert_eq!(entry.record.section_number.get(), 1);
        assert_eq!(entry.record.value.get(), 0);
        assert_eq!(entry.record.storage_class, IMAGE_SYM_CLASS_EXTERNAL);
        assert!(is_defined(entry));

        // clang emits a definition for .text, .data and .bss, each with one
        // auxiliary record: eight raw records, five symbols once they are
        // folded away, and the aux bytes kept for the passes that need them.
        assert_eq!(obj.symbols.len(), 5);
        assert_eq!(obj.symbols.iter().map(|s| 1 + s.aux.len() / 18).sum::<usize>(), 8);

        // The relocation's index counts raw records, so record 7 is the
        // undefined `answer` external, and record 1 - the auxiliary record
        // of the .text definition - names no symbol of its own.
        assert_eq!(obj.symbol_at(7).map(|s| s.name), Some(b"answer".as_slice()));
        assert_eq!(obj.symbol_at(0).map(|s| s.name), Some(b".text".as_slice()));
        assert!(obj.symbol_at(1).is_none());
        assert!(obj.symbol_at(8).is_none());

        let secdef = obj.symbols.iter().find(|s| s.name == b".text").unwrap();
        assert_eq!(secdef.aux.len(), 18);
        assert_eq!(
            u32::from_le_bytes([secdef.aux[0], secdef.aux[1], secdef.aux[2], secdef.aux[3]]),
            5
        );

        // No name in this object is too long for a record, so the string
        // table holds its length field alone.
        assert_eq!(obj.string_table.len(), 4);
    }

    #[test]
    fn answer_obj_is_read() {
        let Some(fix) = fixtures() else {
            skip_without_assembler();
            return;
        };
        let obj = parse("answer.obj", &fix.answer).unwrap();
        let text = &obj.sections[0];
        // `movl $42, %eax` then `ret`, with nothing to relocate.
        assert_eq!(text.contents, &[0xb8u8, 0x2a, 0x00, 0x00, 0x00, 0xc3][..]);
        assert!(text.relocations.is_empty());
        let answer = obj.symbols.iter().find(|s| s.name == b"answer").unwrap();
        assert_eq!(answer.record.section_number.get(), 1);
        assert_eq!(answer.record.value.get(), 0);
        assert!(is_defined(answer));
    }

    #[test]
    fn every_truncation_is_refused() {
        let Some(fix) = fixtures() else {
            skip_without_assembler();
            return;
        };
        // A truncated object must be diagnosed, never read past its end and
        // never a panic.
        for len in 0..fix.entry.len() {
            let err = parse("entry.obj", &fix.entry[..len])
                .expect_err(&format!("a {len}-byte object parsed"));
            assert!(err.to_string().starts_with("entry.obj"), "{err}");
        }
    }

    #[test]
    fn an_image_is_not_an_object() {
        let Some(fix) = fixtures() else {
            skip_without_assembler();
            return;
        };
        let mut bytes = fix.entry.clone();
        // Offset 16 of the file header: SizeOfOptionalHeader.
        bytes[16..18].copy_from_slice(&240u16.to_le_bytes());
        let err = parse("entry.obj", &bytes).expect_err("an image read as an object");
        assert!(err.to_string().contains("not an object file"), "{err}");
    }

    #[test]
    fn a_name_too_long_for_a_record_is_read_from_the_string_table() {
        // A COFF name longer than eight bytes lives in the string table,
        // addressed by four zero bytes and a binary offset inside the name
        // field. Read it wrongly and the symbol comes back with no name at
        // all, which matches any request for nothing.
        let Some(fix) = fixtures() else {
            skip_without_assembler();
            return;
        };
        let obj = parse("longname.obj", &fix.long_name).unwrap();
        let names: Vec<String> =
            obj.symbols.iter().map(|s| String::from_utf8_lossy(s.name).into_owned()).collect();
        let long = obj
            .symbols
            .iter()
            .find(|s| s.name == b"a_very_long_symbol_name_that_does_not_fit_eight_bytes")
            .unwrap_or_else(|| panic!("the long name was not resolved: {names:?}"));
        for name in &names {
            assert!(!name.is_empty(), "a symbol came back with no name: {names:?}");
        }

        // An offset past the table is refused rather than answered with an
        // empty name. The record's index comes from the parsed symbol, so the
        // bytes patched are the symbol's own record and not one of the
        // auxiliary records that share the table.
        let mut bytes = fix.long_name.clone();
        let file = record_from_bytes::<FileHeader>(&bytes);
        let table = file.pointer_to_symbol_table.get() as usize;
        let at = table + long.index * size_of::<SymbolRecord>() + 4;
        bytes[at..at + 4].copy_from_slice(&100_000u32.to_le_bytes());
        let err = parse("longname.obj", &bytes).expect_err("an out-of-range long name");
        assert!(err.to_string().contains("long-name offset"), "{err}");
    }

    #[test]
    fn other_machines_are_refused() {
        let Some(fix) = fixtures() else {
            skip_without_assembler();
            return;
        };
        let mut bytes = fix.entry.clone();
        bytes[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_I386.to_le_bytes());
        let err = parse("entry.obj", &bytes).expect_err("an i386 object read as AMD64");
        assert!(err.to_string().contains("i386"), "{err}");
    }

    #[test]
    fn a_symbol_table_outside_the_file_is_refused() {
        let Some(fix) = fixtures() else {
            skip_without_assembler();
            return;
        };
        let mut bytes = fix.entry.clone();
        // Offset 8 of the file header: PointerToSymbolTable.
        bytes[8..12].copy_from_slice(&0xffff_fff0u32.to_le_bytes());
        let err = parse("entry.obj", &bytes).expect_err("a symbol table out of range was read");
        assert!(err.to_string().contains("symbol table"), "{err}");
    }

    #[test]
    fn a_relocation_without_a_symbol_is_refused() {
        let Some(fix) = fixtures() else {
            skip_without_assembler();
            return;
        };
        let mut bytes = fix.entry.clone();
        let shdr = record_from_bytes::<SectionHeader>(&bytes[size_of::<FileHeader>()..]);
        // Offset 4 of a relocation record: SymbolTableIndex.
        let at = shdr.pointer_to_relocations.get() as usize + 4;
        bytes[at..at + 4].copy_from_slice(&9999u32.to_le_bytes());
        let err = parse("entry.obj", &bytes).expect_err("a dangling symbol index was read");
        // The message names the section the relocation belongs to.
        assert!(err.to_string().contains("entry.obj(.text)"), "{err}");
        assert!(err.to_string().contains("symbol table"), "{err}");
    }

    #[test]
    fn long_section_names_are_resolved() {
        let Some(clang) = clang() else {
            skip_without_assembler();
            return;
        };
        let dir = std::env::temp_dir()
            .join(format!("mold-coff-long-{}", SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("long.s");
        let obj = dir.join("long.obj");
        fs::write(
            &src,
            "    .section .text$.a_long_name,\"x\"\n    .globl probe\nprobe:\n    ret\n",
        )
        .unwrap();
        let bytes = assemble(&clang, &src, &obj).expect("assembling a long-named section");
        let file = parse("long.obj", &bytes).unwrap();
        // The header's eight bytes hold only `/` and an offset; the name
        // comes from the string table.
        assert!(file.sections.iter().any(|s| s.record.name.starts_with(b"/")));
        let named = file.sections.iter().find(|s| s.name.starts_with(b".text$."));
        assert_eq!(named.map(|s| s.name), Some(b".text$.a_long_name".as_slice()));
        let _ = fs::remove_dir_all(&dir);
    }
}
