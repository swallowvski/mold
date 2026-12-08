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

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ObjectFlavor {
    Standard,
    /// 32-bit section numbers and 20-byte symbol and auxiliary records.
    BigObj,
}

impl ObjectFlavor {
    fn symbol_record_size(self) -> usize {
        match self {
            Self::Standard => size_of::<SymbolRecord>(),
            Self::BigObj => size_of::<SymbolRecordBigObj>(),
        }
    }
}

enum WeakSearchKind {
    NoLibrary,
    Library,
    Alias,
    Other,
}

impl WeakSearchKind {
    fn from_bits(bits: u32) -> Self {
        match bits & 0xf {
            IMAGE_WEAK_EXTERN_SEARCH_NOLIBRARY => Self::NoLibrary,
            IMAGE_WEAK_EXTERN_SEARCH_LIBRARY => Self::Library,
            IMAGE_WEAK_EXTERN_SEARCH_ALIAS => Self::Alias,
            _ => Self::Other,
        }
    }

    fn suppresses_library(self) -> bool {
        matches!(self, Self::NoLibrary | Self::Alias)
    }
}

/// An AMD64 COFF object read from the bytes of a file. The sections,
/// symbols and relocations are views into those bytes, which therefore
/// have to outlive the object, as in the ELF and Mach-O readers.
#[derive(Debug)]
pub struct Object<'a> {
    pub machine: u16,
    pub characteristics: u16,
    pub flavor: ObjectFlavor,
    /// The section headers, in file order. A section's COFF number is its
    /// index plus one, since zero names the undefined pseudo-section that
    /// a symbol record uses for a symbol this file does not define.
    pub sections: Vec<Section<'a>>,
    /// The symbol table's records, with each symbol's auxiliary records
    /// folded into it. `index` is a symbol's position in the raw table,
    /// counting auxiliary records, which is what a relocation's
    /// `symbol_table_index` counts.
    pub symbols: Vec<Symbol<'a>>,
    /// Maps raw symbol record indices to positions in `symbols`.
    /// Auxiliary records are marked with `u32::MAX`.
    pub sym_index_to_pos: Vec<u32>,
    /// The string table, which holds names too long for a record.
    pub string_table: &'a [u8],
}

impl<'a> Object<'a> {
    pub fn is_bigobj(&self) -> bool {
        self.flavor == ObjectFlavor::BigObj
    }

    /// Reads the selection and associated section number from a section definition auxiliary record.
    pub(crate) fn comdat_aux_fields(&self, aux: &[u8]) -> (u16, usize) {
        let lo = u16::from_le_bytes([aux[12], aux[13]]);
        let hi = if self.is_bigobj()
            && let Some([a, b]) = aux.get(16..18)
        {
            u16::from_le_bytes([*a, *b])
        } else {
            0
        };
        (u16::from(aux[14]), ((u32::from(hi) << 16) | u32::from(lo)) as usize)
    }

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
        let pos = *self.sym_index_to_pos.get(record_index)?;
        self.symbols.get(pos as usize)
    }

    /// The common definitions this object carries, as name and size in bytes.
    /// A link has to give one name as much room as the largest request asks
    /// for, and nothing else can answer the name.
    pub fn commons(&self) -> Vec<(&'a [u8], u32)> {
        self.symbols
            .iter()
            .filter(|sym| is_common(sym))
            .map(|sym| (sym.name, sym.record.value.get()))
            .collect()
    }

    /// The weak externals this object carries, as pairs of the name it asks
    /// for and the name to answer it with. A weak external is a reference
    /// written into the symbol table rather than a relocation: the object
    /// wants a name that nothing here necessarily defines, and the auxiliary
    /// record names the alternate by its index in the symbol table.
    ///
    /// `cl.exe` points at the alternate itself -- in `libcmt.lib`,
    /// `??_Etype_info@@UEAAPEAXI@Z` (weak) points at
    /// `??_Gtype_info@@UEAAPEAXI@Z`, defined two records earlier in the same
    /// member. Clang can instead name an absolute default or an undefined
    /// external that another object defines.
    pub fn weak_externals(&self) -> Vec<(&'a [u8], &'a [u8])> {
        self.weak_entries().map(|(name, alternate, _)| (name, alternate)).collect()
    }

    fn weak_entries(&self) -> impl Iterator<Item = (&'a [u8], &'a [u8], WeakSearchKind)> {
        self.symbols.iter().filter_map(|sym| {
            if sym.record.storage_class != IMAGE_SYM_CLASS_WEAK_EXTERNAL || sym.name.is_empty() {
                return None;
            }
            let index = u32::from_le_bytes(*sym.aux.first_chunk()?) as usize;
            let alternate = self.symbol_at(index)?;
            // IMAGE_SYM_ABSOLUTE (-1), including Clang's value-0 `.weak`
            // defaults, resolves to a constant target as in link.exe and
            // lld-link. Undefined external aliases can be defined elsewhere.
            // IMAGE_SYM_DEBUG (-2) is not a symbol target.
            if alternate.record.section_number.get() == IMAGE_SYM_DEBUG || alternate.name.is_empty()
            {
                return None;
            }
            let kind = match sym.aux.get(4..8) {
                Some([a, b, c, d]) => {
                    WeakSearchKind::from_bits(u32::from_le_bytes([*a, *b, *c, *d]))
                }
                _ => WeakSearchKind::Other,
            };
            Some((sym.name, alternate.name, kind))
        })
    }

    /// Weak externals whose auxiliary record names a valid alternate symbol and
    /// carries `SEARCH_NOLIBRARY` (1) or `SEARCH_ALIAS` (3), which suppress
    /// archive lookup for the weak symbol itself once this object is in the link.
    pub fn weak_nolib_externals(&self) -> Vec<&'a [u8]> {
        self.weak_entries()
            .filter_map(|(name, _, kind)| kind.suppresses_library().then_some(name))
            .collect()
    }

    pub(crate) fn for_each_weak_external(&self, mut collect: impl FnMut(&'a [u8], &'a [u8], bool)) {
        for (name, alternate, kind) in self.weak_entries() {
            collect(name, alternate, kind.suppresses_library());
        }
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
    pub record: ParsedSymbolRecord,
    pub aux: &'a [u8],
}

/// Whether a symbol is defined by this file: an external symbol naming a
/// section other than zero is, and one left undefined names section zero.
#[inline]
pub fn is_defined(sym: &Symbol<'_>) -> bool {
    sym.record.section_number.get() != IMAGE_SYM_UNDEFINED
}

/// A common definition: no section, a value that is the size in bytes, and no
/// type. C's tentative definitions (`int x;`) are written this way, and so is
/// the CRT's `__dyn_tls_init_callback` in `libcmt.lib(dyn_tls_init.obj)`.
/// `lld-link` counts the name as defined and never asks an archive for it,
/// giving the largest size asked for across the inputs; we treated it as a
/// missing name and searched, which took `libcmt.lib(tlsdyn.obj)` -- a member
/// `lld-link` does not read at all (段階2-DUPLIB3, measured).
pub fn is_common(sym: &Symbol<'_>) -> bool {
    sym.record.section_number.get() == IMAGE_SYM_UNDEFINED
        && sym.record.value.get() != 0
        && sym.record.symbol_type.get() == 0
        && sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
}

struct ObjectHeaderPlan {
    flavor: ObjectFlavor,
    machine: u16,
    characteristics: u16,
    num_sections: usize,
    shdr_off: usize,
    sym_off: usize,
    num_syms: usize,
}

fn check_machine(name: &str, machine: u16) -> Result<(), ReadError> {
    if machine != IMAGE_FILE_MACHINE_AMD64 && machine != IMAGE_FILE_MACHINE_UNKNOWN {
        let known = machine_name(machine).unwrap_or("unknown");
        return Err(read_error!(
            name,
            "unsupported machine {known} ({machine:#06x}): the COFF backend reads AMD64 objects"
        ));
    }
    Ok(())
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

    let ObjectHeaderPlan {
        flavor,
        machine,
        characteristics,
        num_sections,
        shdr_off,
        sym_off,
        num_syms,
    } = if is_bigobj(bytes) {
        let file = record_from_bytes::<AnonObjectHeaderBigObj>(bytes);
        let machine = file.machine.get();
        check_machine(name, machine)?;
        ObjectHeaderPlan {
            flavor: ObjectFlavor::BigObj,
            machine,
            characteristics: 0,
            num_sections: file.number_of_sections.get() as usize,
            shdr_off: size_of::<AnonObjectHeaderBigObj>(),
            sym_off: file.pointer_to_symbol_table.get() as usize,
            num_syms: file.number_of_symbols.get() as usize,
        }
    } else {
        let file = record_from_bytes::<FileHeader>(bytes);
        let machine = file.machine.get();
        check_machine(name, machine)?;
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
        ObjectHeaderPlan {
            flavor: ObjectFlavor::Standard,
            machine,
            characteristics,
            num_sections: file.number_of_sections.get() as usize,
            shdr_off: size_of::<FileHeader>(),
            sym_off: file.pointer_to_symbol_table.get() as usize,
            num_syms: file.number_of_symbols.get() as usize,
        }
    };

    let shdrs_len = num_sections.checked_mul(size_of::<SectionHeader>()).ok_or_else(|| {
        read_error!(name, "the section count {num_sections} is too large")
    })?;
    let shdrs = records_from_bytes::<SectionHeader>(slice_at(
        name,
        bytes,
        shdr_off,
        shdrs_len,
        "the section header table",
    )?);

    let sym_len = num_syms
        .checked_mul(flavor.symbol_record_size())
        .ok_or_else(|| read_error!(name, "the symbol count {num_syms} is too large"))?;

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

    let (symbols, sym_index_to_pos) = match flavor {
        ObjectFlavor::Standard => read_symbols_impl::<SymbolRecord>(name, sym_bytes, string_table)?,
        ObjectFlavor::BigObj => {
            read_symbols_impl::<SymbolRecordBigObj>(name, sym_bytes, string_table)?
        }
    };
    let sections = read_sections(name, bytes, shdrs, num_syms, string_table)?;

    Ok(Object {
        machine,
        characteristics,
        flavor,
        sections,
        symbols,
        sym_index_to_pos,
        string_table,
    })
}

trait RawSymbolRecord: FileRecord {
    fn name_and_aux_count(&self) -> (&[u8; 8], usize);
    fn parse(&self) -> ParsedSymbolRecord;
}

impl RawSymbolRecord for SymbolRecord {
    fn name_and_aux_count(&self) -> (&[u8; 8], usize) {
        (&self.name, usize::from(self.number_of_aux_symbols))
    }

    fn parse(&self) -> ParsedSymbolRecord {
        self.into()
    }
}

impl RawSymbolRecord for SymbolRecordBigObj {
    fn name_and_aux_count(&self) -> (&[u8; 8], usize) {
        (&self.name, usize::from(self.number_of_aux_symbols))
    }

    fn parse(&self) -> ParsedSymbolRecord {
        self.into()
    }
}

/// Takes each symbol's auxiliary records with it and resolves its name.
fn read_symbols_impl<'a, R: RawSymbolRecord>(
    name: &str,
    sym_bytes: &'a [u8],
    string_table: &'a [u8],
) -> Result<(Vec<Symbol<'a>>, Vec<u32>), ReadError> {
    let records = records_from_bytes::<R>(sym_bytes);
    let mut symbols = Vec::with_capacity(records.len() * 3 / 4 + 8);
    let mut sym_index_to_pos = Vec::with_capacity(records.len());
    let mut i = 0;
    while i < records.len() {
        let record = &records[i];
        let (raw_name, num_aux) = record.name_and_aux_count();
        if i + num_aux >= records.len() {
            return Err(read_error!(
                name,
                "the symbol {} has {num_aux} auxiliary records, but only {} records are left in \
                 the symbol table",
                display(symbol_name_bytes(name, raw_name, string_table)?),
                records.len() - i - 1
            ));
        }
        let aux = &sym_bytes[(i + 1) * size_of::<R>()..(i + 1 + num_aux) * size_of::<R>()];
        sym_index_to_pos.push(symbols.len() as u32);
        symbols.push(Symbol {
            index: i,
            name: symbol_name_bytes(name, raw_name, string_table)?,
            record: record.parse(),
            aux,
        });
        i += num_aux + 1;
        sym_index_to_pos.resize(i, u32::MAX);
    }
    Ok((symbols, sym_index_to_pos))
}

/// Reads each section's contents and relocations, checked against the file.
fn read_sections<'a>(
    name: &str,
    bytes: &'a [u8],
    shdrs: &'a [SectionHeader],
    num_symbol_records: usize,
    string_table: &'a [u8],
) -> Result<Vec<Section<'a>>, ReadError> {
    let mut sections = Vec::with_capacity(shdrs.len());
    for (i, record) in shdrs.iter().enumerate() {
        let sec_name = section_name(name, record, string_table)?;
        // Diagnostics name the file and the section, as mold's ELF and
        // Mach-O readers do. Format lazily so the common success path avoids
        // millions of heap allocations across large links.
        let label = || format!("{name}({})", display(sec_name));

        let size = record.size_of_raw_data.get() as usize;
        let off = record.pointer_to_raw_data.get() as usize;
        let contents = if size == 0 {
            &[][..]
        } else if off == 0 {
            // An uninitialized section says how many bytes it will need
            // without holding any: `.bss` in an object is that shape, and
            // `cl.exe` sometimes leaves a number in `SizeOfRawData` as well
            // as in `VirtualSize`. Only a section that claims to hold data
            // and points nowhere is a broken file.
            if record.characteristics.get() & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
                &[][..]
            } else {
                return Err(read_error!(
                    label(),
                    "{size} bytes of data are declared with no position in the file"
                ));
            }
        } else {
            slice_at_lazy(label, bytes, off, size, "the section's data")?
        };

        let num_relocs = record.number_of_relocations.get() as usize;
        let has_ovfl =
            (record.characteristics.get() & IMAGE_SCN_LNK_NRELOC_OVFL) != 0 && num_relocs == 0xffff;
        let relocations = if has_ovfl {
            // Per PE/COFF spec §4.1: when `IMAGE_SCN_LNK_NRELOC_OVFL` is set
            // and `NumberOfRelocations == 0xffff`, the first relocation's
            // `VirtualAddress` holds the actual 32-bit count (including that
            // sentinel record itself), and real relocations start at index 1.
            let roff = record.pointer_to_relocations.get() as usize;
            let first = record_from_bytes::<Relocation>(slice_at_lazy(
                label,
                bytes,
                roff,
                size_of::<Relocation>(),
                "the overflow relocation count record",
            )?);
            let total = first.virtual_address.get() as usize;
            if total < 1 {
                return Err(read_error!(
                    label(),
                    "the overflowed relocation count (LNK_NRELOC_OVFL) is zero"
                ));
            }
            let table_len = total.checked_mul(size_of::<Relocation>()).ok_or_else(|| {
                read_error!(label(), "the overflowed relocation count {total} overflows")
            })?;
            let all = records_from_bytes::<Relocation>(slice_at_lazy(
                label,
                bytes,
                roff,
                table_len,
                "the relocation table",
            )?);
            &all[1..]
        } else if num_relocs == 0 {
            &[][..]
        } else {
            let roff = record.pointer_to_relocations.get() as usize;
            records_from_bytes::<Relocation>(slice_at_lazy(
                label,
                bytes,
                roff,
                num_relocs * size_of::<Relocation>(),
                "the relocation table",
            )?)
        };
        if !relocations.is_empty() && !sec_name.starts_with(b".debug$") {
            let mut max_idx = 0u32;
            for reloc in relocations {
                max_idx = max_idx.max(reloc.symbol_table_index.get());
            }
            if (max_idx as usize) >= num_symbol_records {
                for reloc in relocations {
                    let idx = reloc.symbol_table_index.get() as usize;
                    if idx >= num_symbol_records {
                        return Err(read_error!(
                            label(),
                            "the relocation at {:#x} names symbol {idx}, which the symbol table does not have",
                            reloc.virtual_address.get()
                        ));
                    }
                }
            }
        }

        sections.push(Section { index: i + 1, name: sec_name, record, contents, relocations });
    }
    Ok(sections)
}

/// The name a section header carries, resolved through the string table
/// when the eight bytes of the field only hold a `/` and an offset (decimal,
/// or `//` followed by 6 base-64 digits for offsets >= 10,000,000 in BigObj).
fn section_name<'a>(
    name: &str,
    record: &'a SectionHeader,
    string_table: &'a [u8],
) -> Result<&'a [u8], ReadError> {
    let field = padded_name(&record.name);
    if let Some(b64) = field.strip_prefix(b"//") {
        let offset = decode_base64_offset(b64).filter(|&off| off < string_table.len());
        return match offset {
            Some(off) => Ok(cstr_at(string_table, off)),
            None => Err(read_error!(
                name,
                "a long name's base64 offset '{}' is not a position in the {}-byte string table",
                display(b64),
                string_table.len()
            )),
        };
    }
    let Some(digits) = field.strip_prefix(b"/") else { return Ok(field) };
    long_name(name, digits, string_table)
}

fn decode_base64_offset(chars: &[u8]) -> Option<usize> {
    if chars.is_empty() || chars.len() > 6 {
        return None;
    }
    let mut val = 0u64;
    for &c in chars {
        let digit = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        val = (val << 6) | u64::from(digit);
    }
    usize::try_from(u32::try_from(val).ok()?).ok()
}

/// The name a symbol record carries: its eight bytes, or an offset into the
/// string table when they are all zero and the value field holds the
/// offset.
fn symbol_name_bytes<'a>(
    name: &str,
    raw_name: &'a [u8; 8],
    string_table: &'a [u8],
) -> Result<&'a [u8], ReadError> {
    if raw_name[..4] != [0, 0, 0, 0] {
        return Ok(padded_name(raw_name));
    }
    let offset =
        u32::from_le_bytes([raw_name[4], raw_name[5], raw_name[6], raw_name[7]]) as usize;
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
    slice_at_lazy(|| name, bytes, offset, len, what)
}

#[inline]
fn slice_at_lazy<'a, S: AsRef<str>>(
    name: impl FnOnce() -> S,
    bytes: &'a [u8],
    offset: usize,
    len: usize,
    what: &str,
) -> Result<&'a [u8], ReadError> {
    let Some(end) = offset.checked_add(len) else {
        let label = name();
        return Err(read_error!(
            label.as_ref(),
            "{what} at {offset:#x} asks for a length that overflows"
        ));
    };
    bytes.get(offset..end).ok_or_else(|| {
        let label = name();
        read_error!(
            label.as_ref(),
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

    /// An object with one section and no symbols, as small as a COFF object
    /// can be: enough to hold a section header whose numbers matter.
    fn one_section(characteristics: u32, size_of_raw_data: u32, pointer: u32) -> Vec<u8> {
        let mut bytes = vec![0; 20 + 40];
        bytes[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bytes[2..4].copy_from_slice(&1u16.to_le_bytes());
        bytes[16..18].copy_from_slice(&0u16.to_le_bytes());
        bytes[20..25].copy_from_slice(b".bss\0");
        // SectionHeader: name[8], VirtualSize, VirtualAddress, SizeOfRawData,
        // PointerToRawData ... at 8, 12, 16, 20 within the record, which
        // begins right after the 20-byte file header.
        bytes[28..32].copy_from_slice(&16u32.to_le_bytes());
        bytes[36..40].copy_from_slice(&size_of_raw_data.to_le_bytes());
        bytes[40..44].copy_from_slice(&pointer.to_le_bytes());
        bytes[56..60].copy_from_slice(&characteristics.to_le_bytes());
        bytes
    }

    #[test]
    fn an_uninitialized_section_needs_no_bytes_in_the_file() {
        // `cl.exe` writes a `.bss` that names a size in both SizeOfRawData
        // and VirtualSize while pointing at nothing. The bytes it will need
        // are not in the file, and that is what the section type says.
        let bytes = one_section(IMAGE_SCN_CNT_UNINITIALIZED_DATA | IMAGE_SCN_MEM_READ, 16, 0);
        let obj = parse("bss.obj", &bytes).expect("a .bss with a size and no data");
        assert!(obj.sections[0].contents.is_empty());
        assert_eq!(obj.sections[0].record.virtual_size.get(), 16);

        // A section that claims to hold initialized data at no position in
        // the file is still a broken input.
        let bytes = one_section(IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ, 16, 0);
        let err = parse("data.obj", &bytes).expect_err("a section with no data at all");
        assert!(err.to_string().contains("no position in the file"), "{err}");
    }

    /// A code section, then a symbol table holding the 18-byte `records` in
    /// order (auxiliary records included, where the symbol before them says
    /// how many there are), then an empty string table.
    fn with_symbols(records: &[Vec<u8>]) -> Vec<u8> {
        let mut bytes = vec![0; 20 + 40];
        bytes[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bytes[2..4].copy_from_slice(&1u16.to_le_bytes());
        bytes[16..18].copy_from_slice(&0u16.to_le_bytes());
        bytes[20..25].copy_from_slice(b".text");
        bytes[56..60].copy_from_slice(
            &(IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ).to_le_bytes(),
        );
        let table = bytes.len();
        bytes[8..12].copy_from_slice(&(table as u32).to_le_bytes());
        bytes[12..16].copy_from_slice(&(records.len() as u32).to_le_bytes());
        for record in records {
            bytes.extend_from_slice(record);
        }
        // A string table whose only byte-count is its own length field.
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes
    }

    /// One symbol record: name, value, section number, type, storage class,
    /// and the number of auxiliary records that follow it.
    fn symbol_record(
        name: &[u8],
        value: u32,
        section: i16,
        kind: u16,
        storage: u8,
        aux: u8,
    ) -> Vec<u8> {
        let mut record = vec![0; 18];
        let len = name.len().min(8);
        record[0..len].copy_from_slice(&name[..len]);
        record[8..12].copy_from_slice(&value.to_le_bytes());
        record[12..14].copy_from_slice(&section.to_le_bytes());
        record[14..16].copy_from_slice(&kind.to_le_bytes());
        record[16] = storage;
        record[17] = aux;
        record
    }

    /// An auxiliary record for a weak external, naming the alternate by its
    /// index in the symbol table.
    fn weak_aux(target: u32) -> Vec<u8> {
        let mut record = vec![0; 18];
        record[0..4].copy_from_slice(&target.to_le_bytes());
        record
    }

    #[test]
    fn a_common_definition_carries_a_size_and_no_section() {
        // `int x;` in C, and the CRT's `__dyn_tls_init_callback`: no section, a
        // value that is the size, no type. It is not a name to be answered from
        // an archive, even though it carries no section.
        let tentative = symbol_record(
            b"tenta8",
            8,
            IMAGE_SYM_UNDEFINED as i16,
            0,
            IMAGE_SYM_CLASS_EXTERNAL,
            0,
        );
        let bytes = with_symbols(&[tentative]);
        let object = parse("common.obj", &bytes).expect("a common definition");
        assert_eq!(object.commons(), [(b"tenta8".as_slice(), 8u32)]);
        assert!(is_common(&object.symbols[0]));
        assert!(!is_defined(&object.symbols[0]), "a common is not a placed definition");
    }

    #[test]
    fn a_name_that_is_only_asked_for_is_not_a_common_definition() {
        let missing = symbol_record(
            b"missing",
            0,
            IMAGE_SYM_UNDEFINED as i16,
            0,
            IMAGE_SYM_CLASS_EXTERNAL,
            0,
        );
        let bytes = with_symbols(&[missing]);
        let object = parse("undef.obj", &bytes).expect("an external with nothing behind it");
        assert!(object.commons().is_empty(), "{:?}", object.commons());
        assert!(!is_common(&object.symbols[0]));
    }

    #[test]
    fn machine_unknown_can_carry_a_weak_alias_without_sections() {
        let target = symbol_record(b"_write", 0, 0, 0, IMAGE_SYM_CLASS_EXTERNAL, 0);
        let weak = symbol_record(b"write", 0, 0, 0, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1);
        let mut aux = weak_aux(0);
        aux[4..8].copy_from_slice(&3u32.to_le_bytes());
        let mut bytes = vec![0; 20];
        bytes[..2].copy_from_slice(&IMAGE_FILE_MACHINE_UNKNOWN.to_le_bytes());
        bytes[8..12].copy_from_slice(&20u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&3u32.to_le_bytes());
        for record in [target, weak, aux] {
            bytes.extend(record);
        }
        bytes.extend(4u32.to_le_bytes());
        let object = parse("write.obj", &bytes).expect("architecture-neutral weak alias");
        assert!(object.sections.is_empty());
        assert_eq!(object.weak_externals(), [(b"write".as_slice(), b"_write".as_slice())]);
    }

    #[test]
    fn a_weak_external_names_the_symbol_it_falls_back_on() {
        // The shape `cl.exe` writes in `libcmt.lib`: the weak external is
        // undefined here, and its auxiliary record points at a symbol this
        // same member defines.
        let defined = symbol_record(b"real\0\0\0\0", 0, 1, 0x20, IMAGE_SYM_CLASS_EXTERNAL, 0);
        let weak = symbol_record(b"wanted", 0, 0, 0x20, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1);
        let bytes = with_symbols(&[defined, weak, weak_aux(0)]);
        let object = parse("weak.obj", &bytes).expect("a weak external");
        assert_eq!(object.weak_externals(), [(b"wanted".as_slice(), b"real".as_slice())]);
    }

    #[test]
    fn a_weak_external_with_nothing_behind_it_names_no_alternate() {
        // Clang's absolute zero default is a constant alternate.
        let marker = symbol_record(
            b"defult",
            0,
            IMAGE_SYM_ABSOLUTE as i16,
            0,
            IMAGE_SYM_CLASS_EXTERNAL,
            0,
        );
        let weak = symbol_record(b"wanted", 0, 0, 0x20, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1);
        let bytes = with_symbols(&[marker, weak, weak_aux(0)]);
        let object = parse("weak2.obj", &bytes).expect("a weak external with a marker");
        assert_eq!(object.weak_externals(), [(b"wanted".as_slice(), b"defult".as_slice())]);

        let debug = symbol_record(
            b"debug",
            0,
            IMAGE_SYM_DEBUG as i16,
            0,
            IMAGE_SYM_CLASS_EXTERNAL,
            0,
        );
        let weak = symbol_record(b"wanted", 0, 0, 0x20, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1);
        let bytes = with_symbols(&[debug, weak, weak_aux(0)]);
        let object = parse("weak-debug.obj", &bytes).expect("a weak external with a debug target");
        assert!(object.weak_externals().is_empty());

        // An index past the end of the table, and a record that promised an
        // auxiliary record it does not have, are both read as no alternate
        // rather than as an error: the object is still linkable.
        let weak_only = symbol_record(b"lonely", 0, 0, 0x20, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 0);
        let bytes = with_symbols(&[weak_only]);
        let object = parse("weak3.obj", &bytes).expect("a weak external with no aux record");
        assert!(object.weak_externals().is_empty());

        let dangling = symbol_record(b"broken", 0, 0, 0x20, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1);
        let bytes = with_symbols(&[dangling, weak_aux(99)]);
        let object = parse("weak4.obj", &bytes).expect("a weak external pointing past the table");
        assert!(object.weak_externals().is_empty());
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

    #[test]
    fn overflowed_relocation_count_is_read() {
        // Synthesize a minimal COFF object with IMAGE_SCN_LNK_NRELOC_OVFL and
        // NumberOfRelocations == 0xffff where the first relocation holds total
        // count 3 (1 sentinel + 2 real relocations).
        let mut buf = Vec::new();
        // FileHeader (20 B): AMD64, 1 section, symtab after relocs, 1 symbol.
        let shdr_off = 20usize;
        let data_off = shdr_off + 40;
        let reloc_off = data_off + 8;
        let sym_off = reloc_off + 3 * 10;
        buf.extend_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(sym_off as u32).to_le_bytes());
        buf.extend_from_slice(&1u32.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());

        // SectionHeader (40 B): `.text`, 8 bytes data, 0xffff relocs + OVFL bit.
        let mut name = [0u8; 8];
        name[..5].copy_from_slice(b".text");
        buf.extend_from_slice(&name);
        buf.extend_from_slice(&0u32.to_le_bytes()); // virtual_size
        buf.extend_from_slice(&0u32.to_le_bytes()); // virtual_address
        buf.extend_from_slice(&8u32.to_le_bytes()); // size_of_raw_data
        buf.extend_from_slice(&(data_off as u32).to_le_bytes());
        buf.extend_from_slice(&(reloc_off as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // linenumbers
        buf.extend_from_slice(&0xffffu16.to_le_bytes()); // number_of_relocations
        buf.extend_from_slice(&0u16.to_le_bytes()); // number_of_linenumbers
        let chars = IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_LNK_NRELOC_OVFL;
        buf.extend_from_slice(&chars.to_le_bytes());

        // Section bytes (8 B)
        buf.extend_from_slice(&[0x90; 8]);

        // Relocations: sentinel (count=3), then 2 real relocations at VA 0 and 4.
        for (va, sym, kind) in
            [(3u32, 0u32, 0u16), (0, 0, IMAGE_REL_AMD64_REL32), (4, 0, IMAGE_REL_AMD64_REL32)]
        {
            buf.extend_from_slice(&va.to_le_bytes());
            buf.extend_from_slice(&sym.to_le_bytes());
            buf.extend_from_slice(&kind.to_le_bytes());
        }

        // 1 symbol (`foo`, section 1, external) + 4-byte empty string table.
        let mut sname = [0u8; 8];
        sname[..3].copy_from_slice(b"foo");
        buf.extend_from_slice(&sname);
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&1i16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.push(IMAGE_SYM_CLASS_EXTERNAL);
        buf.push(0);
        buf.extend_from_slice(&4u32.to_le_bytes());

        let obj = parse("ovfl.obj", &buf).expect("LNK_NRELOC_OVFL object must parse");
        assert_eq!(obj.sections[0].relocations.len(), 2);
        assert_eq!(obj.sections[0].relocations[0].virtual_address.get(), 0);
        assert_eq!(obj.sections[0].relocations[1].virtual_address.get(), 4);
    }

    #[test]
    fn bigobj_header_and_20byte_symbols_parse() {
        // Synthesize a minimal COFF BigObj with 2 sections and a 20-byte
        // SymbolRecordBigObj referencing section 2 plus an auxiliary record.
        let mut buf = Vec::new();
        let num_sections = 2u32;
        let shdr_off = 56usize;
        let data_off = shdr_off + num_sections as usize * 40;
        let sym_off = data_off + 4;
        let num_syms = 2u32;

        // AnonObjectHeaderBigObj (56 B)
        buf.extend_from_slice(&0u16.to_le_bytes()); // sig1
        buf.extend_from_slice(&0xffffu16.to_le_bytes()); // sig2
        buf.extend_from_slice(&2u16.to_le_bytes()); // version
        buf.extend_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes()); // time_date_stamp
        buf.extend_from_slice(&BIGOBJ_MAGIC);
        buf.extend_from_slice(&0u32.to_le_bytes()); // size_of_data
        buf.extend_from_slice(&0u32.to_le_bytes()); // flags
        buf.extend_from_slice(&0u32.to_le_bytes()); // metadata_size
        buf.extend_from_slice(&0u32.to_le_bytes()); // metadata_offset
        buf.extend_from_slice(&num_sections.to_le_bytes());
        buf.extend_from_slice(&(sym_off as u32).to_le_bytes());
        buf.extend_from_slice(&num_syms.to_le_bytes());
        assert_eq!(buf.len(), 56);

        // Two SectionHeaders (40 B each)
        for idx in 0..2u32 {
            let mut name = [0u8; 8];
            name[..5].copy_from_slice(if idx == 0 { b".text" } else { b".data" });
            buf.extend_from_slice(&name);
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&(if idx == 0 { 4u32 } else { 0u32 }).to_le_bytes());
            buf.extend_from_slice(&(if idx == 0 { data_off as u32 } else { 0u32 }).to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u32.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            buf.extend_from_slice(&0u16.to_le_bytes());
            let chars = if idx == 0 {
                IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE
            } else {
                IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ
            };
            buf.extend_from_slice(&chars.to_le_bytes());
        }
        buf.extend_from_slice(&[0xc3, 0x90, 0x90, 0x90]); // 4 B section data

        // 1 symbol (20 B) + 1 aux (20 B)
        let mut sname = [0u8; 8];
        sname[..6].copy_from_slice(b"bigsym");
        buf.extend_from_slice(&sname);
        buf.extend_from_slice(&0u32.to_le_bytes()); // value
        buf.extend_from_slice(&2i32.to_le_bytes()); // section_number (i32)
        buf.extend_from_slice(&0u16.to_le_bytes()); // symbol_type
        buf.push(IMAGE_SYM_CLASS_EXTERNAL);
        buf.push(1); // 1 aux record
        buf.extend_from_slice(&[0u8; 20]); // 20-byte aux
        buf.extend_from_slice(&4u32.to_le_bytes()); // empty string table

        assert!(is_bigobj(&buf));
        assert!(!crate::import::is_import_member(&buf));
        let obj = parse("big.obj", &buf).expect("COFF BigObj must parse");
        assert_eq!(obj.sections.len(), 2);
        assert_eq!(obj.symbols.len(), 1);
        assert_eq!(obj.symbols[0].name, b"bigsym");
        assert_eq!(obj.symbols[0].record.section_number.get(), 2);
        assert_eq!(obj.symbols[0].aux.len(), 20);
        assert!(obj.is_bigobj());
    }

    #[test]
    fn unsigned_16bit_section_numbers_above_32767_parse() {
        let mut sym = SymbolRecord {
            name: *b"sec\0\0\0\0\0",
            value: U32::new(0),
            section_number: I16::new(0),
            symbol_type: U16::new(0),
            storage_class: IMAGE_SYM_CLASS_EXTERNAL,
            number_of_aux_symbols: 0,
        };
        for (raw, expected) in [
            (0u16, 0i32),
            (1u16, 1i32),
            (0x8000u16, 32768i32),
            (0xFEFFu16, 65279i32),
            (0xFFFFu16, IMAGE_SYM_ABSOLUTE),
            (0xFFFEu16, IMAGE_SYM_DEBUG),
        ] {
            sym.section_number = I16::new(raw as i16);
            let parsed = ParsedSymbolRecord::from(&sym);
            assert_eq!(parsed.section_number.get(), expected, "raw={raw:#x}");
        }
    }

    #[test]
    fn base64_long_section_name_decodes() {
        // String table starts with 4-byte size, so offset 4 is `//AAAAAE` in
        // COFF's base-64 long section name encoding (used when offset >= 10^7).
        let long_name = b".text$base64_long_section_name\0";
        let strtab_size = (4 + long_name.len()) as u32;
        let mut buf = Vec::new();
        let sym_off = 20 + 40;
        buf.extend_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&(sym_off as u32).to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes());

        // SectionHeader with `//AAAAAE` (base-64 offset 4)
        buf.extend_from_slice(b"//AAAAAE");
        buf.extend_from_slice(&[0u8; 32]);
        buf.extend_from_slice(&strtab_size.to_le_bytes());
        buf.extend_from_slice(long_name);

        let obj = parse("b64.obj", &buf).expect("base-64 long section name must parse");
        assert_eq!(obj.sections[0].name, b".text$base64_long_section_name");
    }

    #[test]
    fn weak_nolib_externals_validates_search_type_and_target() {
        let mut bytes = vec![0u8; 20];
        bytes[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bytes[8..12].copy_from_slice(&20u32.to_le_bytes());

        let mk_sym = |name: &[u8; 8], sec: i16, class: u8, aux_cnt: u8| {
            let mut r = [0u8; 18];
            r[0..8].copy_from_slice(name);
            r[12..14].copy_from_slice(&sec.to_le_bytes());
            r[16] = class;
            r[17] = aux_cnt;
            r
        };
        let mk_aux = |tag_index: u32, search_type: u32| {
            let mut a = [0u8; 18];
            a[0..4].copy_from_slice(&tag_index.to_le_bytes());
            a[4..8].copy_from_slice(&search_type.to_le_bytes());
            a
        };

        let records: Vec<[u8; 18]> = vec![
            // index 0: valid external target
            mk_sym(b"target\0\0", 0, IMAGE_SYM_CLASS_EXTERNAL, 0),
            // index 1: debug target (invalid for weak external)
            mk_sym(b"dbg\0\0\0\0\0", IMAGE_SYM_DEBUG as i16, IMAGE_SYM_CLASS_EXTERNAL, 0),
            // index 2..3: SEARCH_NOLIBRARY (1) -> included
            mk_sym(b"w_nolib\0", 0, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1),
            mk_aux(0, IMAGE_WEAK_EXTERN_SEARCH_NOLIBRARY),
            // index 4..5: SEARCH_LIBRARY (2) -> excluded
            mk_sym(b"w_lib\0\0\0", 0, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1),
            mk_aux(0, IMAGE_WEAK_EXTERN_SEARCH_LIBRARY),
            // index 6..7: SEARCH_ALIAS (3) with high bits set (0x13) -> included (& 0xf)
            mk_sym(b"w_alias\0", 0, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1),
            mk_aux(0, IMAGE_WEAK_EXTERN_SEARCH_ALIAS | 0x10),
            // index 8..9: dangling TagIndex -> excluded
            mk_sym(b"w_badidx", 0, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1),
            mk_aux(999, IMAGE_WEAK_EXTERN_SEARCH_NOLIBRARY),
            // index 10..11: IMAGE_SYM_DEBUG target -> excluded
            mk_sym(b"w_dbg\0\0\0", 0, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1),
            mk_aux(1, IMAGE_WEAK_EXTERN_SEARCH_ALIAS),
            // index 12..13: an unknown search kind still supplies an alternate.
            mk_sym(b"w_other\0", 0, IMAGE_SYM_CLASS_WEAK_EXTERNAL, 1),
            mk_aux(0, 0xf),
        ];
        bytes[12..16].copy_from_slice(&(records.len() as u32).to_le_bytes());
        for r in records {
            bytes.extend_from_slice(&r);
        }
        bytes.extend_from_slice(&4u32.to_le_bytes());

        let obj = parse("weak_nolib.obj", &bytes).unwrap();
        let target = b"target".as_slice();
        assert_eq!(
            obj.weak_externals(),
            [
                (b"w_nolib".as_slice(), target),
                (b"w_lib".as_slice(), target),
                (b"w_alias".as_slice(), target),
                (b"w_other".as_slice(), target),
            ]
        );
        assert_eq!(obj.weak_nolib_externals(), [b"w_nolib".as_slice(), b"w_alias".as_slice()]);
    }
}
