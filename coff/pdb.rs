//! The PDB that `/DEBUG` writes: enough of the MSF container and of the
//! streams every tool looks for that the file opens without an error, and the
//! debug directory in the image names a PDB that exists.
//!
//! The layout and the field values are the ones measured out of `lld-link`'s
//! own file in 段階4-B-i, 4-B-iv, 4-B-v, 4-B-vi, 4-B-ix and 4-B-x -- not
//! invented ones: the PDB stream says version 20000404 (the only value LLVM has
//! observed) and feature code 20140508, the DBI stream says -1 and 19990903 with
//! machine 0x8664, TPI and IPI say 20040203 with a 56-byte header, and a module
//! stream opens with the signature 4 that marks C13 line information. The GUID
//! and the age are shared with the `RSDS` record written into the image, which
//! is how a debugger pairs the two files.
//!
//! Each input object is named: the DBI stream holds one module record per input
//! with the byte ranges it contributed, and each module gets its own stream
//! holding an `S_OBJNAME` record. What those streams do not yet hold is the
//! objects' CodeView symbols and line information -- that needs the type indices
//! in `.debug$T` to be renumbered, which is the next step and is recorded in
//! `COFF_PROGRESS.md`.

use crate::coff::*;
use std::collections::HashMap;

/// The block size of the internal file system. LLVM only handles 4096.
const BLOCK: usize = 4096;

const MAGIC: &[u8] = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\0\0\0";

/// The stream holding the old MSF directory: kept present and empty, because
/// every reader counts the streams by index.
const STREAM_OLD_DIRECTORY: usize = 0;
/// The PDB stream: its header, the named stream map, and the feature codes.
const STREAM_PDB: usize = 1;
/// The type and id streams have fixed indices; the DBI stream names the modules.
const STREAM_TPI: usize = 2;
const STREAM_DBI: usize = 3;
const STREAM_IPI: usize = 4;
const STREAM_LINK_INFO: usize = 5;
const STREAM_NAMES: usize = 6;
/// Module streams follow the fixed ones, one per input object.
const FIRST_MODULE_STREAM: usize = 7;

/// Whether a module's line subsections are written. One constant drives both
/// the bytes and the `C13ByteSize` that declares them, because a DBI that
/// declares line bytes the stream does not hold reads as corrupt.
const LINES: bool = true;

/// The record kind that carries the build environment as name/value pairs.
/// `llvm-pdbutil` prints no name for it, so only the measured number and the
/// framing of its body are claimed here (段階4-B-xxv).
pub const S_ENVBLOCK: u16 = 0x113d;

/// The CodeView record type naming the object file a module came from.
pub const S_OBJNAME: u16 = 0x1101;
/// How the file was compiled, and the record opening a global function's scope.
/// The object's own copies move into a module stream unchanged except for what
/// its relocations point at (段階4-B-xxii).
pub const S_COMPILE3: u16 = 0x113c;
pub const S_GPROC32_ID: u16 = 0x1147;
/// The version stamped on the section contribution substream.
const SECTION_CONTRIBUTION_VERSION: u32 = 0xEFFE_0000 + 19970605;

fn put32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// A byte range one input contributed to the image: which output section, where
/// in it, how long, and what the section's characteristics say about it.
#[derive(Debug, Clone, Copy)]
pub struct Contribution {
    pub section: u16,
    pub offset: u32,
    pub length: u32,
    pub characteristics: u32,
    /// The checksum `lld-link` carries in the row for a chunk of input: a
    /// JamCRC over the bytes that chunk contributes to the image, after
    /// relocation (`createSectionContrib` in `lld/COFF/PDB.cpp`, 段階4-B-VS-CROSS).
    pub data_crc: u32,
}

/// An input object as the PDB names it: the path the linker was given for it,
/// the ranges of the image it holds, and whether it carries CodeView at all.
/// An object without CodeView gets no module stream: `lld-link` writes -1 in
/// `ModuleSymStream` and 0 in `SymByteSize` for those, which is what a debugger
/// reads as "this compiland contributed no debug info" (measured on a link of
/// the rel32 fixtures, where both objects show `debug stream: 65535`).
#[derive(Clone, Debug)]
pub struct Module<'a> {
    pub name: &'a str,
    /// The object file the module came from. `lld-link` leaves this empty for
    /// the synthetic `* Linker *` module and equal to the name for real inputs
    /// (measured: its record is 76 bytes against our 86 when we repeat the name).
    pub obj_name: &'a str,
    pub has_debug_info: bool,
    pub contributions: Vec<Contribution>,
    /// The input's own symbol records, already concatenated in the order the
    /// object holds them. An input built with `-g` brings them (the 0xF1
    /// sections of its `.debug$S`, measured as 336 bytes of eight records for
    /// the CodeView fixture), and `lld-link` puts exactly those bytes into the
    /// module stream -- it adds no records of its own. Empty means the input
    /// carries no CodeView, and the module gets the single `S_OBJNAME` we write.
    pub symbols: Vec<u8>,
    /// The line and counted-table subsections of the object's CodeView, copied
    /// with their kind and size words. `lld-link` appends them after the symbol
    /// records and counts the whole run in `C13ByteSize`: measured on the
    /// CodeView fixture, its stream holds `0xf2, 48, <bytes>` then `0xf4, 24,
    /// <bytes>` = 88 bytes, and `C13ByteSize` says 88 (段階4-B-xxviii).
    pub lines: Vec<u8>,
    /// How many source files this module names. Line information **has to be
    /// declared together with a file table**: copying the line subsections
    /// while the count stayed zero made `llvm-pdbutil dump --symbols` crash with
    /// an access violation (0xC0000005) rather than report a short stream, on a
    /// stream that is otherwise byte-for-byte the size of `lld-link`'s
    /// (段階4-B-xxviii). Until the file table is written, a module with a count
    /// of zero keeps its line bytes out of the stream.
    pub source_file_count: u16,
    /// The names of those source files, in the order the object lists them. The
    /// DBI's file info substream holds them once each, and the per-module counts
    /// point into that run (段階4-B-xxxi).
    pub source_files: Vec<String>,
    /// The files its line tables reference, which is what the DBI's global file
    /// table names. Empty when the module has no line information (段階4-FILEMAP).
    pub referenced_files: Vec<String>,
}

/// The PDB stream: version, signature, age, GUID, then the named stream map and
/// the feature codes. The map is a buffer of NUL-terminated names followed by a
/// serialized hash table; the pattern written here is the one read out of
/// `lld-link`'s file -- a bucket count, a maximum value size, a present bit
/// vector of one word, an empty deleted vector, then (name offset, stream
/// index) pairs and a terminating zero word.
fn pdb_stream(guid: &[u8; 16], age: u32, signature: u32) -> Vec<u8> {
    let mut out = Vec::new();
    put32(&mut out, 20000404); // VC70: the only version observed in the wild.
    put32(&mut out, signature);
    put32(&mut out, age);
    out.extend_from_slice(guid);
    let mut buffer = Vec::new();
    let mut offsets = Vec::new();
    for name in ["/LinkInfo", "/names"] {
        offsets.push(buffer.len() as u32);
        buffer.extend_from_slice(name.as_bytes());
        buffer.push(0);
    }
    put32(&mut out, buffer.len() as u32);
    out.extend_from_slice(&buffer);
    put32(&mut out, 2); // BucketCount, as `lld-link` writes it.
    put32(&mut out, 4); // MaxValueSize.
    put32(&mut out, 1); // Present bit vector: one word...
    put32(&mut out, 0b0110); // ...holding the two occupied buckets.
    put32(&mut out, 0); // Deleted bit vector: no words.
    for (offset, index) in offsets.iter().zip([STREAM_LINK_INFO as u32, STREAM_NAMES as u32]) {
        put32(&mut out, *offset);
        put32(&mut out, index);
    }
    put32(&mut out, 0); // The zero word that ends the chains.
    put32(&mut out, 20140508); // VC140: the file has an IPI stream.
    out
}

/// A type or id stream holding no records. The header is 56 bytes; a hash
/// The type records of an object's `.debug$T`, in the order the object lists
/// them: the first one is the object's type index `0x1000`. Measured on a clang
/// object, the section is a version word (`04 00 00 00`) and then the records
/// **back to back** -- clang writes no table of offsets, so the index is the
/// position in this run. A record's length word counts its kind, and the record
/// ends on four bytes (段階4-B-xxxiii).
pub fn type_records(bytes: &[u8]) -> Result<Vec<&[u8]>, String> {
    if bytes.len() < 8 {
        return Err("the type section is too short to hold a record".to_owned());
    }
    let mut at = 4;
    let mut out = Vec::new();
    while at + 4 <= bytes.len() {
        let len = u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
        if len < 2 {
            return Err("a type record declares no kind".to_owned());
        }
        let extent = (2 + len).next_multiple_of(4);
        if at + extent > bytes.len() {
            return Err("a type record runs past the end of the section".to_owned());
        }
        out.push(&bytes[at..at + extent]);
        at += extent;
    }
    Ok(out)
}

/// Whether a type record belongs to the id stream (IPI) rather than the type
/// stream (TPI). `lld-link` splits the object's records this way: the
/// `LF_*_ID` kinds and `LF_BUILDINFO` land in the IPI, `LF_ARGLIST` and
/// `LF_PROCEDURE` in the TPI, each group keeping the object's order
/// (measured: the object's 12 records become 4 TPI plus 8 IPI records).
/// Whether a type record belongs to the IPI stream rather than the TPI one.
/// `lld-link` follows CodeView here: the id records -- `LF_FUNC_ID`,
/// `LF_MFUNC_ID`, `LF_BUILDINFO`, `LF_SUBSTR_LIST`, `LF_STRING_ID`,
/// `LF_UDT_SRC_LINE`, `LF_UDT_MOD_SRC_LINE` -- all number from 0x1600, and
/// every other kind, class, structure and union records included, goes to the
/// TPI stream (measured on the tags fixture: `lld-link` puts four
/// `LF_STRUCTURE` records at 0x1505 in its TPI, where a threshold of 0x1500
/// had been sending them to the IPI 段階4-B-TPIROUTING).
pub fn is_id_type(kind: u16) -> bool {
    kind >= 0x1600
}

/// The merged TPI and IPI bodies, and for every input the map from an object's
/// type index to the index in the stream it ended up in. Records that are the
/// same bytes are shared, which is what shifts the later indices the way
/// `lld-link`'s do (段階4-B-xxxiii).
#[derive(Default, Debug)]
pub struct TypeStreams {
    pub tpi: Vec<u8>,
    pub ipi: Vec<u8>,
    pub tpi_end: u32,
    pub ipi_end: u32,
    /// `maps[input][object index - 0x1000]` is the stream the record ended up in
    /// and its merged index there. Both streams number from `0x1000`, so a
    /// reader has to know which stream a field cites: that is this flag.
    pub maps: Vec<Vec<(bool, u32)>>,
    /// Input-local LF_FUNC_ID and LF_MFUNC_ID indices and the types they name.
    pub function_types: Vec<HashMap<u32, u32>>,
}

pub fn merge_types(records: &[Vec<&[u8]>]) -> TypeStreams {
    // Nothing is held back: every record of every input is a candidate.
    let keep: Vec<std::collections::HashSet<usize>> = records
        .iter()
        .map(|input| (0..input.len()).collect::<std::collections::HashSet<_>>())
        .collect();
    merge_types_pruned(records, &keep)
}

/// The same merge, but only for the records each input says to keep. A record
/// whose object never cites -- directly or through records it cites -- names no
/// type a debugger can ask for, and `lld-link` leaves those out: measured, 64%
/// of our TPI bytes and 48% of the IPI ones were unreachable from the emitted
/// symbol records (段階4-TPISIZE6).
pub fn merge_types_pruned(
    records: &[Vec<&[u8]>],
    keep: &[std::collections::HashSet<usize>],
) -> TypeStreams {
    let mut out = TypeStreams { maps: Vec::new(), ..Default::default() };
    let mut seen: std::collections::HashMap<&[u8], u32> = std::collections::HashMap::new();
    // First pass: give every distinct record an index, in the order they first
    // appear. Identical records share one index, which is what shifts the later
    // numbers the way `lld-link`'s do.
    for (input_index, input) in records.iter().enumerate() {
        let empty = std::collections::HashSet::new();
        let keep = keep.get(input_index).unwrap_or(&empty);
        let mut map = Vec::with_capacity(input.len());
        let mut function_types = HashMap::new();
        for (position, record) in input.iter().enumerate() {
            if !keep.contains(&position) {
                // A record nothing kept cites still takes a slot, so the map
                // stays aligned with the object's own numbering.
                map.push((false, 0));
                continue;
            }
            let kind = u16::from_le_bytes([record[2], record[3]]);
            if matches!(kind, 0x1601 | 0x1602)
                && let Some(ty) = record.get(8..12)
            {
                function_types
                    .insert(0x1000 + map.len() as u32, u32::from_le_bytes(ty.try_into().unwrap()));
            }
            let ipi = is_id_type(kind);
            let index = *seen.entry(*record).or_insert_with(|| {
                let next = if ipi {
                    if out.ipi_end == 0 { 0x1000 } else { out.ipi_end }
                } else if out.tpi_end == 0 {
                    0x1000
                } else {
                    out.tpi_end
                };
                if ipi {
                    out.ipi_end = next + 1;
                } else {
                    out.tpi_end = next + 1;
                }
                next
            });
            map.push((ipi, index));
        }
        out.maps.push(map);
        out.function_types.push(function_types);
    }
    // Second pass: write the bodies, rewriting the citations *inside* them. An
    // object's records name each other by the object's own numbers, so leaving
    // them made `llvm-pdbutil dump --symbols` crash even when the symbol
    // records had already been rewritten (段階4-B-xxxiv).
    // Keyed on the object's own bytes: an identical record reaching here a
    // second time was already emitted under its shared index, so no copy is
    // needed to notice that (段階4-TYPES2).
    let mut written: std::collections::HashSet<&[u8]> = std::collections::HashSet::new();
    // Measuring only: how many records become byte-identical *after* their
    // interior indices are rewritten. Those are duplicates the first pass
    // cannot see, and `lld-link`'s type table merges them (段階4-TPISIZE).
    let mut bodies: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    let mut late_duplicates = 0usize;
    let mut late_bytes = 0usize;
    for (input_index, (input, map)) in records.iter().zip(&out.maps).enumerate() {
        let empty = std::collections::HashSet::new();
        let keep = keep.get(input_index).unwrap_or(&empty);
        for (position, record) in input.iter().enumerate() {
            if !keep.contains(&position) {
                continue;
            }
            if !written.insert(*record) {
                continue; // Already emitted under its shared index.
            }
            let mut copy = record.to_vec();
            rewrite_type_record(&mut copy, map);
            if !bodies.insert(copy.clone()) {
                late_duplicates += 1;
                late_bytes += copy.len();
            }
            if is_id_type(u16::from_le_bytes([copy[2], copy[3]])) {
                out.ipi.extend_from_slice(&copy);
            } else {
                out.tpi.extend_from_slice(&copy);
            }
        }
    }
    if std::env::var_os("MOLD_PDB_PARTS").is_some() {
        eprintln!(
            "mold-link: types: tpi={} B ipi={} B records={} post-rewrite duplicates={} ({} B)",
            out.tpi.len(),
            out.ipi.len(),
            seen.len(),
            late_duplicates,
            late_bytes,
        );
    }
    out
}

/// Rewrite the type indices a type record cites in its own body.
///
/// A record starts with two bytes of length and two of leaf; "content" below
/// is what follows, so a field LLVM's `TypeIndexDiscovery.cpp` reports at
/// content offset *n* sits at record offset *n + 4*. That file is the table
/// `lld-link` merges with, so following it is what makes our streams agree
/// with lld's byte for byte. Two earlier measurements here were wrong and
/// hidden by single-object links: `LF_PROCEDURE`'s return type sits at
/// content 0 (not 6), and `LF_POINTER`'s referent at content 0 with the
/// attributes after it -- the merged PDB of a `format!`-using Cargo build
/// cited the pointer record *itself* because we rewrote the attributes word
/// instead (段階3-RUSTPDB, found on the same `.rcgu.o` through both linkers:
/// lld rewrote `record[4]` from `0x1001` to `0x1000`, we left it).
fn rewrite_type_record(record: &mut [u8], map: &[(bool, u32)]) {
    let word = |record: &[u8], at: usize| -> Option<u32> {
        if at + 4 > record.len() {
            return None;
        }
        Some(u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]]))
    };
    let cite = |record: &mut [u8], at: usize, want_ipi: bool| {
        let Some(cited) = word(record, at) else { return };
        if cited < 0x1000 {
            return; // A primitive type: no rewriting.
        }
        let Some(&(ipi, merged)) = map.get(cited as usize - 0x1000) else { return };
        if ipi != want_ipi {
            return;
        }
        record[at..at + 4].copy_from_slice(&merged.to_le_bytes());
    };
    // An encoded integer (LF_NUMERIC family): two bytes of leaf plus a fixed
    // payload, the sizes from `getEncodedIntegerLength`. None means the walk
    // runs past the record, which stops it rather than guessing.
    let encoded_length = |record: &[u8], at: usize| -> Option<usize> {
        if at + 2 > record.len() {
            return None;
        }
        let leaf = u16::from_le_bytes([record[at], record[at + 1]]);
        if leaf < 0x8000 {
            return Some(2); // A plain value.
        }
        const SIZES: [usize; 11] = [1, 2, 2, 4, 4, 4, 8, 10, 16, 8, 8];
        let payload = *SIZES.get(usize::from(leaf - 0x8000))?;
        if at + 2 + payload > record.len() {
            return None;
        }
        Some(2 + payload)
    };
    let name_length = |record: &[u8], at: usize| -> Option<usize> {
        let rest = record.get(at..)?;
        let end = rest.iter().position(|byte| *byte == 0)?;
        Some(end + 1)
    };
    let is_introducing_virtual = |attrs: u16| matches!((attrs & 0x1c) >> 2, 4 | 6);
    let kind = u16::from_le_bytes([record[2], record[3]]);
    match kind {
        // LF_MODIFIER: the type it qualifies, then the const/volatile bits.
        0x1001 => cite(record, 4, false),
        // LF_POINTER: the referent first and the attributes word after it
        // (content 0 and 4). A member pointer -- mode 2 or 3 out of bits 5..7
        // of the attributes -- names its class in the word after them.
        0x1002 => {
            cite(record, 4, false);
            if let Some(attributes) = word(record, 8)
                && matches!((attributes >> 5) & 0x7, 2 | 3)
            {
                cite(record, 12, false);
            }
        }
        // LF_PROCEDURE: return type, convention and count, argument list.
        0x1008 => {
            cite(record, 4, false);
            cite(record, 12, false);
        }
        // LF_MFUNCTION: return, class and `this` pointer types, then after the
        // convention bytes the argument list.
        0x1009 => {
            cite(record, 4, false);
            cite(record, 8, false);
            cite(record, 12, false);
            cite(record, 20, false);
        }
        // LF_ARGLIST: a count and one entry per count.
        0x1201 => {
            let Some(count) = word(record, 4) else { return };
            for i in 0..count.min(4096) as usize {
                cite(record, 8 + i * 4, false);
            }
        }
        // LF_FIELDLIST: member records with **no** length words -- LLVM's
        // `handleFieldList` computes every member's extent from its kind and
        // then skips padding bytes (`>= 0xf0`, dropping `& 0xf`). The nested
        // leaf of an `LF_MEMBER` is four bytes into the member, after the
        // two bytes of kind and two of attributes.
        0x1203 => {
            let mut at = 4;
            while at + 4 <= record.len() {
                let sub_kind = u16::from_le_bytes([record[at], record[at + 1]]);
                let measured = match sub_kind {
                    // LF_BCLASS, LF_BINTERFACE: kind, attributes, type, offset.
                    0x1400 | 0x151a => {
                        cite(record, at + 4, false);
                        encoded_length(record, at + 8).map(|rest| 8 + rest)
                    }
                    // LF_ENUMERATE: kind, attributes, value, name. No type.
                    0x1502 => encoded_length(record, at + 4).and_then(|rest| {
                        name_length(record, at + 4 + rest).map(|name| 4 + rest + name)
                    }),
                    // LF_MEMBER: kind, attributes, type, offset, name.
                    0x150d => {
                        cite(record, at + 4, false);
                        encoded_length(record, at + 8).and_then(|rest| {
                            name_length(record, at + 8 + rest).map(|name| 8 + rest + name)
                        })
                    }
                    // LF_METHOD: kind, count, the LF_METHODLIST index, name.
                    0x150f => {
                        cite(record, at + 4, false);
                        name_length(record, at + 8).map(|name| 8 + name)
                    }
                    // LF_ONEMETHOD: kind, attributes, type -- then a virtual
                    // base offset for introducing virtuals -- then the name.
                    0x1511 => {
                        cite(record, at + 4, false);
                        let attributes = u16::from_le_bytes([record[at + 2], record[at + 3]]);
                        let fixed = if is_introducing_virtual(attributes) { 12 } else { 8 };
                        name_length(record, at + fixed).map(|name| fixed + name)
                    }
                    // LF_NESTTYPE and LF_STMEMBER: kind, padding or
                    // attributes, type, name.
                    0x1510 | 0x150e => {
                        cite(record, at + 4, false);
                        name_length(record, at + 8).map(|name| 8 + name)
                    }
                    // LF_VBCLASS, LF_IVBCLASS: kind, attributes, two types and
                    // two encoded integers.
                    0x1401 | 0x1402 => {
                        cite(record, at + 4, false);
                        cite(record, at + 8, false);
                        encoded_length(record, at + 12).and_then(|first| {
                            encoded_length(record, at + 12 + first)
                                .map(|second| 12 + first + second)
                        })
                    }
                    // LF_VFUNCTAB and LF_INDEX: kind, padding, one type.
                    0x1409 | 0x1404 => {
                        cite(record, at + 4, false);
                        Some(8)
                    }
                    _ => return, // LLVM stops citing the rest as well.
                };
                let Some(size) = measured else { return };
                at += size;
                if at >= record.len() {
                    break;
                }
                if record[at] >= 0xf0 {
                    at += usize::from(record[at] & 0xf);
                }
            }
        }
        // LF_BITFIELD: the integral type it widens.
        0x1205 => cite(record, 4, false),
        // LF_METHODLIST: a run of methods -- attributes, padding, type, and a
        // virtual base offset for introducing virtuals.
        0x1206 => {
            let mut at = 4;
            while at + 8 <= record.len() {
                cite(record, at + 4, false);
                let attributes = u16::from_le_bytes([record[at], record[at + 1]]);
                at += if is_introducing_virtual(attributes) { 12 } else { 8 };
            }
        }
        // LF_ARRAY: element type and index type.
        0x1503 => {
            cite(record, 4, false);
            cite(record, 8, false);
        }
        // LF_CLASS, LF_STRUCTURE, LF_INTERFACE: count and properties, then the
        // field list, the forward reference and the vshape -- three type words
        // at content 4, 8 and 12, exactly what LLVM's merger cites. The names
        // that follow are plain text, not indices (段階3-RUSTPDB read from
        // `TypeRecordMapping.cpp`'s `mapNameAndUniqueName`).
        0x1504 | 0x1505 | 0x1519 => {
            cite(record, 8, false);
            cite(record, 12, false);
            cite(record, 16, false);
        }
        // LF_UNION cites only its field list; LF_ENUM its field list and the
        // underlying type.
        0x1506 => cite(record, 8, false),
        0x1507 => {
            cite(record, 8, false);
            cite(record, 12, false);
        }
        // LF_VFTABLE: the complete class and the class it overrides.
        0x151d => {
            cite(record, 4, false);
            cite(record, 8, false);
        }
        // LF_FUNC_ID: the enclosing id record and the function type.
        0x1601 => {
            cite(record, 4, true);
            cite(record, 8, false);
        }
        // LF_MFUNC_ID: the class and the function type.
        0x1602 => {
            cite(record, 4, false);
            cite(record, 8, false);
        }
        // LF_BUILDINFO: a count of id-stream entries.
        0x1603 => {
            if record.len() < 6 {
                return;
            }
            let count = u16::from_le_bytes([record[4], record[5]]) as usize;
            for i in 0..count.min(4096) {
                cite(record, 6 + i * 4, true);
            }
        }
        // LF_SUBSTR_LIST: a count of id-stream entries.
        0x1604 => {
            let Some(count) = word(record, 4) else { return };
            for i in 0..count.min(4096) as usize {
                cite(record, 8 + i * 4, true);
            }
        }
        // LF_STRING_ID: the enclosing id record.
        0x1605 => cite(record, 4, true),
        // LF_UDT_SRC_LINE: the type and the file id record.
        0x1606 => {
            cite(record, 4, false);
            cite(record, 8, true);
        }
        // LF_UDT_MOD_SRC_LINE: the type (its file field is a table entry).
        0x1607 => cite(record, 4, false),
        _ => {}
    }
}

/// The header of a type or id stream. [The layout](https://llvm.org/docs/PDB/TpiStream.html)
/// starts the indices at `0x1000`; `NumHashBuckets` is 262143 even when no hash
/// stream is written (measured against `lld-link`).
/// The hash stream a TPI or IPI stream refers to: the hash of every type
/// record in order, then the type-index offsets.
///
/// `lld-link` and `mspdbsrv` both write this, and LLVM's docs say a producer
/// should, because a debugger wants it: removing the reference from an
/// otherwise working `lld-link` PDB is enough for Visual Studio to stop
/// evaluating local variables (measured in 段階4-B-TPIHDR). `TpiStreamBuilder`
/// computes each value as `hash % 262143` (`MaxTpiHashBuckets - 1`, the same
/// count the header names), and `updateTypeIndexOffsets` puts an entry for the
/// first record and for every record that carries the table past an 8 KiB
/// boundary -- which is why a small stream has exactly one pair (段階4-B-TPIHASH).
fn type_hash_index(body: &[u8]) -> (Vec<u8>, usize, usize) {
    let mut out = Vec::new();
    let mut pairs = Vec::new();
    let mut at = 0usize;
    let mut count = 0u32;
    while at + 4 <= body.len() {
        let len = u16::from_le_bytes([body[at], body[at + 1]]) as usize;
        if len < 2 || at + 2 + len > body.len() {
            break;
        }
        let record = &body[at..at + 2 + len];
        put32(&mut out, record_hash(record) % 0x0003_FFFF);
        if count == 0 || (at + record.len()) / 8192 > at / 8192 {
            pairs.push((0x1000 + count, at as u32));
        }
        count += 1;
        at += record.len().next_multiple_of(4);
    }
    let values = out.len();
    for (index, offset) in pairs {
        put32(&mut out, index);
        put32(&mut out, offset);
    }
    let pairs = (out.len() - values) / 8;
    (out, values, pairs)
}

/// The hash of one type record (`hashTypeRecord` in LLVM). Every record kind
/// that the C and Rust fixtures produce is hashed as its own bytes --
/// `hashBufferV8`, the same JamCRC the section contributions use -- except the
/// two source-line records, which hash the four bytes of the type index they
/// name. Class, struct, union and enum records are hashed by name by
/// `lld-link`; not implemented here yet, and recorded as such (段階4-B-TPIHASH).
fn record_hash(record: &[u8]) -> u32 {
    let kind = u16::from_le_bytes([record[2], record[3]]);
    match kind {
        // LF_UDT_SRC_LINE: the UDT's four-byte index, hashed as a string.
        0x17 if record.len() >= 8 => {
            let index = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
            hash_string_v1(&index.to_le_bytes())
        }
        // LF_UDT_MOD_SRC_LINE: the same, from its own field.
        0x18 if record.len() >= 8 => {
            let index = u32::from_le_bytes([record[4], record[5], record[6], record[7]]);
            hash_string_v1(&index.to_le_bytes())
        }
        _ => jam_crc(record),
    }
}

/// `hashStringV1` from `llvm/DebugInfo/PDB/Native/Hash.h`: the form Microsoft's
/// own tools use, kept stable because version-1 file hashes are stored in PDBs.
fn hash_string_v1(text: &[u8]) -> u32 {
    const PRIME: u32 = 0x2000_0003;
    const MODULUS: u32 = 0x6820_8001;
    let mut result = 0u32;
    for byte in text {
        result = result.wrapping_mul(PRIME);
        result ^= MODULUS;
        result = result.wrapping_add(u32::from(*byte));
    }
    result = result.wrapping_mul(PRIME);
    result ^= MODULUS;
    result % MODULUS.wrapping_add(1)
}

/// Point a TPI or IPI header at its hash stream, filling in the three buffer
/// pairs the header holds. `TpiStreamBuilder::finalize` writes the values at
/// offset 0, leaves the (always empty here) adjustment buffer at the end of
/// them, and puts the index offsets after that.
fn set_type_hash(stream: &mut [u8], index: u16, values: usize, pairs: usize) {
    let at = 20; // HashStreamIndex.
    stream[at..at + 2].copy_from_slice(&index.to_le_bytes());
    if index == u16::MAX {
        return;
    }
    let words: [u32; 5] = [
        values as u32,      // HashValueBuffer.Length
        values as u32,      // IndexOffsetBuffer.Offset
        (pairs * 8) as u32, // IndexOffsetBuffer.Length
        values as u32,      // HashAdjBuffer.Offset
        0,                  // HashAdjBuffer.Length
    ];
    for (n, value) in words.into_iter().enumerate() {
        let at = 36 + n * 4;
        stream[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
}

fn type_stream(body: &[u8], end: u32) -> Vec<u8> {
    let mut out = Vec::new();
    put32(&mut out, 20040203); // V80.
    put32(&mut out, 56); // HeaderSize.
    put32(&mut out, 0x1000); // TypeIndexBegin: below this, indices are reserved.
    put32(&mut out, if end == 0 { 0x1000 } else { end }); // TypeIndexEnd.
    put32(&mut out, body.len() as u32); // TypeRecordBytes.
    put16(&mut out, u16::MAX); // HashStreamIndex.
    put16(&mut out, u16::MAX); // HashAuxStreamIndex.
    put32(&mut out, 4); // HashKeySize.
    // 262143 = 0x3FFFF: what `lld-link` writes even for an empty type stream.
    // Leaving it zero made `llvm-pdbutil dump --symbols` crash with an access
    // violation on our file -- swapping only this stream between the two PDBs
    // moved the crash back and forth, which is how it was pinned (段階4-B-xviii).
    put32(&mut out, 0x0003_FFFF);
    for _ in 0..6 {
        put32(&mut out, 0); // The three offset and length pairs.
    }
    debug_assert_eq!(out.len(), 56);
    out.extend_from_slice(body); // The records themselves.
    out
}

/// The symbol part of a module stream: the signature word, then the records.
/// A record's length word covers its kind word and its contents but not itself,
/// and the whole record -- length word included -- sits on a 4-byte boundary:
/// `lld-link`'s `S_OBJNAME` is `size = 72` for both a 61- and a 62-character
/// path. Rounding to 2 bytes instead left odd-length paths misaligned and
/// `llvm-pdbutil dump --symbols` reported "the stream is too short to perform
/// the requested operation" (段階4-B-xix).
fn symbol_part(module: &Module<'_>) -> Vec<u8> {
    let mut out = Vec::new();
    put32(&mut out, 4); // The only signature ever observed.
    if !module.symbols.is_empty() {
        out.extend_from_slice(&module.symbols);
        // The scopes are tied once the records sit at their final offsets:
        // the copy may have dropped whole procedures and padding was added
        // (段階3-RUSTPDB).
        fix_scope_links(&mut out);
        return out;
    }
    let name = module.name;
    let whole = (name.len() + 9).next_multiple_of(4); // length word + kind + body
    let content = whole - 2;
    put16(&mut out, content as u16);
    put16(&mut out, S_OBJNAME);
    put32(&mut out, 0); // The signature field of the record itself.
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while out.len() < 4 + 2 + content {
        out.push(0);
    }
    debug_assert_eq!(out.len(), 4 + 2 + content);
    out
}

/// The whole module stream: the symbols, then C11 and C13 line information
/// (none written yet), then the length of the global-references array.
/// [ModiStream](https://raw.githubusercontent.com/llvm/llvm-project/main/llvm/docs/PDB/ModiStream.md)
/// puts that last word after the line info, and `llvm-pdbutil` reads it even
/// when the stream ends here -- leaving it out made `dump --symbols` crash with
/// an access violation (0xC0000005) rather than report an error.
fn module_stream(module: &Module<'_>, local: &HashMap<u32, u32>) -> Vec<u8> {
    let mut out = symbol_part(module);
    // The line subsections are held back again. The type and id streams are now
    // written and read (`--types` 4 records, `--ids` 8, same sizes as
    // `lld-link`), and with them in place the module stream walks -- but
    // declaring the lines brings the access violation back on every fixture
    // (`%TEMP%\mold-c13open-*`), so a defect remains in the line information
    // itself, not in the type indices (段階4-B-xxxv).
    // The line subsections are held back: with them declared the module stream
    // is **byte-identical to `lld-link`'s** (552 B, no differing byte) and every
    // dump still crashes, so the defect is in the parts of the PDB outside the
    // module stream -- the DBI's other substreams (`SectionMap` is 4 B here and
    // 84 B in `lld-link`, `SectionContribution` 88 B vs 144 B) and the streams
    // `lld-link` adds (globals and the hash streams). `LINES` below also gates
    // `C13ByteSize`, so the two cannot drift apart. 段階4-B-xxxv.
    if LINES && module.source_file_count > 0 {
        // A PDB module names its files through `/names`, so the offsets the
        // object's checksum table carried have to be re-pointed on the way in
        // (段階4-B-xxxv).
        let mut body = module.lines.clone();
        rewrite_name_offsets(&mut body, local);
        out.extend_from_slice(&body);
    }
    put32(&mut out, 0); // GlobalRefsSize: no global references.
    out
}

/// Copies the subsections that carry line information -- `0xf2` and the counted
/// table `0xf4` -- with their kind and size words, each padded to four bytes.
/// `lld-link` keeps the framing (measured in 段階4-B-xxviii), so the byte count
/// of the result is what `C13ByteSize` has to report.
pub fn copy_line_sections(bytes: &[u8], dest: &mut Vec<u8>) -> Vec<RecordMap> {
    let mut maps = Vec::new();
    let Ok(subs) = subsections(bytes) else { return maps };
    for sub in subs {
        if sub.kind != crate::coff::CV_SECTION_LINES
            && sub.kind != crate::coff::CV_SECTION_COUNTED_TABLE
        {
            continue;
        }
        put32(dest, sub.kind);
        put32(dest, sub.bytes.len() as u32);
        // The contents start here: the object's relocations into this
        // subsection (the line block's `offset` and `section` words) have to be
        // applied at the moved position (段階4-B-xxxii).
        maps.push(RecordMap {
            from: sub.offset,
            to: dest.len(),
            len: sub.bytes.len(),
            kind: sub.kind as u16,
        });
        dest.extend_from_slice(sub.bytes);
        let pad = sub.bytes.len().next_multiple_of(4) - sub.bytes.len();
        dest.resize(dest.len() + pad, 0);
    }
    maps
}

/// One `ModInfo` record: the fixed 64 bytes and the two names. The nested
/// section contribution describes the first range the object contributed; the
/// full list is in its own substream.
fn mod_info_record(module: &Module<'_>, stream: u16, index: usize) -> Vec<u8> {
    let named = if module.has_debug_info { stream } else { u16::MAX };
    let symbols = if module.has_debug_info { symbol_part(module).len() as u32 } else { 0 };
    let mut out = Vec::new();
    put32(&mut out, 0); // Unused1.
    // The synthetic module's nested contribution says "there is none":
    // `lld-link` writes 0xffff for the section, 0xffffffff for the length and
    // 0xffff for the module index there, and keeps the real rows in the section
    // contributions substream alone (段階4-B-xxxv).
    let linker = module.obj_name.is_empty();
    let first = module.contributions.first();
    put16(&mut out, if linker { u16::MAX } else { first.map_or(0, |c| c.section) });
    put16(&mut out, 0); // Padding1.
    put32(&mut out, if linker { 0 } else { first.map_or(0, |c| c.offset) });
    put32(&mut out, if linker { u32::MAX } else { first.map_or(0, |c| c.length) });
    put32(&mut out, if linker { 0 } else { first.map_or(0, |c| c.characteristics) });
    put16(&mut out, if linker { u16::MAX } else { index as u16 }); // ModuleIndex.
    put16(&mut out, 0); // Padding2.
    // The nested contribution carries the same checksum as the module's first
    // row in the contributions substream (`setFirstSectionContrib` in lld,
    // 段階4-B-VERREC).
    put32(&mut out, if linker { 0 } else { first.map_or(0, |c| c.data_crc) }); // DataCrc.
    put32(&mut out, 0); // RelocCrc.
    put16(&mut out, 0); // Flags.
    put16(&mut out, named); // ModuleSymStream.
    put32(&mut out, symbols); // SymByteSize.
    put32(&mut out, 0); // C11ByteSize: only C13 is written.
    // C13ByteSize has to describe the bytes actually written below: declaring a
    // count while the line subsections are withheld leaves the DBI pointing past
    // the stream, which is how three integration tests failed once (段階4-B-xxxv).
    put32(
        &mut out,
        if LINES && module.source_file_count > 0 { module.lines.len() as u32 } else { 0 },
    );
    put16(&mut out, module.source_file_count); // SourceFileCount.
    put16(&mut out, 0); // Padding.
    put32(&mut out, 0); // Unused2.
    put32(&mut out, 0); // SourceFileNameIndex.
    put32(&mut out, 0); // PdbFilePathNameIndex.
    debug_assert_eq!(out.len(), 64);
    out.extend_from_slice(module.name.as_bytes());
    out.push(0);
    out.extend_from_slice(module.obj_name.as_bytes());
    out.push(0);
    out
}

/// The EC substream. `lld-link` puts the path of the PDB itself here, behind a
/// magic word and a version, and closes it with four words I have not decoded;
/// writing them as measured keeps the substream length consistent (91 bytes for
/// a 62-character path). Presence matters: without it the module list comes out
/// incomplete.
fn ec_stream(pdb_path: &str) -> Vec<u8> {
    let mut out = Vec::new();
    put32(&mut out, 0xEFFE_EFFE);
    put32(&mut out, 1);
    put32(&mut out, pdb_path.len() as u32 + 1);
    out.extend_from_slice(pdb_path.as_bytes());
    out.push(0);
    for word in [2u32, 1, 0, 1] {
        put32(&mut out, word);
    }
    out
}

/// The substreams written after the DBI header, in the order the format puts
/// them, with the lengths the header declares.
struct DbiParts {
    mod_info: Vec<u8>,
    contributions: Vec<u8>,
    /// Four bytes: two counts, both zero ("there are no segments to name").
    section_map: Vec<u8>,
    /// A table naming every module, sized the way `lld-link` sizes it.
    file_info: Vec<u8>,
    /// Eleven absent stream indices, as `lld-link` writes the twenty-two bytes.
    optional_header: Vec<u8>,
    ec: Vec<u8>,
}

/// The DBI stream: the 64-byte header naming its substreams. A stream index of
/// -1 means the thing it would name is absent.
fn dbi_stream(parts: &DbiParts, symbol_records: u16, globals: u16, publics: u16) -> Vec<u8> {
    let mut out = Vec::new();
    put32(&mut out, u32::MAX); // VersionSignature: seen as -1 everywhere.
    put32(&mut out, 19990903); // VersionHeader: V70.
    put32(&mut out, 1); // Age: equal to the PDB stream's.
    put16(&mut out, globals); // GlobalStreamIndex.
    put16(&mut out, 0x8e0b); // BuildNumber: the value `lld-link` states (36363).
    put16(&mut out, publics); // PublicStreamIndex.
    put16(&mut out, 0); // PdbDllVersion.
    put16(&mut out, symbol_records); // SymRecordStream.
    put16(&mut out, 0); // PdbDllRbld.
    put32(&mut out, parts.mod_info.len() as u32); // Module info.
    put32(&mut out, parts.contributions.len() as u32); // Section contributions.
    put32(&mut out, parts.section_map.len() as u32); // Section map.
    put32(&mut out, parts.file_info.len() as u32); // File info.
    put32(&mut out, 0); // Type server map: empty.
    put32(&mut out, 0); // MFCTypeServerIndex.
    put32(&mut out, parts.optional_header.len() as u32); // Optional debug header.
    put32(&mut out, parts.ec.len() as u32); // EC substream.
    put16(&mut out, 0); // Flags.
    put16(&mut out, IMAGE_FILE_MACHINE_AMD64); // Machine: 0x8664 for x64.
    put32(&mut out, 0); // Padding.
    debug_assert_eq!(out.len(), 64);
    // The order the substreams follow the header in is the order their lengths
    // are declared in, with the optional debug header last -- which is where
    // `lld-link`'s sits (measured: its last twenty-two bytes are its eleven
    // stream indices).
    out.extend_from_slice(&parts.mod_info);
    out.extend_from_slice(&parts.contributions);
    out.extend_from_slice(&parts.section_map);
    out.extend_from_slice(&parts.file_info);
    out.extend_from_slice(&parts.ec);
    out.extend_from_slice(&parts.optional_header);
    out
}

/// The section contribution substream: a version word and then 28 bytes per
/// range, in the same shape as the one nested in each `ModInfo`.
/// The CRC `lld-link` uses for a section contribution: CRC-32 in its reflected
/// form with an initial value of zero and no final inversion -- `JamCRC` in
/// LLVM, named for the jam test suite (`llvm/include/llvm/Support/CRC.h`,
/// 段階4-B-VS-CROSS).
pub fn jam_crc(bytes: &[u8]) -> u32 {
    const fn table() -> [u32; 256] {
        let mut table = [0u32; 256];
        let mut index = 0usize;
        while index < 256 {
            let mut crc = index as u32;
            let mut bit = 0;
            while bit < 8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 };
                bit += 1;
            }
            table[index] = crc;
            index += 1;
        }
        table
    }
    const TABLE: [u32; 256] = table();
    let mut crc = 0u32;
    for byte in bytes {
        crc = TABLE[((crc ^ *byte as u32) & 0xff) as usize] ^ (crc >> 8);
    }
    crc
}

fn contribution_stream(modules: &[Module<'_>]) -> Vec<u8> {
    // `lld-link` lists the rows by image section and then by offset within it,
    // not by module, so two compilands sharing a section interleave there
    // (measured on a two-compiland link, 段階4-B-xxxv).
    let mut rows: Vec<(u16, &Contribution)> = Vec::new();
    for (index, module) in modules.iter().enumerate() {
        for c in &module.contributions {
            rows.push((index as u16, c));
        }
    }
    rows.sort_by_key(|(_, c)| (c.section, c.offset));
    let mut out = Vec::new();
    put32(&mut out, SECTION_CONTRIBUTION_VERSION);
    for (index, c) in rows {
        put16(&mut out, c.section);
        put16(&mut out, 0); // Padding1.
        put32(&mut out, c.offset);
        put32(&mut out, c.length);
        put32(&mut out, c.characteristics);
        put16(&mut out, index); // ModuleIndex.
        put16(&mut out, 0); // Padding2.
        put32(&mut out, c.data_crc); // DataCrc.
        put32(&mut out, 0); // RelocCrc.
    }
    out
}

/// The DBI's section map. Measured on `lld-link` across three link layouts
/// (`%TEMP%\mold-smseries`: text only, text plus `.rdata`, two objects sharing
/// `.text`): the header states the row count twice, then one row per image
/// section and a closing terminator. A row is five words -- a flags word
/// (`0x10d` for a section that is executed, `0x109` for one that holds data),
/// the section number in the upper half of the second word, `0xFFFFFFFF`, a
/// zero, and the section's size in memory. The terminator repeats that shape
/// with `0x208`, the next section number, and `0xFFFFFFFF` as the size
/// (段階4-B-xxxv).
fn section_map_stream(headers: &[u8]) -> Vec<u8> {
    let count = headers.len() / 40;
    let mut out = Vec::new();
    put16(&mut out, (count + 1) as u16); // Rows, terminator included.
    put16(&mut out, (count + 1) as u16); // Repeated; why it is twice is unconfirmed.
    for index in 0..count {
        let at = index * 40;
        let word = |off: usize| {
            u32::from_le_bytes([
                headers[at + off],
                headers[at + off + 1],
                headers[at + off + 2],
                headers[at + off + 3],
            ])
        };
        // A section's flags decide the constant: executable code reads 0x10d
        // and data 0x109 in every layout measured.
        let flags = if word(36) & IMAGE_SCN_MEM_EXECUTE != 0 { 0x010d } else { 0x0109 };
        put32(&mut out, flags);
        put32(&mut out, ((index + 1) as u32) << 16);
        put32(&mut out, u32::MAX);
        put32(&mut out, 0);
        put32(&mut out, word(8)); // VirtualSize.
    }
    put32(&mut out, 0x0208);
    put32(&mut out, ((count + 1) as u32) << 16);
    put32(&mut out, u32::MAX);
    put32(&mut out, 0);
    put32(&mut out, u32::MAX);
    out
}

/// The global string table, named `/names`: a header, the bytes of the
/// NUL-terminated names, then a table of the registered offsets and a count.
/// `PDBStringTable::reload` in LLVM reads exactly that, and `lld-link`'s file
/// checks out against it: one source file gives `12 + 63 + [4][1,2,0,0] + [2]`
/// = 99 bytes (段階4-B-xxxv). `lld-link` registers **two** empty strings first
/// (an implicit one and the one its builder inserts), so the first real name
/// sits at offset 2 while an object's own table puts it at 1 -- and each
/// module's checksum offset is rewritten to the shared table's (段階4-B-VERREC:
/// keeping one empty string left a single byte differing from `lld-link`).
fn names_stream(names: &[String]) -> (Vec<u8>, HashMap<String, u32>) {
    let mut region: Vec<u8> = vec![0, 0];
    let mut offsets: HashMap<String, u32> = HashMap::new();
    for name in names {
        let at = region.len() as u32;
        region.extend_from_slice(name.as_bytes());
        region.push(0);
        offsets.insert(name.clone(), at);
    }
    // The ids the table holds: the empty string at offset 1 and every name.
    // The reader scans the whole array, so the slots do not have to match a
    // hash function -- only the values do.
    let mut ids: Vec<u32> = vec![1];
    ids.extend(names.iter().filter_map(|name| offsets.get(name).copied()));
    let buckets = ids.len().next_power_of_two().max(4);
    let mut out = Vec::new();
    put32(&mut out, 0xEFFE_EFFE); // `lld-link`'s own first word, measured.
    put32(&mut out, 1);
    put32(&mut out, region.len() as u32);
    out.extend_from_slice(&region);
    put32(&mut out, buckets as u32);
    for slot in 0..buckets {
        put32(&mut out, ids.get(slot).copied().unwrap_or(0));
    }
    put32(&mut out, ids.len() as u32); // NameCount
    (out, offsets)
}

/// The offsets the names of a source-names (`0xf3`) table sit at: an object's
/// checksum entries point into this run, and the table opens with an empty
/// string (measured on `two.obj`: the first name sits at offset 1).
pub fn file_name_offsets(names: &[String]) -> Vec<u32> {
    let mut at = 1u32;
    names
        .iter()
        .map(|name| {
            let offset = at;
            at += name.len() as u32 + 1;
            offset
        })
        .collect()
}

/// What each offset in one object's own name table means inside `/names`.
fn local_name_map(names: &[String], global: &HashMap<String, u32>) -> HashMap<u32, u32> {
    let mut map = HashMap::new();
    for (offset, name) in file_name_offsets(names).into_iter().zip(names) {
        if let Some(at) = global.get(name) {
            map.insert(offset, *at);
        }
    }
    map
}

/// Moves the file-name offsets inside a copied counted-table (`0xf4`) run: a
/// PDB module names its files through `/names`, not through the object's own
/// table, so every entry has to be re-pointed (段階4-B-xxxv).
fn rewrite_name_offsets(body: &mut [u8], map: &HashMap<u32, u32>) {
    let mut at = 0usize;
    while at + 8 <= body.len() {
        let kind = u32::from_le_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
        let len =
            u32::from_le_bytes([body[at + 4], body[at + 5], body[at + 6], body[at + 7]]) as usize;
        let start = at + 8;
        if start + len > body.len() {
            break;
        }
        if kind == CV_SECTION_COUNTED_TABLE {
            let run = &mut body[start..start + len];
            let mut p = 0usize;
            while p + 5 <= run.len() {
                let old = u32::from_le_bytes([run[p], run[p + 1], run[p + 2], run[p + 3]]);
                // An entry is a name offset, a one-byte kind, then the digest.
                // `two.obj` puts a length byte between the offset and the kind,
                // so both shapes are accepted (段階4-B-xxxv).
                let kind_at = if matches!(run[p + 4], 0 | 1 | 2 | 4) {
                    p + 4
                } else if p + 6 <= run.len() && matches!(run[p + 5], 0 | 1 | 2 | 4) {
                    p + 5
                } else {
                    break;
                };
                let size = match run[kind_at] {
                    1 => 16,
                    2 => 20,
                    4 => 32,
                    _ => 0,
                };
                if kind_at + 1 + size > run.len() {
                    break;
                }
                if let Some(new) = map.get(&old) {
                    run[p..p + 4].copy_from_slice(&new.to_le_bytes());
                }
                p = kind_at + 1 + size;
            }
        }
        at = start + len;
        while !at.is_multiple_of(4) && at < body.len() {
            at += 1;
        }
    }
}

/// One free block map: a bit per block, set where the block is free. Both
/// copies of the file hold the same bits, since it is written in one pass.
fn free_block_map(blocks: usize) -> Vec<u8> {
    let mut out = vec![0xffu8; BLOCK];
    for block in 0..blocks {
        if block / 8 < BLOCK {
            out[block / 8] &= !(1 << (block % 8));
        }
    }
    out
}

pub struct PublicSymbol<'a> {
    pub name: &'a [u8],
    pub section: u16,
    pub offset: u32,
    pub is_function: bool,
}

/// Builds the whole file: the superblock, the two free block maps, the block
/// naming the directory blocks, the directory, and the stream contents.
// One argument per group of streams the writer lays out; grouping them further
// would only move the same values around.
#[allow(clippy::too_many_arguments)]
pub fn build(
    image_with_zero_guid: &[u8],
    age: u32,
    signature: u32,
    pdb_path: &str,
    mut modules: Vec<Module<'_>>,
    section_headers: &[u8],
    prov: &Provenance<'_>,
    types: &TypeStreams,
    // The ranges the linker itself generated (the debug directory entry and the
    // CodeView record). `lld-link` attributes those bytes to the synthetic
    // `* Linker *` module in the DBI's section contributions (段階4-B-xxxv).
    linker_rows: &[Contribution],
    // The byte groups inside the image sections, as the inputs placed them.
    groups: &[Group],
    publics: &[PublicSymbol<'_>],
    // `MOLD_TIME=1` hands down a handle so the phases below can report under
    // the linker's `pdb_build` row (段階4-PDBBUILD). None keeps the timing out.
    timings: Option<&mold_common::perf::TimerHandle>,
) -> (Vec<u8>, [u8; 16]) {
    let child = |name| timings.map(|handle| handle.child(name));
    // `lld-link` always names one more module than the inputs: a synthetic
    // "* Linker *" holding the symbols the linker itself supplied. Measured on
    // a link of two objects, where `dump --modules` shows three entries; lld
    // gives that module a module stream of its own (段階4-B-xxv).
    // The caller hands the module list over so the synthetic module below can be
    // appended without deep-copying every input's symbol bytes: five hundred
    // modules amount to several megabytes, and copying them showed up as
    // milliseconds inside `pdb_build` (段階4-PDBBUILD2).
    {
        let _t_setup = child("pdb_module_setup");
        modules.push(Module {
            name: "* Linker *",
            obj_name: "",
            has_debug_info: true,
            contributions: linker_rows.to_vec(),
            symbols: linker_symbols(prov, section_headers, groups),
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        });
    }
    let contributions = {
        let _t_contributions = child("pdb_contributions");
        contribution_stream(&modules)
    };
    // The names the file shares: every module's source files, first appearance
    // winning, in module order. `/names` holds them, and each module's checksum
    // offsets are moved to sit in that table (段階4-B-xxxv). The set of names
    // already seen keeps this linear: comparing against the vector held the
    // linker for milliseconds on a link with 2,727 distinct paths (段階4-PDBBUILD2).
    let (names_bytes, name_offsets) = {
        let _t_names = child("pdb_names");
        let mut all_names: Vec<String> = Vec::new();
        let mut known: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for module in &modules {
            for name in &module.source_files {
                if known.insert(name.as_str()) {
                    all_names.push(name.clone());
                }
            }
        }
        names_stream(&all_names)
    };
    let mod_info = {
        let _t_mod_info = child("pdb_mod_info");
        let mut mod_info = Vec::new();
        let mut next_stream = FIRST_MODULE_STREAM;
        for (index, module) in modules.iter().enumerate() {
            mod_info.extend_from_slice(&mod_info_record(module, next_stream as u16, index));
            if module.has_debug_info {
                next_stream += 1;
            }
            // Each record has to start on a 4-byte boundary: `llvm-pdbutil` refuses
            // the file otherwise ("DBI MODI substream not aligned"), which is what
            // the padding that `lld-link` leaves between records is for.
            while mod_info.len() % 4 != 0 {
                mod_info.push(0);
            }
        }
        mod_info
    };
    // The optional debug header is eleven stream indices; slot 5 holds "a dump
    // of all section headers from the original executable" ([the docs](https://raw.githubusercontent.com/llvm/llvm-project/main/llvm/docs/PDB/DbiStream.md)),
    // which is what `llvm-pdbutil dump --section-contribs` reads section names
    // from. Without it the dump fails ("PDB does not contain the requested
    // image section header type"); `lld-link` writes it as its own stream.
    let mut optional_header = vec![0xffu8; 22];
    if !section_headers.is_empty() {
        let index = (FIRST_MODULE_STREAM
            + modules.iter().filter(|module| module.has_debug_info).count())
            as u16;
        optional_header[10] = (index & 0xff) as u8;
        optional_header[11] = ((index >> 8) & 0xff) as u8;
    }
    let parts = DbiParts {
        mod_info,
        contributions,
        section_map: section_map_stream(section_headers),
        file_info: file_info_stream(&modules),
        optional_header,
        ec: ec_stream(pdb_path),
    };
    // `MOLD_PDB_PARTS=1` reports how the DBI stream is filled, so a size gap
    // against another linker can be traced to one substream (段階4-PDBSPLIT).
    if std::env::var_os("MOLD_PDB_PARTS").is_some() {
        eprintln!(
            "mold-link: DBI parts: mod_info={} contributions={} section_map={} file_info={} \
             optional_header={} ec={}",
            parts.mod_info.len(),
            parts.contributions.len(),
            parts.section_map.len(),
            parts.file_info.len(),
            parts.optional_header.len(),
            parts.ec.len(),
        );
    }
    let mut streams: Vec<Vec<u8>> = vec![
        Vec::new(), // 0: the old MSF directory.
        pdb_stream(&[0; 16], age, signature),
        type_stream(&types.tpi, types.tpi_end), // 2: TPI
        Vec::new(),                             // 3: DBI, filled after assigning stream indices
        type_stream(&types.ipi, types.ipi_end), // 4: IPI
        Vec::new(),                             // 5: /LinkInfo
        names_bytes,                            // 6: /names
    ];
    debug_assert_eq!(STREAM_NAMES, streams.len() - 1);
    debug_assert_eq!(STREAM_OLD_DIRECTORY, 0);
    debug_assert_eq!(STREAM_PDB, 1);
    debug_assert_eq!(STREAM_TPI, 2);
    debug_assert_eq!(STREAM_DBI, 3);
    debug_assert_eq!(STREAM_IPI, 4);
    debug_assert_eq!(STREAM_LINK_INFO, 5);
    {
        let _t_module_streams = child("pdb_module_streams");
        for module in modules.iter().filter(|module| module.has_debug_info) {
            streams
                .push(module_stream(module, &local_name_map(&module.source_files, &name_offsets)));
        }
    }
    if !section_headers.is_empty() {
        streams.push(section_headers.to_vec());
    }
    let mut records = Vec::new();
    let mut public_names = Vec::with_capacity(publics.len());
    let mut addresses = Vec::with_capacity(publics.len());
    for symbol in publics {
        // Leave space for the fixed fields, terminating NUL and CV alignment.
        let name = &symbol.name[..symbol.name.len().min(0xff00 - 15)];
        let offset = u32::try_from(records.len()).expect("symbol stream exceeds 4 GiB");
        public_names.push(IndexedSymbol { name, bucket: gsi_bucket(name), offset });
        addresses.push((symbol.section, symbol.offset, offset));
        let mut body = Vec::with_capacity(11 + name.len());
        put32(&mut body, if symbol.is_function { 2 } else { 0 });
        put32(&mut body, symbol.offset);
        put16(&mut body, symbol.section);
        body.extend_from_slice(name);
        body.push(0);
        push_record(&mut records, 0x110e, &body); // S_PUB32
    }
    let mut names = procedure_references(&modules, &mut records);
    let sym_stream = if records.is_empty() {
        u16::MAX
    } else {
        let index = u16::try_from(streams.len()).expect("too many PDB streams");
        streams.push(records);
        index
    };
    let global_stream = if names.is_empty() {
        u16::MAX
    } else {
        let globals = u16::try_from(streams.len()).expect("too many PDB streams");
        streams.push(symbol_hash_index(&mut names));
        globals
    };
    let public_stream = if public_names.is_empty() {
        u16::MAX
    } else {
        let index = u16::try_from(streams.len()).expect("too many PDB streams");
        let hash = symbol_hash_index(&mut public_names);
        let mut public_stream = Vec::new();
        put32(&mut public_stream, hash.len() as u32);
        put32(&mut public_stream, (addresses.len() * 4) as u32);
        public_stream.resize(28, 0); // No incremental thunks or section-offset table.
        public_stream.extend_from_slice(&hash);
        addresses.sort_unstable();
        for (_, _, offset) in addresses {
            put32(&mut public_stream, offset);
        }
        streams.push(public_stream);
        index
    };
    // The TPI and IPI hash streams are appended last, and their indices are
    // written back into the two type headers, which were built saying "no
    // hashes" (段階4-B-TPIHASH).
    for (stream_index, body) in
        [(STREAM_TPI, types.tpi.as_slice()), (STREAM_IPI, types.ipi.as_slice())]
    {
        let (hash, values, pairs) = {
            let _t_hashes = child("pdb_type_hashes");
            type_hash_index(body)
        };
        if hash.is_empty() {
            continue;
        }
        let index = u16::try_from(streams.len()).expect("too many PDB streams");
        streams.push(hash);
        set_type_hash(&mut streams[stream_index], index, values, pairs);
    }
    streams[STREAM_DBI] = dbi_stream(&parts, sym_stream, global_stream, public_stream);

    // Hash both sides of the debugger's match with their GUID fields zeroed.
    // Lengths distinguish stream boundaries even when adjacent bytes coincide.
    let guid: [u8; 16] = {
        let _t_guid_hash = child("pdb_guid_hash");
        let mut hash = blake3::Hasher::new();
        for bytes in std::iter::once(image_with_zero_guid).chain(streams.iter().map(Vec::as_slice))
        {
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        }
        hash.finalize().as_bytes()[..16].try_into().unwrap()
    };
    streams[STREAM_PDB][12..28].copy_from_slice(&guid);

    let assembled = {
        let _t_msf = child("pdb_msf_assembly");
        // The directory is a count, a size per stream, and a block list per stream.
        let used: Vec<usize> = streams.iter().map(|s| s.len().div_ceil(BLOCK)).collect();
        let directory_bytes = 4 + used.len() * 4 + used.iter().sum::<usize>() * 4;
        let directory_blocks = directory_bytes.div_ceil(BLOCK);

        // Blocks 0 to 3 hold the superblock, the two free block maps, and the list
        // of directory blocks; the streams follow, and the directory comes last.
        let mut block_of: Vec<Vec<u32>> = Vec::with_capacity(streams.len());
        let mut next = 4usize;
        for count in &used {
            block_of.push((0..*count).map(|i| (next + i) as u32).collect());
            next += *count;
        }
        let directory_block = next;
        let blocks = next + directory_blocks;

        let mut slots: Vec<Vec<u8>> = vec![Vec::new(); blocks];
        let mut superblock = Vec::new();
        superblock.extend_from_slice(MAGIC);
        put32(&mut superblock, BLOCK as u32);
        put32(&mut superblock, 2); // The second free block map is the live one.
        put32(&mut superblock, blocks as u32);
        put32(&mut superblock, directory_bytes as u32);
        put32(&mut superblock, 0); // The word `lld-link` leaves zero.
        put32(&mut superblock, 3); // The block holding the directory's block list.
        slots[0] = superblock;
        let map = free_block_map(blocks);
        slots[1] = map.clone();
        slots[2] = map;
        let mut list = Vec::new();
        for index in 0..directory_blocks {
            put32(&mut list, (directory_block + index) as u32);
        }
        slots[3] = list;
        for (stream, blocks_of_stream) in streams.iter().zip(&block_of) {
            for (chunk, block) in stream.chunks(BLOCK).zip(blocks_of_stream) {
                slots[*block as usize] = chunk.to_vec();
            }
        }
        let mut directory = Vec::new();
        put32(&mut directory, streams.len() as u32);
        for stream in &streams {
            put32(&mut directory, stream.len() as u32);
        }
        for blocks_of_stream in &block_of {
            for block in blocks_of_stream {
                put32(&mut directory, *block);
            }
        }
        for (index, chunk) in directory.chunks(BLOCK).enumerate() {
            slots[directory_block + index] = chunk.to_vec();
        }

        let mut out = Vec::with_capacity(blocks * BLOCK);
        for slot in slots {
            out.extend_from_slice(&slot);
            while out.len() % BLOCK != 0 {
                out.push(0);
            }
        }
        debug_assert_eq!(out.len(), blocks * BLOCK, "the file does not hold its blocks");
        out
    };
    (assembled, guid)
}

/// One subsection of a CodeView section: its kind and the bytes it holds
/// (the eight header bytes are not part of them). `offset` is where those bytes
/// start inside the section, which is what maps a relocation's address onto the
/// bytes (段階4-B-xxvi).
#[derive(Debug, PartialEq)]
pub struct Subsection<'a> {
    pub kind: u32,
    pub offset: usize,
    pub bytes: &'a [u8],
}

/// Reads the subsections of a CodeView section (`.debug$S`).
///
/// The section starts with one four-byte word naming where the subsections
/// begin; from there the headers -- kind, then size, then that many bytes --
/// follow one another, and each one ends on a **4-byte boundary**: an object
/// compiled by `cl /Z7` holds a subsection of 129 bytes whose successor starts
/// 136 bytes later, not 137. Taking the size as exact made the walk desynchronise
/// on real inputs (`msvcrt.lib(exe_main.obj)`: "the subsection at 190 claims
/// 299171840 bytes"), which is how the rule was found; both `cl` and `clang`
/// write this same chain. Every step is checked against the length of the
/// section, and a header that does not fit is refused with its position.
pub fn subsections(bytes: &[u8]) -> Result<Vec<Subsection<'_>>, String> {
    if bytes.len() < 8 {
        return Err(format!("a CodeView section of {} bytes cannot hold a directory", bytes.len()));
    }
    let read32 = |at: usize| {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]) as usize
    };
    let first = read32(0);
    if first < 4 || first >= bytes.len() || first % 4 != 0 {
        return Err(format!(
            "the directory of a {} byte section points at {first}, which is not a header inside it",
            bytes.len()
        ));
    }
    let mut out = Vec::new();
    let mut at = first;
    while at < bytes.len() {
        if at + 8 > bytes.len() {
            return Err(format!(
                "the subsection header at {at} needs 8 bytes but the section ends at {}",
                bytes.len()
            ));
        }
        let kind = u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
        let size = read32(at + 4);
        let end = match at.checked_add(8).and_then(|x| x.checked_add(size)) {
            Some(end) if end <= bytes.len() => end,
            _ => {
                return Err(format!(
                    "the subsection at {at} claims {size} bytes, past the end of the {} byte section",
                    bytes.len()
                ));
            }
        };
        out.push(Subsection { kind, offset: at + 8, bytes: &bytes[at + 8..end] });
        at = end.next_multiple_of(4);
    }
    Ok(out)
}

/// Procedure records in their ID form, and the plain form `lld-link` writes
/// because it keeps no stream of symbol IDs for the kind to point into.
/// Measured on a fixture holding a static and a global function: the two
/// linkers' records sit at the same offsets with the same lengths and only the
/// kind word differs -- `0x1147 -> 0x1110` (`S_GPROC32_ID` -> `S_GPROC32`),
/// `0x1146 -> 0x110f` (`S_LPROC32_ID` -> `S_LPROC32`), `0x114f -> 0x0006`
/// (`S_PROC_ID_END` -> `S_END`).
pub const ID_FORM_TO_PLAIN: [(u16, u16); 3] =
    [(0x1147, 0x1110), (0x1146, 0x110f), (0x114f, 0x0006)];

/// Where a copied record came from: `from` is its offset in the subsection's
/// bytes, `to` is its offset in the destination, `len` is the number of source
/// bytes it occupied. Padding added to the destination has no counterpart in
/// the source, so a relocation's address only maps onto the copy through this.
#[derive(Debug, PartialEq)]
pub struct RecordMap {
    pub from: usize,
    pub to: usize,
    pub len: usize,
    /// The kind as it stands in the copy (after the ID-form remap), so a caller
    /// can treat the fields of some kinds differently (段階4-B-xxvii).
    pub kind: u16,
}

/// Copies the records of a CodeView subsection into a module stream, with the
/// two normalizations `lld-link` applies, both measured in 段階4-B-xxiv and
/// 段階4-B-xxv:
///
/// * a record ends on a 4-byte boundary and the padding is **counted in its
///   length word** (`cl`'s `S_OBJNAME` with a length word of 108 becomes 110 and
///   gains two zero bytes; the record after it moves from 114 to 116), and
/// * procedure records in their ID form take the plain kind above.
///
/// Returns the map of what was copied, or `None` when the bytes do not walk as
/// records -- a caller that gets `None` should not use a half-copied stream.
pub fn copy_records(dest: &mut Vec<u8>, bytes: &[u8]) -> Option<Vec<RecordMap>> {
    copy_records_with_types(dest, bytes, None, &[])
}

/// Copy the records, dropping the spans named by `dead`.
///
/// A procedure whose code lost a COMDAT fold is not in the image, and
/// `lld-link` leaves its record group -- the procedure, its def-ranges and
/// labels, up to the closing record -- out of the module stream entirely, while
/// keeping the records of the procedures that were placed (段階4-B-DEFRANGE5:
/// `msvcrt.lib(gs_support.obj)` keeps `__security_init_cookie` and loses
/// `__get_entropy` in lld's PDB, where ours kept both and every address in the
/// dead group read as `0000:0000` to every tool).
/// `MOLD_PDB_KINDS=1` counts the record kinds the module copier looks at, so a
/// symbol that survives a copy can be traced to what the copier actually saw
/// (段階4-OPT9). A kind with the 0x8000 bit set was dropped there.
static KIND_COUNTS: std::sync::Mutex<Option<HashMap<u16, u64>>> = std::sync::Mutex::new(None);

fn kinds_traced() -> bool {
    // Read once: asking for the environment per record costs tens of
    // milliseconds on a link with 100,000 of them (measured: the `/DEBUG` wall
    // went from 128 ms to 187 ms, 段階4-OPT9).
    static TRACED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACED.get_or_init(|| std::env::var_os("MOLD_PDB_KINDS").is_some())
}

fn count_kind(kind: u16) {
    if !kinds_traced() {
        return;
    }
    if let Ok(mut guard) = KIND_COUNTS.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        *map.entry(kind).or_insert(0) += 1;
    }
}

/// The kinds seen by [`count_kind`], most frequent first by count.
pub fn kind_counts() -> Vec<(u16, u64)> {
    KIND_COUNTS
        .lock()
        .ok()
        .and_then(|guard| {
            guard.as_ref().map(|map| map.iter().map(|(kind, count)| (*kind, *count)).collect())
        })
        .unwrap_or_default()
}

/// The symbol records of one imported function, as `lld-link` writes them into
/// the `Import:<dll>` module stream: a fake compiland per import (段階4-IMPORT5,
/// read out of lld's own stream block by block). One group is
/// `S_OBJNAME`(0x1101, the dll name) + `S_COMPILE3`(0x113c, the linker's own
/// build info) + `S_THUNK32`(0x1102, the imported name at the six-byte jump) +
/// `S_END`(0x0006), each ending on a four-byte boundary; `end` names the
/// offset of the closing record inside the module stream, which `at` says
/// where the group begins.
pub fn import_compilands(dll: &str, entries: &[(&str, u32, u16)]) -> Vec<u8> {
    let mut out = Vec::new();
    for (name, offset, section) in entries {
        // S_OBJNAME: one zero u32 (lld's field reads as a parent index ✓ the
        // signature word is not there) and the dll name.
        let obj_body = 4 + dll.len() + 1;
        let obj_len = ((4 + obj_body).next_multiple_of(4)) - 2;
        out.extend_from_slice(&(obj_len as u16).to_le_bytes());
        out.extend_from_slice(&0x1101u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(dll.as_bytes());
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        // S_COMPILE3: lld's own bytes, copied from a measured stream ✓ the
        // meaning of the leading fields is not settled (段階4-IMPORT5 ✓).
        let compile_start = out.len();
        const COMPILE: [u8; 24] = [
            0x07, 0x00, 0x00, 0x00, 0xd0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x0e, 0x00, 0x0a, 0x00, 0xbb, 0x61, 0x00, 0x00, b'L', b'L',
        ];
        let build = b"VM Linker\0";
        let compile_body = COMPILE.len() + build.len();
        let compile_len = ((4 + compile_body).next_multiple_of(4)) - 2;
        out.extend_from_slice(&(compile_len as u16).to_le_bytes());
        out.extend_from_slice(&0x113cu16.to_le_bytes());
        out.extend_from_slice(&COMPILE);
        out.extend_from_slice(build);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        // S_THUNK32: parent, the end below, next, the jump's offset and section,
        // the six-byte jump, one zero byte, then the imported name.
        let body = 4 + 4 + 4 + 4 + 2 + 2 + 1 + name.len() + 1;
        let len = ((4 + body).next_multiple_of(4)) - 2;
        // `end` is where the closing record of this group begins.
        let end = compile_start + ((2 + compile_len).next_multiple_of(4)) + 2 + len;
        out.extend_from_slice(&(len as u16).to_le_bytes());
        out.extend_from_slice(&0x1102u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // parent
        out.extend_from_slice(&(end as u32).to_le_bytes()); // end
        out.extend_from_slice(&0u32.to_le_bytes()); // next
        out.extend_from_slice(&offset.to_le_bytes()); // the jump's offset
        out.extend_from_slice(&section.to_le_bytes()); // its section number
        out.extend_from_slice(&6u16.to_le_bytes()); // the jump is six bytes
        out.push(0);
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        while out.len() % 4 != 0 {
            out.push(0);
        }
        // S_END closes the group.
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&0x0006u16.to_le_bytes());
    }
    out
}

pub fn copy_records_with_types(
    dest: &mut Vec<u8>,
    bytes: &[u8],
    function_types: Option<&HashMap<u32, u32>>,
    dead: &[std::ops::Range<usize>],
) -> Option<Vec<RecordMap>> {
    let mut at = 0;
    let mut map = Vec::new();
    while at + 4 <= bytes.len() {
        let len = u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
        let whole = 2 + len;
        if whole < 4 || at + whole > bytes.len() {
            return None;
        }
        if dead.iter().any(|span| at >= span.start && at < span.end) {
            at += whole;
            continue;
        }
        let source_kind = u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]);
        let kind = ID_FORM_TO_PLAIN
            .iter()
            .find(|(from, _)| *from == source_kind)
            .map_or(source_kind, |(_, to)| *to);
        // `lld-link` leaves `S_UDT` and `S_CONSTANT` out of module streams
        // entirely: measured on a CRT link, its PDB holds none of either while
        // ours carried 22,447 and 40,462, which made the module streams 1.8 MB
        // larger (段階4-OPT7). The kinds are **0x1108** (`S_UDT`) and 0x1107
        // (`S_CONSTANT`): counting what the copier sees under `MOLD_PDB_KINDS=1`
        // showed 1,191 of 0x1108 for a CRT link, exactly the number
        // `llvm-pdbutil` reports as `S_UDT` (段階4-OPT9). A relocation aimed
        // inside a dropped record finds no entry in the map and is skipped, as
        // for discarded procedures.
        count_kind(source_kind);
        if matches!(source_kind, 0x1107 | 0x1108) {
            count_kind(source_kind | 0x8000);
            at += whole;
            continue;
        }
        let aligned = whole.next_multiple_of(4);
        let to = dest.len();
        map.push(RecordMap { from: at, to, len: whole, kind });
        dest.extend_from_slice(&u16::to_le_bytes((aligned - 2) as u16));
        dest.extend_from_slice(&u16::to_le_bytes(kind));
        dest.extend_from_slice(&bytes[at + 4..at + whole]);
        if let Some(function_types) = function_types
            && matches!(source_kind, 0x1146 | 0x1147)
            && whole >= 32
        {
            let field = &mut dest[to + 28..to + 32];
            let id = u32::from_le_bytes(field[..].try_into().unwrap());
            // The plain procedure needs a type, which remap_type_indices
            // subsequently translates into the merged TPI numbering.
            let ty = function_types.get(&id).copied().unwrap_or(0);
            field.copy_from_slice(&ty.to_le_bytes());
        }
        if aligned != whole {
            dest.resize(dest.len() + aligned - whole, 0);
        }
        at += whole;
    }
    // Fewer than four bytes left over is the source's own padding, not a break.
    Some(map)
}

/// Points every scope-opening record at its enclosing scope and at the record
/// that closes it.
///
/// `lld-link` does this in `writeAllModuleSymbolRecords` (`scopeStackOpen` and
/// `scopeStackClose` in `lld/COFF/PDB.cpp`): a stack of record offsets, and
/// when a closing record is reached the record that opened the scope gets
///
/// * `parent` (four bytes into the body) = the offset of the enclosing
///   scope-opening record in the module stream, or zero, and
/// * `end` (eight bytes into the body) = **the offset of the closing record
///   itself**.
///
/// The kinds follow LLVM's `symbolOpensScope` / `symbolEndsScope`. Measured on
/// a `hello` Cargo module both linkers made from one `.rcgu.o`: the outer
/// `S_GPROC32` at 264 holds 1672 -- the start of its `S_END` -- and the
/// `S_BLOCK32` at 604 holds parent 264, end 660; every `S_INLINESITE` sits in
/// the same chain. Our earlier rule pointed *just past* the closer and covered
/// plain procedures only, so `S_INLINESITE` records kept the compiler's own
/// zero parent/end, and Visual Studio could not resolve locals inside a
/// procedure at all (段階3-RUSTPDB: `no such variable` for `x`, while
/// `lld-link`'s PDB showed 18).
pub fn fix_scope_links(stream: &mut [u8]) {
    // The four-byte signature before the records counts into every offset,
    // which is how `lld-link`'s stream offsets and ours line up.
    let mut opened: Vec<usize> = Vec::new();
    let mut at = 4;
    while at + 4 <= stream.len() {
        let len = u16::from_le_bytes([stream[at], stream[at + 1]]) as usize;
        if len < 2 || at + 2 + len > stream.len() {
            break;
        }
        let kind = u16::from_le_bytes([stream[at + 2], stream[at + 3]]);
        if matches!(
            kind,
            0x1110 | 0x110f | 0x1146 | 0x1147 | 0x1103 | 0x1102 | 0x114d | 0x1132 | 0x115d
        ) {
            opened.push(at);
        } else if matches!(kind, 0x0006 | 0x114f | 0x114e)
            && let Some(begin) = opened.pop()
        {
            let parent = opened.last().copied().unwrap_or(0) as u32;
            stream[begin + 4..begin + 8].copy_from_slice(&parent.to_le_bytes());
            stream[begin + 8..begin + 12].copy_from_slice(&(at as u32).to_le_bytes());
        }
        at += (2 + len).next_multiple_of(4);
    }
}

/// Counts the source files an object's CodeView names.
///
/// The `0xf3` subsection is a run of NUL-terminated names that starts with a NUL
/// byte: measured on the CodeView fixture its contents are `00`, then
/// `C:\…\one.c`, then a terminator and padding, and `lld-link` reports one
/// source file for that module. The `0xf4` subsection is the matching checksum
/// table -- `llvm-pdbutil dump --files` prints the MD5 found there -- which is
/// why the two have to be copied together with the count (段階4-B-xxviii).
pub fn count_source_files(bytes: &[u8]) -> u16 {
    let Ok(subs) = subsections(bytes) else { return 0 };
    let Some(sub) = subs.into_iter().find(|sub| sub.kind == crate::coff::CV_SECTION_FILE_NAMES)
    else {
        return 0;
    };
    sub.bytes.split(|byte| *byte == 0).filter(|name| !name.is_empty()).count() as u16
}

/// Where the link happened, for the synthetic `* Linker *` module.
///
/// `lld-link` gives that module a module stream of its own (measured 596 bytes
/// for a one-object link): the signature, `S_OBJNAME` naming it, a compile
/// record, one record holding the build environment as NUL-terminated
/// name/value pairs (`cwd`, `exe`, `pdb`, `cmd`, preceded by a single zero byte
/// the way the object's file-name run starts), and per-section records. The
/// environment strings are passed in so the builder stays a pure function.
pub struct Provenance<'a> {
    pub producer: &'a str,
    pub cwd: &'a str,
    pub exe: &'a str,
    pub pdb: &'a str,
    pub cmd: &'a str,
}

/// The one def-range kind whose address word names a place **inside a section**,
/// so a copy into a merged section has to add the section's move (段階4-B-DEFRANGE).
///
/// The family is `0x1141..=0x1145` (`S_DEFRANGE_REGISTER`, `..._FRAMEPOINTER_REL`,
/// `..._SUBFIELD_REGISTER`, `..._FRAMEPOINTER_REL_FULL_SCOPE`,
/// `..._REGISTER_REL`), pinned by counting record kinds in a rustc build's
/// module streams and matching the counts to the names `llvm-pdbutil` prints
/// (194 / 29 / 5 / 24 / 3). Extending the placement to the other four was
/// measured and did not help: `S_DEFRANGE_SUBFIELD_REGISTER` (five records in
/// both PDBs) shares no range with `lld-link` either way, and two
/// `S_DEFRANGE_REGISTER_REL` records fell to a section that holds no
/// contribution at all. Their words name an address relative to the enclosing
/// procedure, so only the frame-pointer form takes the placement for now.
pub fn defrange_needs_placement(kind: u16) -> bool {
    kind == 0x1142
}

/// Rewrite the type indices the copied records cite. An object's records name
/// its own indices; the merged streams number from `0x1000` again, so the field
/// has to be looked up in the map of the stream the record went to.
///
/// The table mirrors LLVM's `discoverTypeIndices` for symbol records -- the
/// same one `lld-link` merges with -- at the field positions that file gives
/// as content offsets (record offset = content offset + 4). An `S_LOCAL`'s
/// type word (0x113e, four bytes into the record) was the visible failure:
/// a Cargo PDB's `llvm-pdbutil dump --symbols` and Visual Studio's locals
/// (段階3-RUSTPDB).
pub fn remap_type_indices(column: &mut [u8], map: &[(bool, u32)]) {
    let patch = |column: &mut [u8], at: usize, want_ipi: bool| {
        if at + 4 > column.len() {
            return;
        }
        let cited =
            u32::from_le_bytes([column[at], column[at + 1], column[at + 2], column[at + 3]]);
        if cited < 0x1000 {
            return; // A reserved primitive type: nothing to rewrite.
        }
        let Some(&(ipi, merged)) = map.get(cited as usize - 0x1000) else { return };
        if ipi != want_ipi {
            return;
        }
        column[at..at + 4].copy_from_slice(&merged.to_le_bytes());
    };
    let mut at = 0;
    while at + 4 <= column.len() {
        let len = u16::from_le_bytes([column[at], column[at + 1]]) as usize;
        if len < 2 {
            break;
        }
        let kind = u16::from_le_bytes([column[at + 2], column[at + 3]]);
        match kind {
            // S_GPROC32, S_LPROC32 and their ID forms: the type word after the
            // two addresses and lengths. (The ID forms reaching here would
            // name the function type in the id stream; `copy_records_with_types`
            // has normally already converted them to the plain form.)
            0x1110 | 0x110f => patch(column, at + 28, false),
            0x1146 | 0x1147 => patch(column, at + 28, true),
            // S_REGISTER: register and attributes, then the type.
            0x1106 => patch(column, at + 8, false),
            // S_LDATA32, S_GDATA32 and the thread-local twins: the type leads.
            0x110c | 0x110d | 0x1112 | 0x1113 => patch(column, at + 4, false),
            // S_FILESTATIC and S_LOCAL: the type leads.
            0x1153 | 0x113e => patch(column, at + 4, false),
            // S_BPREL32 and S_REGREL32 name their type after the leading word.
            0x110b | 0x1111 => patch(column, at + 8, false),
            // S_CALLSITEINFO: two attribute bytes, the call signature.
            0x1139 => patch(column, at + 12, false),
            // S_HEAPALLOCSITE: offset and length, then the allocated type.
            0x115e => patch(column, at + 12, false),
            // S_BUILDINFO: one id-stream entry.
            0x114c => patch(column, at + 4, true),
            // S_INLINESITE: parent and end, then the inlinee id record.
            0x114d => patch(column, at + 12, true),
            // S_CALLEES, S_CALLERS, S_INLINEES: a count and that many id
            // records.
            0x115a | 0x115b | 0x1168 if at + 6 <= column.len() => {
                let count = u16::from_le_bytes([column[at + 4], column[at + 5]]) as usize;
                for i in 0..count.min(4096) {
                    patch(column, at + 8 + i * 4, true);
                }
            }
            _ => {}
        }
        at += 2 + len;
    }
}

/// The symbol records of the `* Linker *` module, as measured in 段階4-B-xxv.
///
/// A record's extent is its two-byte length word plus the length it states, and
/// that extent ends on a multiple of four -- so the length is the body rounded
/// up to `4k + 2`. `lld-link`'s own `S_OBJNAME` for this module has a length of
/// 18 for a body of 15 (`* Linker *`, a NUL, and the signature word), which is
/// that rule.
/// One CodeView symbol record: a length word, the kind, the body, and the
/// padding that keeps the next record on a four-byte boundary. The length
/// always has the form 4k+2 (段階4-B-xxx).
fn push_record(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    let mut len = body.len() + 2;
    while len % 4 != 2 {
        len += 1;
    }
    put16(out, len as u16);
    put16(out, kind);
    out.extend_from_slice(body);
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

/// S_PROCREF identifies a global procedure by its one-based DBI module number
/// and byte offset in the module's symbol stream, including its C13 signature.
fn procedure_references<'a>(
    modules: &'a [Module<'_>],
    refs: &mut Vec<u8>,
) -> Vec<IndexedSymbol<'a>> {
    let mut names = Vec::new();
    for (index, module) in modules.iter().enumerate().filter(|(_, m)| m.has_debug_info) {
        let mut at = 0;
        while let Some(header) = module.symbols.get(at..at + 4) {
            let size = usize::from(u16::from_le_bytes([header[0], header[1]])) + 2;
            let Some(record) = module.symbols.get(at..at + size).filter(|r| r.len() >= 4) else {
                break;
            };
            let kind = u16::from_le_bytes([header[2], header[3]]);
            if kind == 0x1110 // S_GPROC32
                && let Some(name) = record.get(39..)
                && let Some(end) = name.iter().position(|&b| b == 0)
                && end > 0
                && record[36..38] != [0, 0]
            // No output section for a discarded procedure.
            {
                let mut body = Vec::with_capacity(11 + end);
                put32(&mut body, 0); // SumName
                put32(&mut body, u32::try_from(4 + at).expect("module stream exceeds 4 GiB"));
                put16(&mut body, u16::try_from(index + 1).expect("too many PDB modules"));
                body.extend_from_slice(&name[..=end]);
                names.push(IndexedSymbol {
                    name: &name[..end],
                    bucket: gsi_bucket(&name[..end]),
                    offset: u32::try_from(refs.len()).expect("symbol stream exceeds 4 GiB"),
                });
                push_record(refs, 0x1125, &body); // S_PROCREF
            }
            at += size;
        }
    }
    names
}

struct IndexedSymbol<'a> {
    name: &'a [u8],
    bucket: usize,
    offset: u32,
}

/// PDB hashStringV1, reduced to the GSI's 4096 buckets.
fn gsi_bucket(name: &[u8]) -> usize {
    let (words, tail) = name.as_chunks::<4>();
    let mut hash = words.iter().fold(0, |h, &word| h ^ u32::from_le_bytes(word));
    let (pairs, last) = tail.as_chunks::<2>();
    if let Some(&pair) = pairs.first() {
        hash ^= u32::from(u16::from_le_bytes(pair));
    }
    if let Some(&byte) = last.first() {
        hash ^= u32::from(byte);
    }
    hash |= 0x2020_2020;
    hash ^= hash >> 11;
    ((hash ^ (hash >> 16)) & 4095) as usize
}

fn symbol_hash_index(symbols: &mut [IndexedSymbol<'_>]) -> Vec<u8> {
    symbols.sort_by(|a, b| {
        a.bucket
            .cmp(&b.bucket)
            .then_with(|| a.name.len().cmp(&b.name.len()))
            .then_with(|| {
                if a.name.is_ascii() && b.name.is_ascii() {
                    a.name
                        .iter()
                        .map(u8::to_ascii_lowercase)
                        .cmp(b.name.iter().map(u8::to_ascii_lowercase))
                } else {
                    a.name.cmp(b.name)
                }
            })
            .then_with(|| a.offset.cmp(&b.offset))
    });
    // The bitmap includes one sentinel word after the 4096 bucket bits.
    let mut bitmap = [0u32; 129];
    let mut starts = Vec::new();
    let mut records = Vec::new();
    for (index, symbol) in symbols.iter().enumerate() {
        let word = &mut bitmap[symbol.bucket / 32];
        let mask = 1 << (symbol.bucket % 32);
        if *word & mask == 0 {
            *word |= mask;
            // GSI chain offsets count 12-byte in-memory records.
            starts.push(u32::try_from(index * 12).expect("global symbol index too large"));
        }
        put32(&mut records, symbol.offset + 1);
        put32(&mut records, 1); // reference count
    }
    let mut out = Vec::new();
    put32(&mut out, u32::MAX);
    put32(&mut out, 0xf12f_091a);
    put32(&mut out, records.len() as u32);
    put32(&mut out, ((bitmap.len() + starts.len()) * 4) as u32);
    out.extend_from_slice(&records);
    for word in bitmap.into_iter().chain(starts) {
        put32(&mut out, word);
    }
    out
}

/// A group of bytes inside an image section, named after the input sections
/// that produced it: what `lld-link` writes as `S_COFFGROUP`. Ranges the linker
/// generated itself get no group (measured: its `.rdata` names only the
/// `.xdata` bytes placed at 0x74, not the debug directory ahead of them).
#[derive(Clone, Debug)]
pub struct Group {
    pub name: String,
    /// The image section the group sits in, one-based.
    pub section: u16,
    /// Where in that section the group starts.
    pub offset: u32,
    pub length: u32,
    pub characteristics: u32,
}

/// The pairs `lld-link` adds to the synthetic module: one `S_SECTION` naming
/// every image section and one `S_COFFGROUP` for the bytes that fill it.
/// Measured on the two-function fixture: `S_SECTION` holds the section number,
/// the section alignment as a power of two (0x0c), **one** reserved byte, the
/// section's RVA, its size, its COFF characteristics, then its name;
/// `S_COFFGROUP` holds the size, characteristics, the offset inside the section,
/// the section number and a name (段階4-B-xxxv).
fn section_records(headers: &[u8], groups: &[Group]) -> Vec<u8> {
    let (entries, _) = headers.as_chunks::<40>();
    // The alignment is recorded as a power of two, and every section address is
    // a multiple of it, so the smallest one in the table gives it back.
    let mut shift = 12;
    for entry in entries {
        let va = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]);
        if va != 0 {
            shift = shift.min(va.trailing_zeros());
        }
    }
    let mut out = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        let name: Vec<u8> = entry[..8].iter().copied().take_while(|&byte| byte != 0).collect();
        let vsize = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
        let va = u32::from_le_bytes([entry[12], entry[13], entry[14], entry[15]]);
        let chars = u32::from_le_bytes([entry[36], entry[37], entry[38], entry[39]]);
        let mut body = Vec::new();
        put16(&mut body, (index + 1) as u16);
        body.push(shift as u8);
        body.push(0); // Reserved.
        put32(&mut body, va);
        put32(&mut body, vsize);
        put32(&mut body, chars);
        body.extend_from_slice(&name);
        body.push(0);
        push_record(&mut out, 0x1136, &body);

        // The groups inside the section, in the order they sit. When the caller
        // has none to offer, describe the section itself.
        let named: Vec<&Group> =
            groups.iter().filter(|group| group.section == (index + 1) as u16).collect();
        let fallback = [Group {
            name: String::from_utf8_lossy(&name).into_owned(),
            section: (index + 1) as u16,
            offset: 0,
            length: vsize,
            characteristics: chars,
        }];
        let list: Vec<&Group> = if named.is_empty() { fallback.iter().collect() } else { named };
        for group in list {
            let mut group_body = Vec::new();
            put32(&mut group_body, group.length);
            put32(&mut group_body, group.characteristics);
            put32(&mut group_body, group.offset);
            put16(&mut group_body, group.section);
            group_body.extend_from_slice(group.name.as_bytes());
            group_body.push(0);
            push_record(&mut out, 0x1137, &group_body);
        }
    }
    out
}

fn linker_symbols(prov: &Provenance<'_>, section_headers: &[u8], groups: &[Group]) -> Vec<u8> {
    let record = |out: &mut Vec<u8>, kind: u16, body: &[u8]| {
        // The extent is the length word plus what it states, and the two kind
        // bytes are inside what it states: `lld-link`'s S_OBJNAME here has a
        // length of 18 for a 15-byte body, so the record spans 20 bytes. The
        // length always has the form 4k+2, and is never smaller than the kind
        // plus the body -- rounding the other way truncated the record and made
        // `llvm-pdbutil` reject the block (段階4-B-xxx).
        let mut len = body.len() + 2;
        while len % 4 != 2 {
            len += 1;
        }
        put16(out, len as u16);
        put16(out, kind);
        out.extend_from_slice(body);
        out.resize(out.len() + len - 2 - body.len(), 0);
    };
    let mut out = Vec::new();
    // S_OBJNAME: a signature word, then the name.
    let mut body = vec![0, 0, 0, 0];
    body.extend_from_slice("* Linker *".as_bytes());
    body.push(0);
    record(&mut out, S_OBJNAME, &body);
    // S_COMPILE3. `llvm-pdbutil` reads a fixed part of 25 bytes before the two
    // strings, so a shorter record makes it report "the stream is too short"
    // (段階4-B-xxv, against lld's own 40-byte record: flags u32, a CodeView
    // machine -- 0xd0 for x64, not the COFF 0x8664 -- two eight-byte versions,
    // a reserved byte, and the language: 10 for a link).
    let mut body = Vec::new();
    body.extend_from_slice(&7u32.to_le_bytes()); // Flags, as lld writes (measured).
    body.extend_from_slice(&0x00d0u16.to_le_bytes()); // Machine: CodeView x64.
    // The two version blocks come straight after the machine, four words each:
    // measured against lld's 38-byte record, `d0 00 | 00*8 | 0e 00 0a 00 bb 61
    // 00 00 | "LLVM Linker\0"`. A padding word here shifted our backend version
    // by two bytes, which is where a debugger looks (段階4-B-VERREC).
    body.extend_from_slice(&[0u8; 8]); // Frontend version: 0.0.0.0.
    // The backend version has to read as a real MSVC link, not 0.0.0.0. LLVM
    // says so directly in `fillLinkerVerRecord`: with zeroes, a debugger
    // refuses to show local variables and claims the private symbols are
    // missing. Measured in lld's own output: 14.10.25019.0.
    body.extend_from_slice(&14u16.to_le_bytes());
    body.extend_from_slice(&10u16.to_le_bytes());
    body.extend_from_slice(&25019u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(prov.producer.as_bytes());
    body.push(0);
    body.push(0); // No version string.
    record(&mut out, S_COMPILE3, &body);
    // The environment block, which `llvm-pdbutil` names `S_ENVBLOCK`: a leading
    // zero byte, then NUL-terminated name/value pairs, closed by an **empty
    // name** (measured: lld's body of 360 bytes ends `… l.exe 00 | 00` and its
    // length covers that last byte). With that framing the block walks on the
    // CodeView fixture -- all dumps exit=0 and `S_ENVBLOCK [size = 492]` is
    // printed -- but a link whose inputs carry no CodeView still reports a walk
    // error there while `lld-link`'s own block of the same shape walks cleanly,
    // so the rule is not fully pinned and the block stays out (段階4-B-xxx).
    // The environment block, which `llvm-pdbutil` names `S_ENVBLOCK`: a leading
    // zero byte, then NUL-terminated name/value pairs, and the run closed by an
    // empty name **followed by another NUL** -- two NUL bytes at the end of the
    // body. Ten framings were measured against the reader (段階4-B-xxx, the
    // probe is `coff/examples/try-envblock.rs`): a body ending in a single NUL
    // fails ("the stream is too short") unless the alignment padding happens to
    // supply two more bytes, and a body ending in two NULs walks in every case.
    const ENV_BLOCK: bool = true;
    if ENV_BLOCK {
        let mut body = vec![0u8];
        for (name, value) in
            [("cwd", prov.cwd), ("exe", prov.exe), ("pdb", prov.pdb), ("cmd", prov.cmd)]
        {
            body.extend_from_slice(name.as_bytes());
            body.push(0);
            body.extend_from_slice(value.as_bytes());
            body.push(0);
        }
        body.push(0); // The empty name that ends the run.
        body.push(0); // The NUL the reader still wants after it.
        record(&mut out, S_ENVBLOCK, &body);
    }
    // The section and group pairs `lld-link` names after them, one for every
    // image section (段階4-B-xxxv).
    out.extend_from_slice(&section_records(section_headers, groups));
    out
}

/// The file names an object's `0xf3` run lists, in the order it lists them.
/// The run starts with a NUL byte (measured), which is not a name.
fn listed_file_names(bytes: &[u8]) -> Vec<String> {
    let Ok(subs) = subsections(bytes) else { return Vec::new() };
    let Some(sub) = subs.into_iter().find(|sub| sub.kind == crate::coff::CV_SECTION_FILE_NAMES)
    else {
        return Vec::new();
    };
    sub.bytes
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .collect()
}

/// The file names a module's line tables point at, in first-use order. Each
/// `0xf2` line subsection opens with a twelve-byte header and then repeats:
///
/// ```text
/// SFILE:      offset u32 | length u16 | flags u16 | name NUL...
/// file info:  end offset u32 | line blocks u16 | pad u16
/// block:      (start u24 | line count u8) | flags u16 | count x (4 B if flags & 0x80 else 1 B)
/// ```
///
/// `lld-link` puts exactly these names in the DBI's file table, while the `0xf3`
/// run an object carries names **every file it included** -- measured on the
/// stage-0 corpus, that made our file table 1,529,728 bytes where `lld-link`'s
/// whole DBI is 581,916 (段階4-FILEMAP). None when the object holds no line
/// subsection at all, which is what an object assembled without `-g` looks like.
fn line_files(bytes: &[u8]) -> Option<Vec<String>> {
    let subs = subsections(bytes).ok()?;
    let line_subs: Vec<_> =
        subs.into_iter().filter(|sub| sub.kind == crate::coff::CV_SECTION_LINES).collect();
    if line_subs.is_empty() {
        return None;
    }
    let mut names: Vec<String> = Vec::new();
    for sub in line_subs {
        let mut at = 12.min(sub.bytes.len());
        while at + 8 <= sub.bytes.len() {
            let Some(found) = sub.bytes[at + 8..].iter().position(|byte| *byte == 0) else {
                break;
            };
            let end = at + 8 + found;
            let name = String::from_utf8_lossy(&sub.bytes[at + 8..end]).into_owned();
            if !name.is_empty() && !names.contains(&name) {
                names.push(name);
            }
            at = end + 1;
            if at + 8 > sub.bytes.len() {
                break;
            }
            let blocks = u16::from_le_bytes([sub.bytes[at + 4], sub.bytes[at + 5]]) as usize;
            at += 8;
            for _ in 0..blocks {
                if at + 6 > sub.bytes.len() {
                    return None;
                }
                let count = sub.bytes[at + 3] as usize;
                let flags = u16::from_le_bytes([sub.bytes[at + 4], sub.bytes[at + 5]]);
                at += 6 + count * if flags & 0x80 != 0 { 4 } else { 1 };
                if at > sub.bytes.len() {
                    return None;
                }
            }
        }
    }
    // A name the object's own run does not know is a misread, not a source
    // file: the two lists come from the same section, so the referenced names
    // are a subset of the run.
    let known = listed_file_names(bytes);
    names.retain(|name| known.iter().any(|known| known == name));
    // A walk that names nothing is treated as no information at all, so the
    // caller keeps the file the object was compiled from (段階4-FILEMAP).
    (!names.is_empty()).then_some(names)
}

/// The source files an object's CodeView names, in the order the `0xf3`
/// subsection lists them. Copied line subsections index into this run, so the
/// module's own list stays exactly as the object wrote it. The run starts with
/// a NUL byte (measured), which is not a name.
pub fn source_files(bytes: &[u8]) -> Vec<String> {
    listed_file_names(bytes)
}

/// The file names a module's line tables actually reference. The DBI's global
/// file table holds these and not the whole `0xf3` run: the run names every
/// file an object included, which is far more than a debugger can point at
/// (段階4-FILEMAP). None when the object carries no line subsection, which is
/// what an object assembled without `-g` looks like.
pub fn referenced_source_files(bytes: &[u8]) -> Option<Vec<String>> {
    line_files(bytes)
}

/// The file info substream: which source files belong to which module.
/// [The layout](https://raw.githubusercontent.com/llvm/llvm-project/main/llvm/docs/PDB/DbiStream.md)
/// is a count of modules, a count of file entries, one index and one count per
/// module, then an offset per file entry and the names. Measured against
/// `lld-link`'s 84 bytes for a one-object link: `02 00` modules, `01 00` files,
/// indices `00 00 01 00`, counts `01 00 01 00`, offset `00 00 00 00`, then the
/// name and its NUL, padded out to four bytes (段階4-B-xxxi).
fn file_info_stream(modules: &[Module<'_>]) -> Vec<u8> {
    // The global table names each module's referenced files, and only when the
    // module has no line tables at all does it fall back to the object's own
    // file -- never the whole `0xf3` run, which is what made this substream
    // 1,529,728 bytes on the stage-0 corpus (段階4-FILEMAP).
    let lists: Vec<Vec<&str>> = modules
        .iter()
        .map(|module| {
            if module.referenced_files.is_empty() {
                module.source_files.iter().take(1).map(String::as_str).collect()
            } else {
                module.referenced_files.iter().map(String::as_str).collect()
            }
        })
        .collect();
    let files: Vec<&str> = lists.iter().flatten().copied().collect();
    let mut out = Vec::new();
    put16(&mut out, modules.len() as u16); // NumModules
    put16(&mut out, files.len() as u16); // NumSourceFiles
    let mut index = 0u16;
    for list in &lists {
        put16(&mut out, index); // ModIndices
        index += list.len() as u16;
    }
    for list in &lists {
        put16(&mut out, list.len() as u16); // ModFileCounts
    }
    let mut offset = 0u32;
    for file in &files {
        put32(&mut out, offset); // FileNameOffsets
        offset += file.len() as u32 + 1;
    }
    for file in &files {
        out.extend_from_slice(file.as_bytes());
        out.push(0);
    }
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    /// Two section headers, the way an image holds them: 40 bytes each.
    fn headers() -> Vec<u8> {
        let mut out = Vec::new();
        for (name, rva) in [(".text", 0x1000u32), (".rdata", 0x2000)] {
            let mut record = vec![0u8; 40];
            record[..name.len()].copy_from_slice(name.as_bytes());
            record[8..12].copy_from_slice(&6u32.to_le_bytes());
            record[12..16].copy_from_slice(&rva.to_le_bytes());
            record[36..40].copy_from_slice(&0x6000_0020u32.to_le_bytes());
            out.extend_from_slice(&record);
        }
        out
    }

    fn sample() -> Vec<Module<'static>> {
        vec![Module {
            name: "one.obj",
            obj_name: "one.obj",
            has_debug_info: true,
            contributions: vec![Contribution {
                section: 1,
                offset: 0,
                length: 6,
                characteristics: 0x6050_0020,
                data_crc: 0,
            }],
            symbols: Vec::new(),
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        }]
    }

    #[test]
    fn an_inputs_own_records_are_copied_and_counted() {
        // A stand-in for the object's symbol records: the stream holds them
        // verbatim after the signature word, and ModInfo's SymByteSize counts
        // the signature plus them (`lld-link`: 4 + 336 for the CodeView
        // fixture, measured in 段階4-B-xxii).
        let records =
            vec![0x06u8, 0x00, 0x01, 0x11, 0, 0, 0, 0, 0x04, 0x00, 0x0d, 0x01, 0, 0, 0, 0];
        let module = Module {
            name: "one.obj",
            obj_name: "one.obj",
            has_debug_info: true,
            contributions: vec![Contribution {
                section: 1,
                offset: 0,
                length: 6,
                characteristics: 0x6050_0020,
                data_crc: 0,
            }],
            symbols: records.clone(),
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        };
        let stream = module_stream(&module, &HashMap::new());
        assert_eq!(u32_at(&stream, 0), 4, "the signature comes first");
        assert_eq!(&stream[4..4 + records.len()], &records[..], "the records must be copied");
        assert_eq!(u32_at(&stream, 4 + records.len()), 0, "GlobalRefsSize closes the stream");
        assert_eq!(
            u32_at(&mod_info_record(&module, FIRST_MODULE_STREAM as u16, 0), 0x24) as usize,
            4 + records.len(),
            "SymByteSize has to count what was copied"
        );
    }

    #[test]
    fn subsections_are_walked_until_the_section_ends() {
        let mut bytes = vec![4u8, 0, 0, 0];
        bytes.extend_from_slice(&[0xf1, 0, 0, 0, 2, 0, 0, 0, 0xaa, 0xbb]);
        bytes.extend_from_slice(&[0, 0]); // padding to the next four-byte boundary
        bytes.extend_from_slice(&[0xf2, 0, 0, 0, 4, 0, 0, 0, 1, 2, 3, 4]);
        let subs = subsections(&bytes).expect("a well formed section");
        assert_eq!(subs.len(), 2);
        assert_eq!(subs[0].kind, CV_SECTION_SYMBOL_RECORDS);
        assert_eq!(subs[0].bytes, [0xaa, 0xbb]);
        assert_eq!(subs[1].kind, CV_SECTION_LINES);
        assert_eq!(subs[1].bytes, [1, 2, 3, 4]);
    }

    #[test]
    fn an_import_compiland_matches_the_records_lld_writes() {
        // Read out of `lld-link`'s own `Import:KERNEL32.dll` stream ✓ one group
        // is 116 bytes made of records of 22, 38, 46 and 2 with those leaves
        // (段階4-IMPORT5).
        let entries = [("GetCurrentProcessId", 0x000d_7870u32, 1u16)];
        let out = import_compilands("KERNEL32.dll", &entries);
        assert_eq!(out.len(), 116, "the group is not the size lld writes");
        let mut at = 0;
        let mut seen = Vec::new();
        while at + 4 <= out.len() {
            let len = u16::from_le_bytes([out[at], out[at + 1]]);
            let leaf = u16::from_le_bytes([out[at + 2], out[at + 3]]);
            seen.push((len as u32, leaf as u32));
            at += 2 + len as usize;
            at = at.next_multiple_of(4);
        }
        assert_eq!(
            seen,
            vec![(22, 0x1101), (38, 0x113c), (46, 0x1102), (2, 0x0006)],
            "the group does not read the way lld's does"
        );
        // The thunk names the record that closes the group ✓ the S_END starts at
        // 112 here, where lld's group -- four bytes further on because of the
        // subsection signature -- has 116.
        assert_eq!(u32::from_le_bytes([out[72], out[73], out[74], out[75]]), 112);
        assert_eq!(&out[89..108], b"GetCurrentProcessId");
    }

    #[test]
    fn records_are_copied_with_their_padding_counted() {
        // An already aligned record is copied verbatim.
        let mut out = Vec::new();
        let one = [0x06u8, 0x00, 0x01, 0x11, 0, 0, 0, 0];
        assert_eq!(copy_records(&mut out, &one).map(|maps| maps.len()), Some(1));
        assert_eq!(out, one);
        // A record whose extent is seven grows to eight and says so in its
        // length word: measured on `cl`'s `S_OBJNAME`, 108 becomes 110.
        out.clear();
        let odd = [0x05u8, 0x00, 0x01, 0x11, b'a', b'b', b'c'];
        let maps = copy_records(&mut out, &odd).expect("one record");
        assert_eq!(maps.len(), 1);
        assert_eq!(out.len(), 8, "the copy must end on four bytes");
        assert_eq!(u16::from_le_bytes([out[0], out[1]]), 6, "the length word counts the padding");
        assert_eq!(&out[2..7], &odd[2..7]);
        assert_eq!(out[7], 0);
        // The map names where a byte of the source ended up: this second copy
        // starts after the first one, eight bytes in.
        let maps = copy_records(&mut out, &odd).expect("one record");
        let map = &maps[0];
        assert_eq!((map.from, map.to, map.len, map.kind), (0, 8, 7, 0x1101));
        assert_eq!(out[map.to + 6], b'c');
    }

    #[test]
    fn module_streams_leave_out_udts_and_constants() {
        // `lld-link` writes neither kind into a module stream (段階4-OPT7).
        let mut out = Vec::new();
        let udt = [0x06u8, 0x00, 0x08, 0x11, 0, 0, 0, 0]; // S_UDT (0x1108)
        let constant = [0x06u8, 0x00, 0x07, 0x11, 0, 0, 0, 0]; // S_CONSTANT
        let keep = [0x06u8, 0x00, 0x01, 0x11, 0, 0, 0, 0]; // S_OBJNAME
        let bytes: Vec<u8> = udt.into_iter().chain(constant).chain(keep).collect::<Vec<u8>>();
        let maps = copy_records(&mut out, &bytes).expect("the run walks");
        assert_eq!(maps.len(), 1, "only the survivor should be copied");
        assert_eq!(u16::from_le_bytes([out[2], out[3]]), 0x1101);
        assert_eq!(out.len(), 8, "the dropped records leave no bytes behind");
    }

    #[test]
    fn procedure_records_lose_their_id_form() {
        for (from, to) in ID_FORM_TO_PLAIN {
            let mut out = Vec::new();
            let record = [0x06u8, 0x00, (from & 0xff) as u8, (from >> 8) as u8, 0, 0, 0, 0];
            assert_eq!(copy_records(&mut out, &record).map(|maps| maps.len()), Some(1));
            assert_eq!(u16::from_le_bytes([out[2], out[3]]), to, "kind {from:x} was not remapped");
        }
    }

    #[test]
    fn a_record_that_does_not_fit_the_subsection_is_a_walk_failure() {
        let mut out = Vec::new();
        let broken = [0xffu8, 0x00, 0x01, 0x11, 0, 0, 0, 0];
        assert_eq!(copy_records(&mut out, &broken), None);
        assert!(out.is_empty(), "a walk that failed must leave nothing behind");
    }

    #[test]
    fn a_procedure_record_names_its_closing_record() {
        // A procedure record with an eight byte body, then the closing record:
        // the signature covers 0..4, the procedure is at 4..16 and the closer
        // at 16..20. `lld-link` writes 16 -- the closer's own offset -- and
        // parent 0 for a scope nothing encloses (段階3-RUSTPDB, byte-compared
        // with its module stream for a `hello` Cargo build).
        let mut column = vec![
            0, 0, 0, 0, // signature
            0x0a, 0x00, 0x10, 0x11, 0, 0, 0, 0, 0, 0, 0, 0, 0x02, 0x00, 0x06, 0x00,
        ];
        fix_scope_links(&mut column);
        assert_eq!(u32_at(&column, 12), 16);
        assert_eq!(u32_at(&column, 8), 0, "the parent field names nobody");
    }

    #[test]
    fn nested_scopes_close_in_order_and_name_their_parent() {
        // An outer procedure, an inner one, then the two closing records --
        // and the same shape with an `S_INLINESITE` (0x114d) in the middle,
        // whose zero parent/end was the direct cause of the Visual Studio
        // "variable not defined" failure (段階3-RUSTPDB).
        let mut column = Vec::new();
        column.extend_from_slice(&[0, 0, 0, 0]); // signature
        for kind in [0x1110u16, 0x114d, 0x110f] {
            column.extend_from_slice(&[0x0a, 0x00, (kind & 0xff) as u8, (kind >> 8) as u8]);
            column.resize(column.len() + 8, 0);
        }
        for kind in [0x114eu16, 0x0006, 0x0006] {
            column.extend_from_slice(&[0x02, 0x00, (kind & 0xff) as u8, (kind >> 8) as u8]);
        }
        // 4..16 outer proc, 16..28 site, 28..40 inner proc, then the closers
        // at 40 (the site's S_INLINESITE_END pairs the *inner* proc first),
        // 44 (closes the site) and 48 (closes the outer proc).
        fix_scope_links(&mut column);
        assert_eq!(u32_at(&column, 8), 0, "the outer procedure names nobody");
        assert_eq!(u32_at(&column, 20), 4, "the inline site names the procedure");
        assert_eq!(u32_at(&column, 24), 44, "the inline site's closer");
        assert_eq!(u32_at(&column, 32), 16, "the inner procedure names the site");
        assert_eq!(u32_at(&column, 36), 40, "and the record that closes it");
        assert_eq!(u32_at(&column, 12), 48, "the outer procedure closes last");
    }

    #[test]
    fn the_source_files_of_a_section_are_counted() {
        // The object's `0xf3` subsection starts with an empty name, then the
        // file itself: measured on the CodeView fixture, and one file is what
        // `lld-link` reports for that module.
        let mut bytes = vec![4, 0, 0, 0];
        let push = |kind: u32, body: &[u8], out: &mut Vec<u8>| {
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
            let pad = body.len().next_multiple_of(4) - body.len();
            out.resize(out.len() + pad, 0);
        };
        push(0xf1, &[1, 2, 3, 4], &mut bytes);
        push(0xf3, b"\0one.c\0\0", &mut bytes);
        assert_eq!(count_source_files(&bytes), 1);
        // A second file in the same subsection counts too.
        bytes.clear();
        bytes.extend_from_slice(&[4, 0, 0, 0]);
        push(0xf3, b"\0one.c\0two.c\0\0\0", &mut bytes);
        assert_eq!(count_source_files(&bytes), 2);
        assert_eq!(count_source_files(&[0xff, 0xff, 0xff, 0xff]), 0);
    }

    #[test]
    fn the_line_subsections_keep_their_framing() {
        // Two subsections and a symbol section between them: only the line and
        // counted-table ones are copied, each with its kind and size words and
        // padded to four bytes (measured against `lld-link`'s module stream).
        let mut bytes = vec![4, 0, 0, 0];
        let push = |kind: u32, body: &[u8], out: &mut Vec<u8>| {
            out.extend_from_slice(&kind.to_le_bytes());
            out.extend_from_slice(&(body.len() as u32).to_le_bytes());
            out.extend_from_slice(body);
            let pad = body.len().next_multiple_of(4) - body.len();
            out.resize(out.len() + pad, 0);
        };
        push(0xf2, &[1, 2, 3, 4, 5], &mut bytes);
        push(0xf1, &[9, 9], &mut bytes);
        push(0xf4, &[7; 6], &mut bytes);
        let mut dest = Vec::new();
        let maps = copy_line_sections(&bytes, &mut dest);
        assert_eq!(dest.len(), 16 + 16, "the framing and the padding to four bytes are kept");
        // The maps say where each copied run sits, so the object's relocations
        // can be applied at the moved position.
        assert_eq!(maps.len(), 2, "one map per copied subsection");
        assert_eq!((maps[0].from, maps[0].to, maps[0].len), (12, 8, 5));
        assert_eq!((maps[1].from, maps[1].to, maps[1].len), (40, 24, 6));
        assert_eq!(u32_at(&dest, 0), 0xf2);
        assert_eq!(u32_at(&dest, 4), 5);
        assert_eq!(u32_at(&dest, 16), 0xf4);
        assert_eq!(dest.iter().filter(|byte| **byte == 7).count(), 6);
        // A section that does not walk loses the line information rather than
        // inventing a tail.
        assert!(copy_line_sections(&[0xff, 0xff, 0xff, 0xff], &mut Vec::new()).is_empty());
    }

    #[test]
    fn the_linker_module_names_where_the_link_ran() {
        let prov = Provenance {
            producer: "mold-link",
            cwd: "C:\\work",
            exe: "C:\\bin\\mold-link.exe",
            pdb: "C:\\work\\out.pdb",
            cmd: "mold-link /OUT:out.exe out.obj",
        };
        let records = linker_symbols(&prov, &[], &[]);
        // S_OBJNAME then S_COMPILE3, each ending on four bytes, and nothing
        // after them while the environment block is held back.
        // S_OBJNAME, then S_COMPILE3, then the environment block, each ending on
        // four bytes, and nothing after them.
        assert_eq!(u16::from_le_bytes([records[2], records[3]]), S_OBJNAME);
        let second = 2 + usize::from(u16::from_le_bytes([records[0], records[1]]));
        assert_eq!(second % 4, 0, "the first record ends on four bytes");
        assert_eq!(u16::from_le_bytes([records[second + 2], records[second + 3]]), S_COMPILE3);
        let third =
            second + 2 + usize::from(u16::from_le_bytes([records[second], records[second + 1]]));
        assert_eq!(u16::from_le_bytes([records[third + 2], records[third + 3]]), S_ENVBLOCK);
        assert_eq!(
            third + 2 + usize::from(u16::from_le_bytes([records[third], records[third + 1]])),
            records.len(),
            "the block is the last record"
        );
        // The run of pairs ends with an empty name and the NUL the reader still
        // wants after it (measured against `llvm-pdbutil` in 段階4-B-xxx).
        assert_eq!(records[records.len() - 1], 0);
        assert_eq!(records[records.len() - 2], 0);
        let text = String::from_utf8_lossy(&records).into_owned();
        for want in ["* Linker *", "mold-link", "cwd", "exe", "pdb", "cmd", "C:\\work"] {
            assert!(text.contains(want), "{want} is missing from the records");
        }
        assert_eq!(records.len() % 4, 0, "the whole run ends on four bytes");
    }

    #[test]
    fn subsections_end_on_four_byte_boundaries() {
        // A subsection of three bytes is padded before the next header: an
        // object built by `cl /Z7` holds one of 129 bytes whose successor comes
        // 136 bytes later. Advancing by the exact size desynchronised the walk
        // and the next header was read out of the middle of the contents.
        let mut bytes = vec![4u8, 0, 0, 0];
        bytes.extend_from_slice(&[0xf1, 0, 0, 0, 3, 0, 0, 0, b'a', b'b', b'c', 0]);
        bytes.extend_from_slice(&[0xf2, 0, 0, 0, 4, 0, 0, 0, 1, 2, 3, 4]);
        let subs = subsections(&bytes).expect("a padded chain");
        assert_eq!(subs.len(), 2, "a subsection was lost after the padding");
        assert_eq!(subs[0].bytes, [b'a', b'b', b'c']);
        assert_eq!(subs[1].kind, CV_SECTION_LINES);
        assert_eq!(subs[1].bytes, [1, 2, 3, 4]);
    }

    #[test]
    fn a_subsection_reaching_past_the_section_is_refused() {
        let bytes = vec![4u8, 0, 0, 0, 0xf1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0];
        let err = subsections(&bytes).unwrap_err();
        assert!(err.contains("past the end"), "{err}");
    }

    #[test]
    fn a_directory_pointing_outside_the_section_is_refused() {
        assert!(subsections(&[0u8, 0, 0, 0]).is_err(), "a section too short to hold one");
        // The only entry points at the section's own end.
        assert!(subsections(&[4, 0, 0, 0, 0, 0, 0, 0]).is_err());
        // A header whose body would run past the end is refused, not truncated.
        assert!(subsections(&[4, 0, 0, 0, 0xf1, 0, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0]).is_err());
        // A subsection of no bytes is legitimate and ends the chain at the end.
        let subs =
            subsections(&[4, 0, 0, 0, 0xf1, 0, 0, 0, 0, 0, 0, 0]).expect("an empty subsection");
        assert_eq!(subs.len(), 1);
        assert!(subs[0].bytes.is_empty());
    }

    #[test]
    fn the_section_map_lists_each_image_section_and_closes() {
        // Two sections: one executed, one data. The map is the count twice, a
        // 20-byte row each, and the terminator.
        let mut headers = vec![0u8; 80];
        headers[0..8].copy_from_slice(b".text\0\0\0");
        headers[8..12].copy_from_slice(&6u32.to_le_bytes());
        headers[36..40].copy_from_slice(&(0x6000_0020u32).to_le_bytes());
        headers[40..48].copy_from_slice(b".rdata\0\0");
        headers[48..52].copy_from_slice(&128u32.to_le_bytes());
        headers[76..80].copy_from_slice(&(0x4000_0040u32).to_le_bytes());
        let map = section_map_stream(&headers);
        assert_eq!(map.len(), 4 + 3 * 20);
        assert_eq!(u16::from_le_bytes([map[0], map[1]]), 3);
        assert_eq!(u16::from_le_bytes([map[2], map[3]]), 3);
        assert_eq!(u32_at(&map, 4), 0x010d, "the executed section");
        assert_eq!(u32_at(&map, 8), 1 << 16, "its number is the upper half");
        assert_eq!(u32_at(&map, 20), 6, "and the row ends with its size");
        assert_eq!(u32_at(&map, 24), 0x0109, "the data section");
        assert_eq!(u32_at(&map, 40), 128);
        assert_eq!(u32_at(&map, 44), 0x0208, "the terminator");
        assert_eq!(u32_at(&map, 48), 3 << 16);
        assert_eq!(u32_at(&map, 60), u32::MAX);
        assert_eq!(section_map_stream(&[]).len(), 4 + 20, "an image with no sections still closes");
    }

    #[test]
    fn the_synthetic_module_nominates_no_contribution() {
        // A real compiland names its first range in the nested contribution;
        // `lld-link` fills the synthetic module's with 0xffff / 0xffffffff
        // markers instead, even though it lists the linker's own ranges in the
        // section contributions substream (段階4-B-xxxv).
        let real = Module {
            name: "one.obj",
            obj_name: "one.obj",
            has_debug_info: true,
            contributions: vec![Contribution {
                section: 4,
                offset: 0,
                length: 28,
                characteristics: 0x4000_0040,
                data_crc: 0,
            }],
            symbols: Vec::new(),
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        };
        let record = mod_info_record(&real, FIRST_MODULE_STREAM as u16, 0);
        assert_eq!(u16::from_le_bytes([record[4], record[5]]), 4, "a compiland names its section");
        assert_eq!(u32_at(&record, 12), 28);
        assert_eq!(u32_at(&record, 16), 0x4000_0040);
        assert_eq!(u16::from_le_bytes([record[20], record[21]]), 0, "its own module index");
        let synthetic = Module { obj_name: "", ..real };
        let record = mod_info_record(&synthetic, FIRST_MODULE_STREAM as u16, 1);
        assert_eq!(u16::from_le_bytes([record[4], record[5]]), u16::MAX, "no section");
        assert_eq!(u32_at(&record, 12), u32::MAX, "no length");
        assert_eq!(u32_at(&record, 16), 0, "no characteristics");
        assert_eq!(u16::from_le_bytes([record[20], record[21]]), u16::MAX, "no module index");
    }

    #[test]
    fn contributions_are_listed_by_section_and_keep_their_module() {
        // Two compilands sharing two sections: `lld-link` puts the rows in
        // section order, so the module column alternates down the list
        // (measured on a two-compiland link, 段階4-B-xxxv).
        let row = |section: u16, offset: u32, length: u32| Contribution {
            section,
            offset,
            length,
            characteristics: 0x40,
            data_crc: 0,
        };
        let first = Module {
            name: "a.obj",
            obj_name: "a.obj",
            has_debug_info: true,
            contributions: vec![row(1, 0, 17), row(2, 0, 8)],
            symbols: Vec::new(),
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        };
        let second = Module {
            name: "b.obj",
            obj_name: "b.obj",
            has_debug_info: true,
            contributions: vec![row(1, 32, 25), row(2, 8, 8)],
            symbols: Vec::new(),
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        };
        let out = contribution_stream(&[first, second]);
        assert_eq!(out.len(), 4 + 4 * 28);
        for (n, (section, offset, module)) in
            [(1u16, 0u32, 0u16), (1, 32, 1), (2, 0, 0), (2, 8, 1)].into_iter().enumerate()
        {
            let at = 4 + n * 28;
            assert_eq!(u16::from_le_bytes([out[at], out[at + 1]]), section, "row {n} section");
            assert_eq!(u32_at(&out, at + 4), offset, "row {n} offset");
            assert_eq!(u16::from_le_bytes([out[at + 16], out[at + 17]]), module, "row {n} module");
        }
    }

    #[test]
    fn the_linker_ranges_join_the_section_contributions() {
        // The substream is a version word and then one 28-byte row per range,
        // with no count word: the length is what says how many rows follow.
        // `lld-link` attributes the debug directory and the CodeView record to
        // the synthetic module this way (段階4-B-xxxv).
        let mut modules = sample();
        modules.push(Module {
            name: "* Linker *",
            obj_name: "",
            has_debug_info: true,
            contributions: vec![Contribution {
                section: 4,
                offset: 0,
                length: 28,
                characteristics: 0x4000_0040,
                data_crc: 0,
            }],
            symbols: Vec::new(),
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        });
        let out = contribution_stream(&modules);
        assert_eq!(u32_at(&out, 0), 0xEFFE_0000 + 19970605, "the version word comes first");
        assert_eq!(
            out.len() - 4,
            28 * (modules.iter().map(|m| m.contributions.len()).sum::<usize>())
        );
        let row = 4 + 28 * (modules.len() - 1);
        assert_eq!(u16::from_le_bytes([out[row], out[row + 1]]), 4, "the image section number");
        assert_eq!(u32_at(&out, row + 4), 0, "the offset within it");
        assert_eq!(u32_at(&out, row + 8), 28, "the debug directory entry");
        assert_eq!(u32_at(&out, row + 12), 0x4000_0040, "the section's characteristics");
    }

    #[test]
    fn the_container_names_every_stream_it_holds() {
        let (file, _) = build(
            &[],
            1,
            0x1234_5678,
            "x.pdb",
            sample(),
            &headers(),
            &Provenance { producer: "mold", cwd: "c", exe: "e", pdb: "x.pdb", cmd: "c e x.pdb" },
            &TypeStreams::default(),
            &[],
            &[],
            &[],
            None,
        );
        assert!(file.starts_with(MAGIC));
        assert_eq!(u32_at(&file, 32), BLOCK as u32);
        let blocks = u32_at(&file, 40) as usize;
        assert_eq!(file.len(), blocks * BLOCK, "the block count and the file disagree");
        assert_eq!(u32_at(&file, 36), 2, "the live free block map is not the second");
        // The superblock names the block holding the list of directory blocks;
        // that list gives the blocks the directory itself occupies.
        let map_block = u32_at(&file, 52) as usize;
        let directory_block = u32_at(&file, map_block * BLOCK) as usize;
        let count = u32_at(&file, directory_block * BLOCK) as usize;
        assert_eq!(
            count,
            FIRST_MODULE_STREAM + 3,
            "one module stream, the linker's own module stream, and one section-header dump"
        );
        // Every stream's blocks lie inside the file.
        let mut at = directory_block * BLOCK + 4;
        let mut sizes = Vec::new();
        for _ in 0..count {
            sizes.push(u32_at(&file, at) as usize);
            at += 4;
        }
        for size in &sizes {
            for _ in 0..size.div_ceil(BLOCK) {
                let block = u32_at(&file, at) as usize;
                assert!(block < blocks, "stream block {block} is past the {blocks} the file holds");
                at += 4;
            }
        }
        let declared = u32_at(&file, 44) as usize;
        assert_eq!(
            at - directory_block * BLOCK,
            declared,
            "the directory is not as long as declared"
        );
    }

    #[test]
    fn the_file_table_lists_each_source_file_once() {
        // The DBI's file info substream: the counts, one index and one count per
        // module, an offset per file, then the names. Measured byte for byte
        // against `lld-link`'s 84 bytes in 段階4-B-xxxi.
        let mut first = sample();
        first[0].source_files = vec!["C:\\work\\one.c".to_owned()];
        first[0].source_file_count = 1;
        let table = file_info_stream(&first);
        assert_eq!(u16::from_le_bytes([table[0], table[1]]), 1, "one module");
        assert_eq!(u16::from_le_bytes([table[2], table[3]]), 1, "one file");
        for (at, want) in [(4, 0u16), (6, 1)] {
            assert_eq!(u16::from_le_bytes([table[at], table[at + 1]]), want, "word at {at}");
        }
        assert_eq!(u32::from_le_bytes([table[8], table[9], table[10], table[11]]), 0);
        assert_eq!(&table[12..12 + "C:\\work\\one.c".len()], b"C:\\work\\one.c");
        assert_eq!(table[12 + "C:\\work\\one.c".len()], 0, "the name is terminated");
        assert_eq!(table.len() % 4, 0, "the substream ends on four bytes");
    }

    #[test]
    fn a_pointer_cites_the_merged_index_of_what_it_points_at() {
        // Two objects both describe "pointer to the same procedure". Each names
        // it by its own number, so the citations only agree once each has been
        // rewritten -- and once they agree, one record is enough. Left alone,
        // the second object keeps an index into its own numbering, which points
        // at some other object's type after the merge (段階4-TPISIZE3).
        fn procedure(name: u8) -> Vec<u8> {
            let mut record = vec![0u8; 18];
            record[0..2].copy_from_slice(&16u16.to_le_bytes()); // length, minus itself
            record[2..4].copy_from_slice(&0x1008u16.to_le_bytes()); // LF_PROCEDURE
            record[6..10].copy_from_slice(&0x0002u32.to_le_bytes()); // return type
            record[12..16].copy_from_slice(&0x1500u32.to_le_bytes()); // argument list
            record[16] = name;
            record[17] = 0;
            record
        }
        fn pointer(cited: u32) -> Vec<u8> {
            let mut record = vec![0u8; 12];
            record[0..2].copy_from_slice(&10u16.to_le_bytes()); // length, minus itself
            record[2..4].copy_from_slice(&0x1002u16.to_le_bytes()); // LF_POINTER
            record[4..8].copy_from_slice(&cited.to_le_bytes()); // the type pointed at
            record[8..12].copy_from_slice(&0u32.to_le_bytes()); // attributes
            record
        }
        let first = vec![procedure(b'f'), pointer(0x1000)];
        // The second object starts with a different procedure, so its pointer
        // cites 0x1001 for the same procedure the first one calls 0x1000.
        let second = vec![procedure(b'g'), first[0].clone(), pointer(0x1001)];
        let owned = [first, second];
        let lists: Vec<Vec<&[u8]>> =
            owned.iter().map(|list| list.iter().map(Vec::as_slice).collect()).collect();
        let merged = merge_types(&lists);

        let mut pointers = 0;
        let mut at = 0;
        while at + 4 <= merged.tpi.len() {
            let len = u16::from_le_bytes([merged.tpi[at], merged.tpi[at + 1]]) as usize;
            let kind = u16::from_le_bytes([merged.tpi[at + 2], merged.tpi[at + 3]]);
            assert!(len >= 2 && at + 2 + len <= merged.tpi.len(), "a record runs past the stream");
            if kind == 0x1002 {
                pointers += 1;
                let cited = u32::from_le_bytes([
                    merged.tpi[at + 4],
                    merged.tpi[at + 5],
                    merged.tpi[at + 6],
                    merged.tpi[at + 7],
                ]);
                assert_eq!(cited, 0x1000, "the pointer cites {cited:#x}, not the merged index");
            }
            at += 2 + len;
        }
        // Both pointers now cite the merged index. Left alone the second one
        // cited 0x1001 -- after the merge the pointer's own number, a cycle
        // `llvm-pdbutil dump --types` walks into and dies on (段階3-RUSTPDB).
        assert!(pointers >= 1, "no pointer was written at all");
    }

    #[test]
    fn a_field_list_names_the_merged_type_of_its_member() {
        // A field list holds nested records, and an `LF_MEMBER` inside one names
        // its type by the object's own number, exactly as a top-level record
        // does. The same goes for the field list an `LF_STRUCTURE` names. Leaving
        // either alone makes the merged stream point at another object's type
        // (段階4-TPISIZE4). The member records carry no length words: LLVM's
        // `handleFieldList` computes each extent from its kind, and the names
        // are plain strings even when the structure claims a unique name
        // (段階3-RUSTPDB, read from `TypeRecordMapping.cpp`).
        fn procedure(name: u8) -> Vec<u8> {
            let mut record = vec![0u8; 20];
            record[0..2].copy_from_slice(&18u16.to_le_bytes());
            record[2..4].copy_from_slice(&0x1008u16.to_le_bytes()); // LF_PROCEDURE
            record[4..8].copy_from_slice(&0x0002u32.to_le_bytes()); // return type
            record[12..16].copy_from_slice(&0x1500u32.to_le_bytes()); // argument list
            record[16] = name;
            record
        }
        fn field_list(cited: u32) -> Vec<u8> {
            let mut record = vec![0u8; 16];
            record[0..2].copy_from_slice(&14u16.to_le_bytes());
            record[2..4].copy_from_slice(&0x1203u16.to_le_bytes()); // LF_FIELDLIST
            record[4..6].copy_from_slice(&0x150Du16.to_le_bytes()); // LF_MEMBER
            record[8..12].copy_from_slice(&cited.to_le_bytes()); // its type
            record[12..14].copy_from_slice(&0u16.to_le_bytes()); // plain field offset
            record[14] = b'm';
            record
        }
        fn structure(field_list: u32) -> Vec<u8> {
            let mut record = vec![0u8; 20];
            record[0..2].copy_from_slice(&18u16.to_le_bytes());
            record[2..4].copy_from_slice(&0x1505u16.to_le_bytes()); // LF_STRUCTURE
            record[8..12].copy_from_slice(&field_list.to_le_bytes());
            record
        }

        let first = vec![procedure(b'f'), field_list(0x1000), structure(0x1001)];
        let second = vec![
            procedure(b'g'),
            procedure(b'f'),
            field_list(0x1001), // the same procedure, under this object's number
            structure(0x1002),
        ];
        let lists =
            [&first, &second].map(|list| list.iter().map(Vec::as_slice).collect::<Vec<_>>());
        let merged = merge_types(&lists);

        let mut member_cites = Vec::new();
        let mut struct_cites = Vec::new();
        let mut at = 0;
        while at + 4 <= merged.tpi.len() {
            let len = u16::from_le_bytes([merged.tpi[at], merged.tpi[at + 1]]) as usize;
            let kind = u16::from_le_bytes([merged.tpi[at + 2], merged.tpi[at + 3]]);
            assert!(len >= 2 && at + 2 + len <= merged.tpi.len(), "a record runs past the stream");
            let word_at = |offset: usize| {
                u32::from_le_bytes([
                    merged.tpi[at + offset],
                    merged.tpi[at + offset + 1],
                    merged.tpi[at + offset + 2],
                    merged.tpi[at + offset + 3],
                ])
            };
            if kind == 0x1505 {
                struct_cites.push(word_at(8));
            } else if kind == 0x1203 {
                // One member per list here: kind, attributes, type, offset, name.
                if u16::from_le_bytes([merged.tpi[at + 4], merged.tpi[at + 5]]) == 0x150D {
                    member_cites.push(word_at(8));
                }
            }
            at += 2 + len;
            at = (at + 3) & !3;
        }
        assert_eq!(member_cites, vec![0x1000, 0x1000], "a member cites the wrong type");
        assert_eq!(struct_cites, vec![0x1001, 0x1004], "a structure cites the wrong field list");
    }

    #[test]
    fn a_symbol_column_cites_the_merged_types_of_locals_and_inlinees() {
        // A module stream carries `S_LOCAL` (0x113e) records naming a variable's
        // type, `S_INLINESITE` (0x114d) naming the inlinee in the id stream, and
        // `S_INLINEES` (0x1168) listing them. None of these were rewritten, so a
        // Cargo PDB's locals resolved to whatever record happened to share the
        // number after the merge -- `llvm-pdbutil dump --symbols` walked into a
        // type whose shape did not fit and died with an access violation, and
        // Visual Studio reported `no such variable` (段階3-RUSTPDB, measured on
        // `hello.01fle0ovy4nio6izz3s8xt6ww.1soen57.rcgu.o` linked both ways).
        let mut column = Vec::new();
        // S_LOCAL: type word four bytes in. It cites 0x1001 of its own object.
        push_record(&mut column, 0x113e, &[0x01, 0x10, 0, 0, b'v', 0]);
        // S_INLINESITE: parent, end, then the inlinee's id-stream number.
        push_record(&mut column, 0x114d, &[0, 0, 0, 0, 0, 0, 0, 0, 3, 0x10, 0, 0]);
        push_record(&mut column, 0x114d, &[0u8; 12]);
        // S_INLINEES: a count, two pad bytes, and that many id-stream entries
        // (a measured record: length 14 = count + pad + 2 words).
        push_record(&mut column, 0x1168, &{
            let mut body = vec![2u16.to_le_bytes()[0], 0, 0, 0];
            body.extend_from_slice(&0x1002u32.to_le_bytes());
            body.extend_from_slice(&0x1003u32.to_le_bytes());
            body
        });
        // Object numbering for the map: 0 and 1 are this object's TPI records,
        // 2 and 3 its id records (both streams number from 0x1000 in the
        // object, and the map's flag says which stream a position went to).
        let map = vec![(false, 0x1007), (false, 0x1008), (true, 0x1011), (true, 0x1012)];
        remap_type_indices(&mut column, &map);

        let mut at = 0;
        let mut locals = Vec::new();
        let mut sites = Vec::new();
        let mut lists = Vec::new();
        while at + 4 <= column.len() {
            let len = u16::from_le_bytes([column[at], column[at + 1]]) as usize;
            let kind = u16::from_le_bytes([column[at + 2], column[at + 3]]);
            let word_at = |offset: usize| {
                u32::from_le_bytes([
                    column[at + offset],
                    column[at + offset + 1],
                    column[at + offset + 2],
                    column[at + offset + 3],
                ])
            };
            match kind {
                0x113e => locals.push(word_at(4)),
                0x114d => sites.push(word_at(12)),
                0x1168 => lists.push([word_at(8), word_at(12)]),
                _ => {}
            }
            at += 2 + len;
            at = (at + 3) & !3;
        }
        assert_eq!(locals, vec![0x1008], "S_LOCAL must name the merged TPI type");
        assert_eq!(sites, vec![0x1012, 0], "S_INLINESITE must name the merged inlinee");
        assert_eq!(lists, vec![[0x1011, 0x1012]], "S_INLINEES must name the merged id records");
    }

    #[test]
    fn a_type_nothing_kept_cites_is_left_out_of_the_streams() {
        // The caller says which records an object can reach; the rest must not
        // take up space or numbering, while the map keeps its shape so later
        // citations still resolve (段階4-TPISIZE6).
        fn procedure(name: u8) -> Vec<u8> {
            let mut record = vec![0u8; 20];
            record[0..2].copy_from_slice(&18u16.to_le_bytes());
            record[2..4].copy_from_slice(&0x1008u16.to_le_bytes()); // LF_PROCEDURE
            record[16] = name;
            record
        }
        let owned = [procedure(b'f'), procedure(b'g')];
        let list: Vec<&[u8]> = owned.iter().map(Vec::as_slice).collect();
        let merged = merge_types_pruned(&[list], &[std::collections::HashSet::from([0usize])]);

        let mut names = Vec::new();
        let mut at = 0;
        while at + 4 <= merged.tpi.len() {
            let len = u16::from_le_bytes([merged.tpi[at], merged.tpi[at + 1]]) as usize;
            names.push(merged.tpi[at + 16]);
            at += 2 + len;
        }
        assert_eq!(names, vec![b'f'], "the unreached record was written anyway");
        assert_eq!(merged.tpi.len(), 20, "the stream should hold one record");
        assert_eq!(merged.maps[0].len(), 2, "the map still covers the object's numbering");
        assert_eq!(merged.maps[0][1], (false, 0), "the dropped slot names nothing");
    }

    #[test]
    fn the_source_file_names_are_the_ones_the_line_tables_use() {
        // The `0xf3` run names every file an object included, which is far more
        // than a debugger can point at; the file tables hold the names its line
        // subsections reference (段階4-FILEMAP).
        let mut section = Vec::new();
        put32(&mut section, 4);
        put32(&mut section, crate::coff::CV_SECTION_FILE_NAMES);
        put32(&mut section, 20);
        section.extend_from_slice(b"\0C:\\a.c\0b.h\0c.h\0d.h\0");
        section.resize(section.len().next_multiple_of(4), 0);

        let mut lines = vec![0u8; 12]; // the line header: flags, object file, pad, coverage
        lines.extend_from_slice(&0u32.to_le_bytes()); // SFILE offset
        lines.extend_from_slice(&3u16.to_le_bytes()); // SFILE length
        lines.extend_from_slice(&0u16.to_le_bytes()); // SFILE flags
        lines.extend_from_slice(b"C:\\a.c\0");
        lines.extend_from_slice(&10u32.to_le_bytes()); // the range's end offset
        lines.extend_from_slice(&1u16.to_le_bytes()); // one line block follows
        lines.extend_from_slice(&0u16.to_le_bytes()); // padding
        lines.extend_from_slice(&[0, 0, 0, 1, 0, 0]); // start, one line, one-byte numbers
        lines.extend_from_slice(&[20, 0, 0, 0]); // the line number itself
        lines.resize(lines.len().next_multiple_of(4), 0);
        put32(&mut section, crate::coff::CV_SECTION_LINES);
        put32(&mut section, lines.len() as u32);
        section.extend_from_slice(&lines);
        section.resize(section.len().next_multiple_of(4), 0);
        // The module's own run is kept as the object wrote it, because copied
        // line subsections index into it.
        assert_eq!(source_files(&section), ["C:\\a.c", "b.h", "c.h", "d.h"]);
        // The DBI's global table names only what the line tables point at.
        assert_eq!(referenced_source_files(&section), Some(vec!["C:\\a.c".to_owned()]));

        // An object assembled without `-g` has no line subsection, and the
        // file it was compiled from is all that is left to name.
        let mut plain = Vec::new();
        put32(&mut plain, 4);
        put32(&mut plain, crate::coff::CV_SECTION_FILE_NAMES);
        put32(&mut plain, 12);
        plain.extend_from_slice(b"\0C:\\a.c\0b.h\0");
        plain.resize(plain.len().next_multiple_of(4), 0);
        assert_eq!(source_files(&plain), ["C:\\a.c", "b.h"]);
        assert_eq!(referenced_source_files(&plain), None, "no line subsection to point at");
    }

    #[test]
    fn the_declared_substream_lengths_fill_the_dbi_stream() {
        // A DBI stream whose declared lengths do not add up to its own length is
        // read as corrupt, and `llvm-pdbutil` then reports no modules at all.
        let parts = DbiParts {
            mod_info: vec![0u8; 64],
            contributions: vec![0u8; 28],
            section_map: vec![0u8; 4],
            file_info: file_info_stream(&sample()),
            optional_header: vec![0xffu8; 22],
            ec: ec_stream("some.pdb"),
        };
        let stream = dbi_stream(&parts, u16::MAX, u16::MAX, u16::MAX);
        let sum = 64
            + parts.mod_info.len()
            + parts.contributions.len()
            + parts.section_map.len()
            + parts.file_info.len()
            + parts.ec.len()
            + parts.optional_header.len();
        assert_eq!(stream.len(), sum, "the declared lengths do not cover the stream");
        // The File Info table has to have a row for every module.
        assert_eq!(u16::from_le_bytes([parts.file_info[0], parts.file_info[1]]), 1);
        assert_eq!(parts.file_info.len(), 4 + 2 + 2);
        assert!(
            parts.file_info[4..].iter().all(|byte| *byte == 0),
            "an offset past the empty file arrays sends a reader off the stream"
        );
    }

    #[test]
    fn the_global_names_table_holds_its_names_then_their_offsets() {
        let names = vec!["C:\\a.c".to_string()];
        let (bytes, offsets) = names_stream(&names);
        assert_eq!(u32_at(&bytes, 0), 0xEFFE_EFFE, "the signature opens the table");
        assert_eq!(u32_at(&bytes, 4), 1, "hash version 1");
        let region = 2 + names[0].len() as u32 + 1;
        assert_eq!(u32_at(&bytes, 8), region, "two empty strings, then the name");
        assert_eq!(&bytes[12..14], &[0, 0], "the two empty strings come first");
        assert_eq!(&bytes[14..14 + names[0].len() + 1], b"C:\\a.c\0", "the name sits at offset 2");
        let hash = 12 + region as usize;
        assert_eq!(u32_at(&bytes, hash), 4, "the bucket array rounds up to four");
        assert_eq!(u32_at(&bytes, hash + 4), 1, "the empty string at offset 1 is registered");
        assert_eq!(u32_at(&bytes, hash + 8), 2, "then the name's offset");
        assert_eq!(u32_at(&bytes, bytes.len() - 4), 2, "the name count closes the table");
        assert_eq!(offsets[names[0].as_str()], 2, "the map says where the name is");
        // An object's own table puts that same name at 1, and the module's
        // checksum entry has to be moved to the shared table's place.
        assert_eq!(
            local_name_map(&names, &offsets).get(&1),
            Some(&2),
            "the object's offset 1 means offset 2 in /names"
        );
    }

    #[test]
    fn a_copied_checksum_table_names_the_shared_strings() {
        // An object's `0xf4` entry names its own table at offset 0; the PDB's
        // module has to point at `/names`, where the same text sits at 2.
        let mut body = Vec::new();
        put32(&mut body, CV_SECTION_COUNTED_TABLE);
        put32(&mut body, 4 + 1 + 16);
        put32(&mut body, 0); // the object's own offset
        body.push(1); // MD5
        body.extend_from_slice(&[7u8; 16]);
        let map = HashMap::from([(0u32, 2u32)]);
        rewrite_name_offsets(&mut body, &map);
        assert_eq!(u32_at(&body, 8), 2, "the offset moved to /names");
        assert_eq!(&body[13..29], &[7u8; 16], "the checksum itself is untouched");
    }

    #[test]
    fn the_names_of_a_source_table_follow_each_other() {
        let names = vec!["a.c".to_string(), "b.c".to_string()];
        assert_eq!(
            file_name_offsets(&names),
            vec![1u32, 5],
            "the table opens with an empty string, then NUL-terminated names"
        );
        let global = HashMap::from([("b.c".to_string(), 7u32)]);
        let map = local_name_map(&names, &global);
        assert_eq!(map.get(&5), Some(&7), "the second name moved");
        assert_eq!(map.get(&1), None, "a name /names does not hold stays as it is");
    }

    #[test]
    fn the_linker_module_names_every_image_section_and_its_group() {
        // Two image sections, 40 bytes each. The pairs have to carry the
        // section number, the alignment as a power of two, the section's RVA,
        // its size, its COFF characteristics and its name (段階4-B-xxxv).
        let mut headers = vec![0u8; 80];
        headers[0..5].copy_from_slice(b".text");
        headers[8..12].copy_from_slice(&0x2fu32.to_le_bytes());
        headers[12..16].copy_from_slice(&0x1000u32.to_le_bytes());
        headers[36..40].copy_from_slice(&0x6000_0020u32.to_le_bytes());
        headers[40..46].copy_from_slice(b".rdata");
        headers[48..52].copy_from_slice(&0x84u32.to_le_bytes());
        headers[52..56].copy_from_slice(&0x2000u32.to_le_bytes());
        headers[76..80].copy_from_slice(&0x4000_0040u32.to_le_bytes());
        let out = section_records(&headers, &[]);
        let first = u16::from_le_bytes([out[0], out[1]]) as usize;
        assert_eq!(u16::from_le_bytes([out[2], out[3]]), 0x1136, "S_SECTION comes first");
        assert_eq!(u16::from_le_bytes([out[4], out[5]]), 1, "the section number");
        assert_eq!(out[6], 12, "the alignment is a power of two, taken from the RVAs");
        assert_eq!(
            u32::from_le_bytes([out[8], out[9], out[10], out[11]]),
            0x1000,
            "the RVA follows the single reserved byte"
        );
        assert_eq!(u32::from_le_bytes([out[12], out[13], out[14], out[15]]), 0x2f, "the size");
        assert_eq!(
            u32::from_le_bytes([out[16], out[17], out[18], out[19]]),
            0x6000_0020,
            "the COFF characteristics"
        );
        assert_eq!(&out[20..25], b".text", "the name closes the record");
        assert_eq!(first % 4, 2, "the length keeps the record on a four-byte form");

        // The group that fills it, named the same way.
        let second = 2 + first;
        assert_eq!(
            u16::from_le_bytes([out[second + 2], out[second + 3]]),
            0x1137,
            "S_COFFGROUP follows"
        );
        assert_eq!(
            u32::from_le_bytes([
                out[second + 4],
                out[second + 5],
                out[second + 6],
                out[second + 7]
            ]),
            0x2f,
            "the group's size"
        );
        assert_eq!(
            u32::from_le_bytes([
                out[second + 8],
                out[second + 9],
                out[second + 10],
                out[second + 11]
            ]),
            0x6000_0020,
            "the group's characteristics"
        );
        assert_eq!(
            u16::from_le_bytes([out[second + 16], out[second + 17]]),
            1,
            "the section it sits in"
        );
        assert_eq!(&out[second + 18..second + 24], b".text\0", "the group is named");

        // And the same pair for the second section.
        let third = second + 2 + u16::from_le_bytes([out[second], out[second + 1]]) as usize;
        assert_eq!(
            u16::from_le_bytes([out[third + 2], out[third + 3]]),
            0x1136,
            "the next pair opens"
        );
        assert_eq!(
            u16::from_le_bytes([out[third + 4], out[third + 5]]),
            2,
            "the second section number"
        );
        assert_eq!(
            u32::from_le_bytes([
                out[third + 12],
                out[third + 13],
                out[third + 14],
                out[third + 15]
            ]),
            0x84,
            "the second section's size"
        );
    }

    #[test]
    fn only_the_frame_pointer_def_range_takes_the_section_placement() {
        // The five kinds counted in a rustc module stream, in the order
        // `llvm-pdbutil dump --symbols` names them (段階4-B-DEFRANGE). Only the
        // frame-pointer form has been measured to hold a section address; the
        // others name places relative to the procedure and keep the old rule.
        assert!(defrange_needs_placement(0x1142), "S_DEFRANGE_FRAMEPOINTER_REL");
        for kind in [0x1141u16, 0x1143, 0x1144, 0x1145] {
            assert!(!defrange_needs_placement(kind), "{kind:#06x} stays as measured");
        }
        assert!(!defrange_needs_placement(0x1146), "0x1146 is S_LPROC32_ID");
        assert!(!defrange_needs_placement(0x1110), "S_GPROC32 names its own body");
    }

    #[test]
    fn a_structure_record_goes_to_the_type_stream_and_an_id_record_to_the_index_one() {
        // CodeView numbers the id records from 0x1600, and those are what the
        // IPI stream holds; class, structure and union records are 0x1505 and
        // belong with the pointer and procedure records. `lld-link`'s TPI holds
        // four `LF_STRUCTURE` records for the tags fixture, where a threshold
        // of 0x1500 had been sending ours to the IPI (段階4-B-TPIROUTING).
        assert!(!is_id_type(0x1505), "LF_STRUCTURE is a type record");
        assert!(!is_id_type(0x1002), "LF_POINTER is a type record");
        assert!(!is_id_type(0x150a), "LF_PROCEDURE is a type record");
        assert!(is_id_type(0x1601), "LF_FUNC_ID is an id record");
        assert!(is_id_type(0x1605), "LF_STRING_ID is an id record");
        assert!(is_id_type(0x1607), "LF_UDT_MOD_SRC_LINE is an id record");

        let mut body = vec![0u8; 18];
        body[0] = 2; // field count.
        body[2] = 0x00; // no forward reference here.
        body[4..8].copy_from_slice(&0x1005u32.to_le_bytes()); // the field list.
        body[16] = 16; // size in bytes.
        body.extend_from_slice(b"Rect");
        let mut structure = Vec::new();
        push_record(&mut structure, 0x1505, &body);
        let mut func_id = Vec::new();
        push_record(&mut func_id, 0x1601, &[0u8; 8]);

        let records: Vec<Vec<&[u8]>> = vec![vec![structure.as_slice(), func_id.as_slice()]];
        let merged = merge_types(&records);
        assert!(
            merged.tpi.windows(4).any(|word| word == [0x1a, 0x00, 0x05, 0x15]),
            "the structure record belongs to the TPI body: {merged:?}"
        );
        assert!(
            merged.ipi.windows(4).any(|word| word == [0x0a, 0x00, 0x01, 0x16]),
            "the id record belongs to the IPI body"
        );
        assert_eq!(merged.tpi_end - 0x1000, 1, "one type record");
        assert_eq!(merged.ipi_end - 0x1000, 1, "one id record");
    }

    #[test]
    fn the_type_hash_stream_lists_each_hash_then_the_offset_pairs() {
        // One hash per record, reduced to a bucket, then the offset table: the
        // first record always has an entry, and nothing here crosses 8 KiB.
        let mut body = Vec::new();
        push_record(&mut body, 0x1009, &[1, 2, 3]);
        push_record(&mut body, 0x1102, &[4, 5]);
        let (bytes, values, pairs) = type_hash_index(&body);
        assert_eq!(values, 8, "one hash per record");
        assert_eq!(pairs, 1, "the table opens with the first record");
        assert_eq!(bytes.len(), 16, "two hashes and one pair");
        assert!(u32_at(&bytes, 0) < 0x0003_FFFF, "the value is a bucket number");
        assert!(u32_at(&bytes, 4) < 0x0003_FFFF, "and so is the next");
        assert_ne!(u32_at(&bytes, 0), u32_at(&bytes, 4), "different records, different hashes");
        assert_eq!(u32_at(&bytes, 8), 0x1000, "the first type index");
        assert_eq!(u32_at(&bytes, 12), 0, "at the start of the record run");
        assert_eq!(type_hash_index(&[]).0, Vec::new(), "an empty type stream has no hash stream");
    }

    #[test]
    fn the_type_header_points_at_its_hash_stream() {
        let mut stream = type_stream(&[], 0);
        assert_eq!(u16::from_le_bytes([stream[20], stream[21]]), u16::MAX, "absent at first");
        set_type_hash(&mut stream, 9, 8, 1);
        assert_eq!(u16::from_le_bytes([stream[20], stream[21]]), 9, "HashStreamIndex");
        assert_eq!(u32_at(&stream, 32), 0, "the values start at the front");
        assert_eq!(u32_at(&stream, 36), 8, "one per record");
        assert_eq!(u32_at(&stream, 40), 8, "the offsets follow");
        assert_eq!(u32_at(&stream, 44), 8, "one pair of words");
        assert_eq!(u32_at(&stream, 48), 8, "the adjustments share that place");
        assert_eq!(u32_at(&stream, 52), 0, "and there are none");
    }

    #[test]
    fn the_contribution_checksum_is_the_one_lld_uses() {
        // `JamCRC` is CRC-32 reflected with an initial value of zero and no
        // final inversion: the check string gives 0x2DFD2D88, where the zlib
        // form (inverted in and out) would say 0xCBF43926.
        assert_eq!(jam_crc(b""), 0, "an empty run has no checksum");
        assert_eq!(jam_crc(b"123456789"), 0x2DFD_2D88, "the jam check value");
        assert_eq!(jam_crc(&[0u8; 4]), 0, "zeros leave it at zero");
    }

    #[test]
    fn the_type_records_of_an_object_are_read_back_to_back() {
        // The version word, then records with no offset table between (measured
        // on a clang object). A record that would run past the section is an
        // error rather than a short read.
        let mut bytes = vec![4, 0, 0, 0];
        bytes.extend_from_slice(&[6, 0, 0x01, 0x12, 0, 0, 0, 0]); // LF_ARGLIST, extent 8
        bytes.extend_from_slice(&[0x0e, 0, 0x08, 0x10]); // LF_PROCEDURE, extent 16
        bytes.resize(bytes.len() + 12, 0);
        let records = type_records(&bytes).expect("the records parse");
        assert_eq!(records.len(), 2);
        assert_eq!(u16::from_le_bytes([records[0][2], records[0][3]]), 0x1201);
        assert_eq!(u16::from_le_bytes([records[1][2], records[1][3]]), 0x1008);
        assert!(is_id_type(0x1601) && is_id_type(0x1603) && !is_id_type(0x1008));
        bytes.truncate(bytes.len() - 6);
        assert!(type_records(&bytes).is_err(), "a record reaching past the end is refused");
    }

    #[test]
    fn merged_types_share_identical_records_and_number_from_their_own_base() {
        let arglist = [6u8, 0, 0x01, 0x12, 0, 0, 0, 0];
        let func_id = [6u8, 0, 0x01, 0x16, 0, 0, 0, 0];
        let one = vec![&arglist[..], &func_id[..]];
        let types = merge_types(&[one.clone(), one]);
        // Both inputs cite the same two records, and the streams hold each once.
        assert_eq!(types.tpi_end, 0x1001, "one TPI record");
        assert_eq!(types.ipi_end, 0x1001, "one IPI record");
        assert_eq!(types.maps[0], vec![(false, 0x1000), (true, 0x1000)]);
        assert_eq!(types.maps[1], types.maps[0], "the second input reuses them");
    }

    #[test]
    fn type_indices_in_copied_records_follow_the_map() {
        // A procedure record names its type 28 bytes in, and the object's index
        // has to become the merged one.
        let mut column = vec![0u8; 40];
        column[0..2].copy_from_slice(&34u16.to_le_bytes());
        column[2..4].copy_from_slice(&0x1110u16.to_le_bytes());
        column[28..32].copy_from_slice(&0x1001u32.to_le_bytes());
        let map = [(true, 0x1001), (false, 0x1002), (true, 0x1003)];
        remap_type_indices(&mut column, &map);
        // The object's index 0x1001 is the second record, which landed in the
        // type stream as 0x1002.
        assert_eq!(u32_at(&column, 28), 0x1002, "the map rewrites the cited index");
        // A record whose stream does not match the field is left alone: an id
        // index does not belong in a field that cites the type stream.
        column[28..32].copy_from_slice(&0x1000u32.to_le_bytes());
        remap_type_indices(&mut column, &map);
        assert_eq!(u32_at(&column, 28), 0x1000, "the wrong stream is not patched");
        // An index below the base is a primitive type and stays as written.
        column[28..32].copy_from_slice(&0x0074u32.to_le_bytes());
        remap_type_indices(&mut column, &map);
        assert_eq!(u32_at(&column, 28), 0x0074);
    }

    #[test]
    fn the_citations_inside_type_records_are_rewritten() {
        // LF_PROCEDURE: return type 6 bytes in, argument list 12 bytes in. The
        // return type is a primitive and stays; the list is an object index and
        // follows the map.
        let mut proc = [0x0eu8, 0, 0x08, 0x10, 0x04, 0, 0x74, 0, 0, 0, 0x01, 0, 0x00, 0x10, 0, 0];
        rewrite_type_record(&mut proc, &[(false, 0x1003)]);
        assert_eq!(u32_at(&proc, 6), 0x74, "a primitive return type is left alone");
        assert_eq!(u32_at(&proc, 12), 0x1003, "the argument list follows the map");
        // LF_BUILDINFO counts its entries at 4 and lists them from 6.
        let mut build = vec![
            0x12u8, 0, 0x03, 0x16, 0x02, 0x00, 0x00, 0x10, 0x00, 0x00, 0x01, 0x10, 0x00, 0x00, 0,
            0, 0, 0, 0, 0,
        ];
        rewrite_type_record(&mut build, &[(true, 0x1001), (true, 0x1002), (true, 0x1003)]);
        assert_eq!(u32_at(&build, 6), 0x1001);
        assert_eq!(u32_at(&build, 10), 0x1002);
    }

    #[test]
    fn the_type_streams_declare_the_bucket_count_that_lld_uses() {
        let stream = type_stream(&[], 0);
        // Not zero: a reader sizes its tables from this word, and a zero made
        // `llvm-pdbutil dump --symbols` crash.
        assert_eq!(u32_at(&stream, 28), 0x0003_FFFF, "NumHashBuckets");
        assert_eq!(u32_at(&stream, 16), 0, "an empty stream holds no records");
        assert_eq!(u32_at(&stream, 8), u32_at(&stream, 12), "begin must equal end");
    }

    #[test]
    fn the_module_record_names_its_object_and_holds_its_ranges() {
        let modules = sample();
        let record = mod_info_record(&modules[0], FIRST_MODULE_STREAM as u16, 0);
        // 64 fixed bytes, then the same path twice; "one.obj" is seven bytes.
        assert_eq!(record.len(), 64 + 7 + 1 + 7 + 1);
        // The record starts at its own offset 0: Section at 0x04, Size at 0x0c,
        // Characteristics at 0x10, ModuleSymStream at 0x22, SymByteSize at 0x24.
        assert_eq!(u16::from_le_bytes([record[0x04], record[0x05]]), 1, "Section");
        assert_eq!(u32_at(&record, 0x0c), 6, "Size");
        assert_eq!(u32_at(&record, 0x10), 0x6050_0020, "Characteristics");
        assert_eq!(u16::from_le_bytes([record[0x22], record[0x23]]), FIRST_MODULE_STREAM as u16);
        assert_eq!(
            u32_at(&record, 0x24) as usize,
            symbol_part(&modules[0]).len(),
            "SymByteSize does not match the stream written for it"
        );
        assert_eq!(&record[64..64 + 8], b"one.obj\0");
        // The synthetic module names no object file, which is how `lld-link`'s
        // record for it measures 76 bytes rather than our earlier 86.
        let synthetic = Module {
            name: "* Linker *",
            obj_name: "",
            has_debug_info: false,
            contributions: vec![],
            symbols: vec![],
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        };
        assert_eq!(mod_info_record(&synthetic, 0, 2).len(), 64 + 10 + 1 + 1);
        // The stream the record points at opens with the C13 signature and an
        // S_OBJNAME record, as `lld-link`'s does.
        let stream = module_stream(&modules[0], &HashMap::new());
        assert_eq!(u32_at(&stream, 0), 4);
        assert_eq!(u16::from_le_bytes([stream[6], stream[7]]), S_OBJNAME);
        assert_eq!(&stream[12..12 + 8], b"one.obj\0");
        // The length word covers the kind word too, so the record ends where it
        // says it does, and the stream closes with the global-references length.
        let len = u16::from_le_bytes([stream[4], stream[5]]) as usize;
        assert_eq!(len, 2 + 4 + 7 + 1, "the length word is not the record's extent");
        assert_eq!((2 + len) % 4, 0, "a symbol record has to end on a 4-byte boundary");
        for extra in 1..8 {
            let name = format!("{}.obj", "x".repeat(extra));
            let module = Module {
                name: &name,
                obj_name: &name,
                has_debug_info: true,
                contributions: vec![],
                symbols: vec![],
                lines: Vec::new(),
                source_file_count: 0,
                source_files: Vec::new(),
                referenced_files: Vec::new(),
            };
            let stream = module_stream(&module, &HashMap::new());
            let len = u16::from_le_bytes([stream[4], stream[5]]) as usize;
            assert_eq!((2 + len) % 4, 0, "the alignment must hold for {name}");
            assert_eq!(stream.len(), 4 + 2 + len + 4, "the stream must end after it");
        }
        let end_of_record = 4 + 2 + len;
        assert_eq!(u32_at(&stream, end_of_record), 0, "GlobalRefsSize is not the last word");
        assert_eq!(stream.len(), end_of_record + 4, "the stream does not end after it");
    }
}
