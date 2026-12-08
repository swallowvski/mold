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
use rayon::{self, prelude::*};
use std::borrow::Cow;
use std::collections::HashMap;
use xxhash_rust::xxh3;
#[derive(Default)]
pub struct FastHasher(u64);

fn pdb_workers() -> usize {
    static WORKERS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *WORKERS.get_or_init(|| {
        std::env::var("MOLD_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()).min(24))
    })
}

fn pdb_pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        rayon::ThreadPoolBuilder::new()
            .num_threads(pdb_workers())
            .build()
            .expect("create PDB rayon pool")
    })
}

impl std::hash::Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        while bytes.len() >= 8 {
            let word = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let word = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as u64;
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }
}
pub type FastBuildHasher = std::hash::BuildHasherDefault<FastHasher>;
pub type FastMap<K, V> = HashMap<K, V, FastBuildHasher>;
type FastSet<K> = std::collections::HashSet<K, FastBuildHasher>;

#[derive(Default)]
struct IdentityHasher(u64);
impl std::hash::Hasher for IdentityHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        // Rotate past the 6 shard-selection bits (`i >> 58`) so hashbrown's
        // top-7-bit H2 SIMD tag retains full entropy inside every shard.
        self.0 = i.rotate_left(6);
    }
    #[inline]
    fn write_u128(&mut self, i: u128) {
        // The low 64 bits pick the shard; use the independent high 64 bits
        // for hashbrown's bucket index and H2 SIMD tag.
        self.0 = (i >> 64) as u64;
    }
}
type IdentityBuildHasher = std::hash::BuildHasherDefault<IdentityHasher>;
type IdentityMap<K, V> = HashMap<K, V, IdentityBuildHasher>;

/// The block size of the internal file system. LLVM only handles 4096.
const BLOCK: usize = 4096;

const MAGIC: &[u8] = b"Microsoft C/C++ MSF 7.00\r\n\x1aDS\0\0\0";

/// The stream holding the old MSF directory: kept present and empty, because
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
    pub source_files: Vec<Cow<'a, str>>,
    /// The files its line tables reference, which is what the DBI's global file
    /// table names. Empty when the module has no line information (段階4-FILEMAP).
    pub referenced_files: Vec<Cow<'a, str>>,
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
    matches!(kind, 0x1601..=0x1607)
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
    pub function_types: Vec<FastMap<u32, u32>>,
    tpi_hash: Option<TypeHashIndex>,
    ipi_hash: Option<TypeHashIndex>,
}

pub fn merge_types(records: &[Vec<&[u8]>]) -> TypeStreams {
    // Nothing is held back: every record of every input is a candidate.
    let keep: Vec<Vec<bool>> = records.iter().map(|input| vec![true; input.len()]).collect();
    merge_types_pruned_flags(records, &keep)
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
    let flags: Vec<Vec<bool>> = records
        .iter()
        .enumerate()
        .map(|(i, input)| {
            (0..input.len())
                .map(|position| keep.get(i).is_some_and(|set| set.contains(&position)))
                .collect()
        })
        .collect();
    merge_types_pruned_flags(records, &flags)
}

/// Extracts the raw 8-byte global type hashes from a `.debug$H` section if the
/// header is valid (magic `0x0133C9C5`, version `0`, non-zero algorithm) and
/// the payload holds exactly `record_count` 8-byte hashes.
pub fn parse_ghashes(bytes: &[u8], record_count: usize) -> Option<&[u8]> {
    if bytes.len() < 8 {
        return None;
    }
    let magic = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let version = u16::from_le_bytes([bytes[4], bytes[5]]);
    let alg = u16::from_le_bytes([bytes[6], bytes[7]]);
    if magic != 0x0133_C9C5 || version != 0 || alg == 0 {
        return None;
    }
    let payload = &bytes[8..];
    if payload.len() != record_count.checked_mul(8)? {
        return None;
    }
    Some(payload)
}

/// Maps input GHASHes to their canonical indices in a cached type merge.
#[derive(Default, Debug)]
pub struct TypeGhashIndex {
    tpi: FastMap<u64, u32>,
    ipi: FastMap<u64, u32>,
}

/// Build the index from the kept records of a completed GHASH merge.
/// Cache users can build it lazily without adding work to one-shot merges.
pub fn build_type_ghash_index(
    records: &[Vec<&[u8]>],
    ghashes: &[Option<&[u8]>],
    keep: &[Vec<bool>],
    maps: &[Vec<(bool, u32)>],
) -> TypeGhashIndex {
    let mut index = TypeGhashIndex::default();
    for (oi, input) in records.iter().enumerate() {
        let (Some(Some(bytes)), Some(flags), Some(row)) =
            (ghashes.get(oi), keep.get(oi), maps.get(oi))
        else {
            continue;
        };
        let (hashes, _) = bytes.as_chunks::<8>();
        for ((&flag, &(is_ipi, merged_ti)), &hash) in
            flags.iter().zip(row).zip(hashes).take(input.len())
        {
            if !flag || merged_ti == 0 {
                continue;
            }
            let stream = if is_ipi { &mut index.ipi } else { &mut index.tpi };
            stream.entry(u64::from_le_bytes(hash)).or_insert(merged_ti);
        }
    }
    index
}

/// Remap one input against cached type streams and collect its local function types.
/// Returns `None` for malformed input or a kept hash missing from its stream.
#[allow(clippy::type_complexity, reason = "returns the map and function types for one input")]
pub fn remap_input_ghashes(
    index: &TypeGhashIndex,
    records: &[&[u8]],
    ghashes: &[u8],
    keep: &[bool],
) -> Option<(Vec<(bool, u32)>, FastMap<u32, u32>)> {
    if ghashes.len() != records.len().checked_mul(8)? {
        return None;
    }
    let (hashes, _) = ghashes.as_chunks::<8>();
    let mut row = vec![(false, 0); records.len()];
    let mut function_types = FastMap::default();
    for (pos, (&record, &flag)) in records.iter().zip(keep).enumerate() {
        if !flag {
            continue;
        }
        if record.len() < 4 {
            return None;
        }
        let kind = u16::from_le_bytes([record[2], record[3]]);
        remember_function_type(&mut function_types, kind, pos, record);
        let is_ipi = is_id_type(kind);
        let stream = if is_ipi { &index.ipi } else { &index.tpi };
        let &merged_ti = stream.get(&u64::from_le_bytes(hashes[pos]))?;
        row[pos] = (is_ipi, merged_ti);
    }
    Some((row, function_types))
}

const GHASH_SHARDS: usize = 64;
const GHASH_SHARD_SHIFT: u32 = 26;
const GHASH_LOCAL_MASK: u32 = (1 << GHASH_SHARD_SHIFT) - 1;

#[derive(Clone, Copy)]
struct GhashItem {
    oi_ipi: u32,
    pos: u32,
    ghash: u64,
}
const _: () = assert!(std::mem::size_of::<GhashItem>() == 16);

type GhashBuckets = [Vec<GhashItem>; GHASH_SHARDS];
type TypeShards = Vec<Vec<(u32, u32)>>;
type TypeShardsIndex = Vec<Vec<u32>>;
type UniqueType = (u32, u32, usize);
type TypeHashIndex = (Vec<u8>, usize, usize);

fn remember_function_type(ft: &mut FastMap<u32, u32>, kind: u16, pos: usize, record: &[u8]) {
    if matches!(kind, 0x1601 | 0x1602)
        && let Some(ty) = record.get(8..12)
    {
        ft.insert(0x1000 + pos as u32, u32::from_le_bytes(ty.try_into().unwrap()));
    }
}

#[derive(Clone, Copy)]
struct GhashItem128 {
    oi_ipi: u32,
    pos: u32,
    hash: u128,
}

type GhashBuckets128 = [Vec<GhashItem128>; GHASH_SHARDS];

/// Computes deterministic graph-aware 128-bit structural hashes for every kept
/// type record of an object that lacks `.debug$H`, substituting each referenced
/// local TypeIndex with the referenced record's canonical 128-bit hash.
fn compute_object_type_hashes(oi: usize, records: &[&[u8]], keep: &[bool]) -> Vec<u128> {
    let n = records.len();
    let mut hashes = vec![0u128; n];
    // 0 = unvisited, 1 = in progress (cycle guard), 2 = computed.
    let mut state = vec![0u8; n];
    let mut stack: Vec<(usize, bool)> = Vec::new();
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    for pos in 0..n {
        if !keep.get(pos).copied().unwrap_or(false) || state[pos] == 2 {
            continue;
        }
        if let Some(h) = hash_type_record_if_ready(records[pos], &hashes, &state, &mut buf) {
            hashes[pos] = h;
            state[pos] = 2;
            continue;
        }
        // Rare path: out-of-order reference or kept record citing an uncomputed record.
        stack.clear();
        stack.push((pos, false));
        while let Some((cur, expanded)) = stack.pop() {
            if state[cur] == 2 {
                continue;
            }
            if expanded {
                hashes[cur] =
                    hash_type_record_force(oi, records[cur], cur, &hashes, &state, &mut buf);
                state[cur] = 2;
                continue;
            }
            if state[cur] == 1 {
                continue;
            }
            state[cur] = 1;
            stack.push((cur, true));
            let rec = records[cur];
            visit_type_refs(rec, |at, _want_ipi| {
                if at + 4 > rec.len() {
                    return;
                }
                let cited = u32::from_le_bytes([rec[at], rec[at + 1], rec[at + 2], rec[at + 3]]);
                if cited >= 0x1000 {
                    let target = cited as usize - 0x1000;
                    if target < n && state[target] == 0 {
                        stack.push((target, false));
                    }
                }
            });
        }
    }
    hashes
}

#[inline]
fn hash_type_record_if_ready(
    record: &[u8],
    hashes: &[u128],
    state: &[u8],
    buf: &mut Vec<u8>,
) -> Option<u128> {
    buf.clear();
    let mut cursor = 0usize;
    let mut missing = false;
    visit_type_refs(record, |at, _want_ipi| {
        if missing || at + 4 > record.len() || at < cursor {
            return;
        }
        let cited =
            u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]]);
        if cited < 0x1000 {
            return;
        }
        let target = cited as usize - 0x1000;
        if target >= hashes.len() {
            return;
        }
        if state[target] != 2 {
            missing = true;
            return;
        }
        buf.extend_from_slice(&record[cursor..at]);
        buf.extend_from_slice(&hashes[target].to_le_bytes());
        cursor = at + 4;
    });
    if missing {
        return None;
    }
    if cursor == 0 {
        return Some(xxh3::xxh3_128(record));
    }
    buf.extend_from_slice(&record[cursor..]);
    Some(xxh3::xxh3_128(buf))
}

fn hash_type_record_force(
    oi: usize,
    record: &[u8],
    cur: usize,
    hashes: &[u128],
    state: &[u8],
    buf: &mut Vec<u8>,
) -> u128 {
    buf.clear();
    let mut cursor = 0usize;
    visit_type_refs(record, |at, _want_ipi| {
        if at + 4 > record.len() || at < cursor {
            return;
        }
        let cited =
            u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]]);
        if cited < 0x1000 {
            return;
        }
        let target = cited as usize - 0x1000;
        if target >= hashes.len() {
            return;
        }
        buf.extend_from_slice(&record[cursor..at]);
        if state[target] == 2 {
            buf.extend_from_slice(&hashes[target].to_le_bytes());
        } else {
            // Cyclic or unresolved edge: mix object identity and local indices
            // so cyclic graphs never merge across distinct objects.
            buf.extend_from_slice(&[0xff, 0xfe, 0xfd, 0xfc]);
            buf.extend_from_slice(&(oi as u32).to_le_bytes());
            buf.extend_from_slice(&(cur as u32).to_le_bytes());
            buf.extend_from_slice(&cited.to_le_bytes());
        }
        cursor = at + 4;
    });
    if cursor == 0 {
        return xxh3::xxh3_128(record);
    }
    buf.extend_from_slice(&record[cursor..]);
    xxh3::xxh3_128(buf)
}

fn dedup_type_shards_128(
    chunks: &[GhashBuckets128],
    maps: &mut [Vec<(bool, u32)>],
    parallel: bool,
) -> (TypeShards, TypeShards) {
    let map_ptrs: Vec<usize> = maps.iter_mut().map(|row| row.as_mut_ptr() as usize).collect();
    let shard = |s: usize| {
        let total: usize = chunks.iter().map(|c| c[s].len()).sum();
        if total == 0 {
            return (Vec::new(), Vec::new());
        }
        let est = (total / 4).max(64);
        let mut seen_tpi: IdentityMap<u128, u32> =
            IdentityMap::with_capacity_and_hasher(est, IdentityBuildHasher::default());
        let mut seen_ipi: IdentityMap<u128, u32> =
            IdentityMap::with_capacity_and_hasher(est / 4, IdentityBuildHasher::default());
        let mut tpi = Vec::new();
        let mut ipi = Vec::new();
        for chunk in chunks {
            for &item in &chunk[s] {
                let is_ipi = item.oi_ipi >> 31 != 0;
                let oi = item.oi_ipi & 0x7fff_ffff;
                let (seen, unique) =
                    if is_ipi { (&mut seen_ipi, &mut ipi) } else { (&mut seen_tpi, &mut tpi) };
                let local_id = *seen.entry(item.hash).or_insert_with(|| {
                    let id = unique.len();
                    assert!(id < (1 << GHASH_SHARD_SHIFT));
                    unique.push((oi, item.pos));
                    id as u32
                });
                let tagged = ((s as u32) << GHASH_SHARD_SHIFT) | local_id;
                // SAFETY: Each kept (oi, pos) occurs in exactly one bucket.
                unsafe {
                    (map_ptrs[oi as usize] as *mut (bool, u32))
                        .add(item.pos as usize)
                        .write((is_ipi, tagged));
                }
            }
        }
        (tpi, ipi)
    };
    if parallel {
        let out = crate::parallel::par_inputs(GHASH_SHARDS, shard);
        out.into_iter().unzip()
    } else {
        (0..GHASH_SHARDS).map(shard).unzip()
    }
}

fn dedup_type_shards<K: Eq + std::hash::Hash>(
    chunks: &[GhashBuckets],
    maps: &mut [Vec<(bool, u32)>],
    parallel: bool,
    key: impl Fn(u64, usize, usize) -> K + Sync,
) -> (TypeShards, TypeShards) {
    let map_ptrs: Vec<usize> = maps.iter_mut().map(|row| row.as_mut_ptr() as usize).collect();
    let shard = |s: usize| {
        let total: usize = chunks.iter().map(|c| c[s].len()).sum();
        if total == 0 {
            return (Vec::new(), Vec::new());
        }
        let est = (total / 8).max(64);
        let mut seen_tpi =
            IdentityMap::with_capacity_and_hasher(est, IdentityBuildHasher::default());
        let mut seen_ipi =
            IdentityMap::with_capacity_and_hasher(est / 4, IdentityBuildHasher::default());
        let mut tpi = Vec::new();
        let mut ipi = Vec::new();
        for chunk in chunks {
            for &item in &chunk[s] {
                let is_ipi = item.oi_ipi >> 31 != 0;
                let oi = item.oi_ipi & 0x7fff_ffff;
                let (seen, unique) =
                    if is_ipi { (&mut seen_ipi, &mut ipi) } else { (&mut seen_tpi, &mut tpi) };
                let local_id = *seen
                    .entry(key(item.ghash, oi as usize, item.pos as usize))
                    .or_insert_with(|| {
                        let id = unique.len();
                        assert!(id < (1 << GHASH_SHARD_SHIFT));
                        unique.push((oi, item.pos));
                        id as u32
                    });
                let tagged = ((s as u32) << GHASH_SHARD_SHIFT) | local_id;
                // SAFETY: Each kept (oi, pos) occurs in exactly one bucket.
                unsafe {
                    (map_ptrs[oi as usize] as *mut (bool, u32))
                        .add(item.pos as usize)
                        .write((is_ipi, tagged));
                }
            }
        }
        (tpi, ipi)
    };
    if parallel {
        let out = crate::parallel::par_inputs(GHASH_SHARDS, shard);
        out.into_iter().unzip()
    } else {
        (0..GHASH_SHARDS).map(shard).unzip()
    }
}

fn merge_type_shards(
    shards: &TypeShards,
    records: &[Vec<&[u8]>],
    workers: usize,
) -> (Vec<UniqueType>, TypeShardsIndex, usize) {
    let total: usize = shards.iter().map(Vec::len).sum();
    let mut to_global: TypeShardsIndex = shards.iter().map(|shard| vec![0; shard.len()]).collect();
    if total == 0 {
        return (Vec::new(), to_global, 0);
    }

    #[derive(Clone, Copy, Default)]
    struct Entry {
        oi: u32,
        pos: u32,
        tag: u32,
        offset: usize,
    }

    let num_inputs = records.len();
    let partitions = if total >= 1024 { workers.min(num_inputs).max(1) } else { 1 };
    let bucket_objects = |c: usize| {
        let lo = c * num_inputs / partitions;
        let hi = (c + 1) * num_inputs / partitions;
        let ranges: [std::ops::Range<usize>; GHASH_SHARDS] = std::array::from_fn(|s| {
            let shard = &shards[s];
            let start = shard.partition_point(|&(oi, _)| (oi as usize) < lo);
            let end = start + shard[start..].partition_point(|&(oi, _)| (oi as usize) < hi);
            start..end
        });

        let mut offsets = vec![0; hi - lo + 1];
        for (shard, range) in shards.iter().zip(&ranges) {
            for &(oi, _) in &shard[range.clone()] {
                offsets[oi as usize - lo + 1] += 1;
            }
        }
        for i in 1..offsets.len() {
            offsets[i] += offsets[i - 1];
        }
        let mut cursors = offsets[..offsets.len() - 1].to_vec();
        let mut entries = vec![Entry::default(); offsets[hi - lo]];
        for (s, (shard, range)) in shards.iter().zip(&ranges).enumerate() {
            for (local, &(oi, pos)) in shard[range.clone()].iter().enumerate() {
                let cursor = &mut cursors[oi as usize - lo];
                let tag = ((s as u32) << GHASH_SHARD_SHIFT) | (range.start + local) as u32;
                entries[*cursor] = Entry { oi, pos, tag, offset: 0 };
                *cursor += 1;
            }
        }

        let mut bytes = 0;
        for (input, bounds) in records[lo..hi].iter().zip(offsets.windows(2)) {
            let row = &mut entries[bounds[0]..bounds[1]];
            row.sort_unstable_by_key(|entry| entry.pos);
            for entry in row {
                entry.offset = bytes;
                bytes += input[entry.pos as usize].len();
            }
        }
        (ranges, entries, bytes)
    };
    let chunks: Vec<_> = if partitions > 1 {
        crate::parallel::par_inputs(partitions, bucket_objects)
    } else {
        vec![bucket_objects(0)]
    };

    struct WriteChunk<'a> {
        entries: Vec<Entry>,
        dest: &'a mut [std::mem::MaybeUninit<UniqueType>],
        shard_windows: [(usize, &'a mut [u32]); GHASH_SHARDS],
        global_base: usize,
        byte_base: usize,
    }
    // Give each partition its own output range and contiguous local IDs from
    // each shard, in the same order as the input partitions.
    let mut unique = Vec::with_capacity(total);
    let mut output = &mut unique.spare_capacity_mut()[..total];
    let mut remaining: Vec<_> = to_global.iter_mut().map(Vec::as_mut_slice).collect();
    let mut global_base = 0;
    let mut byte_base = 0;
    let mut jobs = Vec::with_capacity(partitions);
    for (ranges, entries, bytes) in chunks {
        let count = entries.len();
        let dest = output.split_off_mut(..count).unwrap();
        let shard_windows = std::array::from_fn(|s| {
            let range = &ranges[s];
            (range.start, remaining[s].split_off_mut(..range.len()).unwrap())
        });
        jobs.push(WriteChunk { entries, dest, shard_windows, global_base, byte_base });
        global_base += count;
        byte_base += bytes;
    }
    let write_chunk = |mut job: WriteChunk<'_>| {
        for (i, (entry, dst)) in job.entries.into_iter().zip(job.dest).enumerate() {
            let s = (entry.tag >> GHASH_SHARD_SHIFT) as usize;
            let local = (entry.tag & GHASH_LOCAL_MASK) as usize;
            let (start, indices) = &mut job.shard_windows[s];
            indices[local - *start] = 0x1000 + (job.global_base + i) as u32;
            dst.write((entry.oi, entry.pos, job.byte_base + entry.offset));
        }
    };
    if partitions > 1 {
        let jobs_cell: Vec<std::cell::UnsafeCell<Option<WriteChunk<'_>>>> =
            jobs.into_iter().map(|j| std::cell::UnsafeCell::new(Some(j))).collect();
        let jobs_ptr = jobs_cell.as_ptr() as usize;
        crate::parallel::parallel_for_range(partitions, 1, |lo, hi| {
            for i in lo..hi {
                // SAFETY: Each index `i` is claimed by exactly one worker.
                let job = unsafe {
                    (*(*(jobs_ptr as *const std::cell::UnsafeCell<Option<WriteChunk<'_>>>).add(i))
                        .get())
                    .take()
                    .unwrap()
                };
                write_chunk(job);
            }
        });
    } else {
        jobs.into_iter().for_each(write_chunk);
    }
    // SAFETY: The chunks initialize every slot in the partitioned spare capacity.
    unsafe { unique.set_len(total) };
    (unique, to_global, byte_base)
}

fn materialize_stream(
    unique: &[UniqueType],
    total_bytes: usize,
    records: &[Vec<&[u8]>],
    maps: &[Vec<(bool, u32)>],
    workers: usize,
) -> (Vec<u8>, Option<TypeHashIndex>) {
    if unique.is_empty() {
        return (Vec::new(), None);
    }
    // Contiguous record extents are aligned if every start and the stream end are.
    let all_aligned_4 =
        total_bytes.is_multiple_of(4) && unique.iter().all(|&(_, _, off)| off.is_multiple_of(4));
    let values = unique.len() * 4;
    let mut pairs = Vec::new();
    if all_aligned_4 {
        for (i, &(oi, pos, off)) in unique.iter().enumerate() {
            let end = unique.get(i + 1).map_or(total_bytes, |entry| entry.2);
            // The length field can exclude up to three bytes of alignment padding.
            if i == 0
                || (end / 8192 > off / 8192 && {
                    let rec = records[oi as usize][pos as usize];
                    let len = 2 + usize::from(u16::from_le_bytes([rec[0], rec[1]]));
                    (off + len) / 8192 > off / 8192
                })
            {
                pairs.push((0x1000 + i as u32, off as u32));
            }
        }
    }
    let mut hash = if all_aligned_4 { vec![0; values + pairs.len() * 8] } else { Vec::new() };
    let mut buf = Vec::<u8>::with_capacity(total_bytes);
    let mut output = &mut buf.spare_capacity_mut()[..total_bytes];
    let mut hashes = &mut hash[..if all_aligned_4 { values } else { 0 }];
    let chunk_size = if workers > 1 && unique.len() >= 1024 {
        (unique.len() / workers.saturating_mul(4)).clamp(128, 2048)
    } else {
        unique.len()
    };
    struct CopyChunk<'a> {
        unique: &'a [UniqueType],
        bytes: &'a mut [std::mem::MaybeUninit<u8>],
        hashes: &'a mut [u8],
    }
    let mut jobs = Vec::with_capacity(unique.len().div_ceil(chunk_size));
    for (i, chunk) in unique.chunks(chunk_size).enumerate() {
        let base = chunk[0].2;
        let end = unique.get((i + 1) * chunk_size).map_or(total_bytes, |entry| entry.2);
        let bytes = output.split_off_mut(..end - base).unwrap();
        let hash_len = if all_aligned_4 { chunk.len() * 4 } else { 0 };
        let hashes = hashes.split_off_mut(..hash_len).unwrap();
        jobs.push(CopyChunk { unique: chunk, bytes, hashes });
    }
    let copy = |job: CopyChunk<'_>| {
        let mut framed = true;
        let base = job.unique[0].2;
        let mut scratch: Vec<(usize, bool)> = Vec::new();
        for (i, &(oi, pos, off)) in job.unique.iter().enumerate() {
            let src = records[oi as usize][pos as usize];
            let start = off - base;
            let dst = job.bytes[start..start + src.len()].write_copy_of_slice(src);
            rewrite_type_record_with_scratch(dst, &maps[oi as usize], &mut scratch);
            if all_aligned_4 {
                let len = 2 + usize::from(u16::from_le_bytes([dst[0], dst[1]]));
                if len >= 4 && len.next_multiple_of(4) == dst.len() {
                    let hv = record_hash(&dst[..len]) % 0x0003_FFFF;
                    job.hashes[i * 4..i * 4 + 4].copy_from_slice(&hv.to_le_bytes());
                } else {
                    framed = false;
                }
            }
        }
        framed
    };
    let framed = if jobs.len() > 1 {
        let job_count = jobs.len();
        let jobs_cell: Vec<std::cell::UnsafeCell<Option<CopyChunk<'_>>>> =
            jobs.into_iter().map(|j| std::cell::UnsafeCell::new(Some(j))).collect();
        let jobs_ptr = jobs_cell.as_ptr() as usize;
        let all_framed = std::sync::atomic::AtomicBool::new(true);
        crate::parallel::parallel_for_range(job_count, 1, |lo, hi| {
            for i in lo..hi {
                // SAFETY: Each index `i` is claimed by exactly one worker.
                let job = unsafe {
                    (*(*(jobs_ptr as *const std::cell::UnsafeCell<Option<CopyChunk<'_>>>).add(i))
                        .get())
                    .take()
                    .unwrap()
                };
                if !copy(job) {
                    all_framed.store(false, std::sync::atomic::Ordering::Relaxed);
                }
            }
        });
        all_framed.load(std::sync::atomic::Ordering::Relaxed)
    } else {
        copy(jobs.pop().unwrap())
    };
    // SAFETY: The record extents cover exactly the spare capacity being filled.
    unsafe { buf.set_len(total_bytes) };
    let hash = (all_aligned_4 && framed).then(|| {
        for ((index, offset), slot) in
            pairs.iter().copied().zip(hash[values..].as_chunks_mut::<8>().0)
        {
            slot[..4].copy_from_slice(&index.to_le_bytes());
            slot[4..].copy_from_slice(&offset.to_le_bytes());
        }
        (hash, values, pairs.len())
    });
    (buf, hash)
}

/// Merge records selected by dense input-local reachability flags, using
/// `.debug$H` global type hashes wherever available and byte identity for
/// objects without hashes.
pub fn merge_types_ghash(
    records: &[Vec<&[u8]>],
    ghashes: &[Option<&[u8]>],
    keep: &[Vec<bool>],
) -> TypeStreams {
    merge_types_ghash_with_workers(records, ghashes, keep, pdb_workers())
}

fn merge_types_ghash_with_workers(
    records: &[Vec<&[u8]>],
    ghashes: &[Option<&[u8]>],
    keep: &[Vec<bool>],
    workers: usize,
) -> TypeStreams {
    let num_inputs = records.len();
    assert!(num_inputs <= 1 << 31);
    let hashes_for = |oi| ghashes.get(oi).copied().flatten();
    let kept = |oi: usize| keep.get(oi).map_or(&[][..], Vec::as_slice);
    let has_any_ghash = ghashes.iter().any(Option::is_some);
    let fallback_inputs: Vec<_> = (0..num_inputs)
        .filter(|&oi| {
            hashes_for(oi).is_none() && kept(oi).iter().take(records[oi].len()).any(|&flag| flag)
        })
        .collect();
    let total_kept_fallback: usize = fallback_inputs
        .iter()
        .map(|&oi| kept(oi).iter().take(records[oi].len()).filter(|&&f| f).count())
        .sum();
    let use_parallel_fallback = workers > 1 && total_kept_fallback >= 1024;

    let allocate_row = |input: &Vec<&[u8]>| vec![(false, 0); input.len()];
    let mut maps: Vec<_> = if workers > 1 && num_inputs >= 64 {
        crate::parallel::parallel_map(records, allocate_row)
    } else {
        records.iter().map(allocate_row).collect()
    };
    let mut function_types = vec![FastMap::default(); num_inputs];

    let mut unique_tpi: Vec<UniqueType> = Vec::new();
    let mut unique_ipi: Vec<UniqueType> = Vec::new();
    let mut tpi_bytes = 0usize;
    let mut ipi_bytes = 0usize;

    // Pass 1..3 for compiler-supplied `.debug$H` inputs (when present).
    if has_any_ghash {
        let chunks = if num_inputs < 64 {
            1
        } else {
            workers.min(GHASH_SHARDS).min(num_inputs).max(1)
        };
        let chunk_size = num_inputs.div_ceil(chunks).max(1);
        let ft_ptr = function_types.as_mut_ptr() as usize;
        let bucket_ghash_chunk = |c: usize| {
            let lo = c * chunk_size;
            let hi = (lo + chunk_size).min(num_inputs);
            let mut ghash: GhashBuckets = std::array::from_fn(|_| Vec::new());
            for oi in lo..hi {
                let Some(bytes) = hashes_for(oi) else { continue };
                // SAFETY: Each chunk `c` owns disjoint `lo..hi` in `function_types`.
                let ft = unsafe { &mut *(ft_ptr as *mut FastMap<u32, u32>).add(oi) };
                let hashes = bytes.as_chunks::<8>().0;
                for (pos, (&record, &flag)) in records[oi].iter().zip(kept(oi)).enumerate() {
                    if !flag {
                        continue;
                    }
                    let kind = u16::from_le_bytes([record[2], record[3]]);
                    remember_function_type(ft, kind, pos, record);
                    let g = u64::from_le_bytes(hashes[pos]);
                    let oi_ipi = oi as u32 | (u32::from(is_id_type(kind)) << 31);
                    ghash[(g >> 58) as usize].push(GhashItem {
                        oi_ipi,
                        pos: pos as u32,
                        ghash: g,
                    });
                }
            }
            ghash
        };
        let ghash: Vec<GhashBuckets> = if workers > 1 && chunks > 1 {
            crate::parallel::par_inputs(chunks, bucket_ghash_chunk)
        } else {
            (0..chunks).map(bucket_ghash_chunk).collect()
        };
        let parallel_ghash =
            workers > 1 && ghash.iter().flat_map(|c| c.iter()).map(Vec::len).sum::<usize>() >= 1024;
        let (shard_tpi, shard_ipi) =
            dedup_type_shards(&ghash, &mut maps, parallel_ghash, |hash, _, _| hash);
        drop(ghash);

        let (u_tpi, tpi_to_global, t_bytes) = merge_type_shards(&shard_tpi, records, workers);
        let (u_ipi, ipi_to_global, i_bytes) = merge_type_shards(&shard_ipi, records, workers);
        drop((shard_tpi, shard_ipi));

        let resolve_ghash_oi = |oi: usize, row: &mut [(bool, u32)]| {
            if hashes_for(oi).is_some() {
                for (slot, &flag) in row.iter_mut().zip(kept(oi)) {
                    if flag {
                        let (is_ipi, tag) = *slot;
                        let shard = (tag >> GHASH_SHARD_SHIFT) as usize;
                        let local = (tag & GHASH_LOCAL_MASK) as usize;
                        let indices = if is_ipi { &ipi_to_global } else { &tpi_to_global };
                        *slot = (is_ipi, indices[shard][local]);
                    }
                }
            }
        };
        if workers > 1 && num_inputs >= 16 {
            let maps_ptr = maps.as_mut_ptr() as usize;
            crate::parallel::parallel_for_range(num_inputs, 8, |lo, hi| {
                for oi in lo..hi {
                    // SAFETY: Disjoint `oi` rows in `maps`.
                    let row = unsafe { &mut *(maps_ptr as *mut Vec<(bool, u32)>).add(oi) };
                    resolve_ghash_oi(oi, row);
                }
            });
        } else {
            for (oi, row) in maps.iter_mut().enumerate() {
                resolve_ghash_oi(oi, row);
            }
        }
        unique_tpi = u_tpi;
        unique_ipi = u_ipi;
        tpi_bytes = t_bytes;
        ipi_bytes = i_bytes;
    }

    // Graph-aware structural deduplication for inputs without `.debug$H`.
    // Computes canonical 128-bit hashes in parallel per object so identical
    // types with different local TypeIndices deduplicate cleanly and distinct
    // types with colliding raw local indices are never mismerged.
    if !fallback_inputs.is_empty() {
        let fb_count = fallback_inputs.len();
        let fb_chunks = if !use_parallel_fallback || fb_count < 2 {
            1
        } else {
            workers.min(GHASH_SHARDS).min(fb_count).max(1)
        };
        let fb_chunk_size = fb_count.div_ceil(fb_chunks).max(1);
        let ft_ptr = function_types.as_mut_ptr() as usize;
        // Compute graph-aware 128-bit hashes per fallback object in parallel
        // with LPT scheduling (largest objects first) to avoid tail stalls.
        let per_obj_hashes: Vec<Vec<u128>> = if use_parallel_fallback && fb_count >= 2 {
            let mut order: Vec<usize> = (0..fb_count).collect();
            order.sort_unstable_by(|&a, &b| {
                records[fallback_inputs[b]].len().cmp(&records[fallback_inputs[a]].len())
            });
            let mut out: Vec<std::mem::MaybeUninit<Vec<u128>>> = Vec::with_capacity(fb_count);
            // SAFETY: `MaybeUninit<Vec<u128>>` needs no initialization.
            unsafe {
                out.set_len(fb_count);
            }
            let out_ptr = out.as_mut_ptr() as usize;
            crate::parallel::parallel_for_range(fb_count, 1, |lo, hi| {
                for &idx in &order[lo..hi] {
                    let oi = fallback_inputs[idx];
                    let val = compute_object_type_hashes(oi, &records[oi], kept(oi));
                    // SAFETY: `order` is a permutation of `0..fb_count`, so `idx` is unique.
                    unsafe {
                        (*(out_ptr as *mut std::mem::MaybeUninit<Vec<u128>>).add(idx)).write(val);
                    }
                }
            });
            // SAFETY: Every slot `0..fb_count` was written exactly once.
            unsafe {
                let mut md = std::mem::ManuallyDrop::new(out);
                Vec::from_raw_parts(md.as_mut_ptr().cast::<Vec<u128>>(), md.len(), md.capacity())
            }
        } else {
            fallback_inputs
                .iter()
                .map(|&oi| compute_object_type_hashes(oi, &records[oi], kept(oi)))
                .collect()
        };
        if use_parallel_fallback {
            let bucket_fb_chunk = |c: usize| {
                let lo = c * fb_chunk_size;
                let hi = (lo + fb_chunk_size).min(fb_count);
                let mut buckets: GhashBuckets128 = std::array::from_fn(|_| Vec::new());
                for idx in lo..hi {
                    let oi = fallback_inputs[idx];
                    // SAFETY: Each fallback `oi` is distinct across chunks.
                    let ft = unsafe { &mut *(ft_ptr as *mut FastMap<u32, u32>).add(oi) };
                    let hashes = &per_obj_hashes[idx];
                    for (pos, (&record, &flag)) in records[oi].iter().zip(kept(oi)).enumerate() {
                        if !flag {
                            continue;
                        }
                        let kind = u16::from_le_bytes([record[2], record[3]]);
                        remember_function_type(ft, kind, pos, record);
                        let hash = hashes[pos];
                        let oi_ipi = oi as u32 | (u32::from(is_id_type(kind)) << 31);
                        let shard = ((hash as u64) >> 58) as usize;
                        buckets[shard].push(GhashItem128 { oi_ipi, pos: pos as u32, hash });
                    }
                }
                buckets
            };
            let fb_bucketed: Vec<GhashBuckets128> = if fb_chunks > 1 {
                crate::parallel::par_inputs(fb_chunks, bucket_fb_chunk)
            } else {
                vec![bucket_fb_chunk(0)]
            };
            drop(per_obj_hashes);
            let (shard_tpi, shard_ipi) = dedup_type_shards_128(&fb_bucketed, &mut maps, true);
            drop(fb_bucketed);
            let (tpi, tpi_to_global, tpi_size) = merge_type_shards(&shard_tpi, records, workers);
            let (ipi, ipi_to_global, ipi_size) = merge_type_shards(&shard_ipi, records, workers);
            drop((shard_tpi, shard_ipi));
            let tpi_base = unique_tpi.len() as u32;
            let ipi_base = unique_ipi.len() as u32;
            let maps_ptr = maps.as_mut_ptr() as usize;
            crate::parallel::parallel_for_range(fb_count, 8, |lo, hi| {
                for idx in lo..hi {
                    let oi = fallback_inputs[idx];
                    // SAFETY: Each `oi` in `fallback_inputs` is unique.
                    let row = unsafe { &mut *(maps_ptr as *mut Vec<(bool, u32)>).add(oi) };
                    for (slot, &flag) in row.iter_mut().zip(kept(oi)) {
                        if flag {
                            let (is_ipi, tag) = *slot;
                            let shard = (tag >> GHASH_SHARD_SHIFT) as usize;
                            let local = (tag & GHASH_LOCAL_MASK) as usize;
                            let (indices, base) = if is_ipi {
                                (&ipi_to_global, ipi_base)
                            } else {
                                (&tpi_to_global, tpi_base)
                            };
                            *slot = (is_ipi, indices[shard][local] + base);
                        }
                    }
                }
            });
            if unique_tpi.is_empty() {
                unique_tpi = tpi;
            } else {
                unique_tpi.extend(tpi.into_iter().map(|(oi, pos, off)| (oi, pos, off + tpi_bytes)));
            }
            if unique_ipi.is_empty() {
                unique_ipi = ipi;
            } else {
                unique_ipi.extend(ipi.into_iter().map(|(oi, pos, off)| (oi, pos, off + ipi_bytes)));
            }
            tpi_bytes += tpi_size;
            ipi_bytes += ipi_size;
        } else {
            let mut seen_tpi: IdentityMap<u128, u32> = IdentityMap::with_capacity_and_hasher(
                total_kept_fallback,
                IdentityBuildHasher::default(),
            );
            let mut seen_ipi: IdentityMap<u128, u32> = IdentityMap::with_capacity_and_hasher(
                total_kept_fallback / 4,
                IdentityBuildHasher::default(),
            );
            for (idx, &oi) in fallback_inputs.iter().enumerate() {
                let hashes = &per_obj_hashes[idx];
                for (pos, (&record, &flag)) in records[oi].iter().zip(kept(oi)).enumerate() {
                    if !flag {
                        continue;
                    }
                    let kind = u16::from_le_bytes([record[2], record[3]]);
                    remember_function_type(&mut function_types[oi], kind, pos, record);
                    let ipi = is_id_type(kind);
                    let seen = if ipi { &mut seen_ipi } else { &mut seen_tpi };
                    let index = *seen.entry(hashes[pos]).or_insert_with(|| {
                        let (unique, bytes) = if ipi {
                            (&mut unique_ipi, &mut ipi_bytes)
                        } else {
                            (&mut unique_tpi, &mut tpi_bytes)
                        };
                        let next = 0x1000 + unique.len() as u32;
                        unique.push((oi as u32, pos as u32, *bytes));
                        *bytes += record.len();
                        next
                    });
                    maps[oi][pos] = (ipi, index);
                }
            }
        }
    }

    // Pass 4: Hash rewritten bytes while materializing the stream bodies.
    let (tpi, tpi_hash) = materialize_stream(&unique_tpi, tpi_bytes, records, &maps, workers);
    let (ipi, ipi_hash) = materialize_stream(&unique_ipi, ipi_bytes, records, &maps, workers);
    let tpi_end = if unique_tpi.is_empty() { 0 } else { 0x1000 + unique_tpi.len() as u32 };
    let ipi_end = if unique_ipi.is_empty() { 0 } else { 0x1000 + unique_ipi.len() as u32 };
    if std::env::var_os("MOLD_PDB_PARTS").is_some() {
        mold_common::notice!(
            "mold-link: types (ghash): tpi={} B ({} recs) ipi={} B ({} recs)",
            tpi.len(),
            unique_tpi.len(),
            ipi.len(),
            unique_ipi.len(),
        );
    }
    TypeStreams { tpi, ipi, tpi_end, ipi_end, maps, function_types, tpi_hash, ipi_hash }
}

/// Merge records selected by dense input-local reachability flags.
pub fn merge_types_pruned_flags(records: &[Vec<&[u8]>], keep: &[Vec<bool>]) -> TypeStreams {
    let mut out = TypeStreams { maps: Vec::new(), ..Default::default() };
    let total_records: usize = records.iter().map(Vec::len).sum();
    let mut seen: FastMap<&[u8], u32> =
        FastMap::with_capacity_and_hasher(total_records / 4, Default::default());
    let mut unique: Vec<(usize, usize, bool)> = Vec::new();
    let (mut tpi_bytes, mut ipi_bytes) = (0usize, 0usize);
    // First pass: give every distinct record an index, in the order they first
    // appear. Identical records share one index, which is what shifts the later
    // numbers the way `lld-link`'s do.
    for (input_index, input) in records.iter().enumerate() {
        let keep = keep.get(input_index).map_or(&[][..], Vec::as_slice);
        let mut map = Vec::with_capacity(input.len());
        let mut function_types = FastMap::default();
        for (position, record) in input.iter().enumerate() {
            if !keep.get(position).copied().unwrap_or(false) {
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
                unique.push((input_index, position, ipi));
                if ipi {
                    ipi_bytes += record.len();
                } else {
                    tpi_bytes += record.len();
                }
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
    out.tpi = Vec::with_capacity(tpi_bytes);
    out.ipi = Vec::with_capacity(ipi_bytes);
    let measure_parts = std::env::var_os("MOLD_PDB_PARTS").is_some();
    let mut bodies: FastSet<Vec<u8>> = FastSet::default();
    let mut late_duplicates = 0usize;
    let mut late_bytes = 0usize;
    for (input_index, position, ipi) in unique {
        let record = records[input_index][position];
        let dst = if ipi { &mut out.ipi } else { &mut out.tpi };
        let start = dst.len();
        dst.extend_from_slice(record);
        rewrite_type_record(&mut dst[start..], &out.maps[input_index]);
        if measure_parts && !bodies.insert(dst[start..].to_vec()) {
            late_duplicates += 1;
            late_bytes += record.len();
        }
    }
    if measure_parts {
        mold_common::notice!(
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
/// Visits every `(offset, want_ipi)` type-index field inside a CodeView type or ID record.
pub(crate) fn visit_type_refs(record: &[u8], mut f: impl FnMut(usize, bool)) {
    if record.len() < 4 {
        return;
    }
    let word = |record: &[u8], at: usize| -> Option<u32> {
        if at + 4 > record.len() {
            return None;
        }
        Some(u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]]))
    };
    let encoded_length = |record: &[u8], at: usize| -> Option<usize> {
        if at + 2 > record.len() {
            return None;
        }
        let leaf = u16::from_le_bytes([record[at], record[at + 1]]);
        if leaf < 0x8000 {
            return Some(2);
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
        let (head, _) = mold_common::bytes::split_once(rest, 0)?;
        Some(head.len() + 1)
    };
    let is_introducing_virtual = |attrs: u16| matches!((attrs & 0x1c) >> 2, 4 | 6);
    let kind = u16::from_le_bytes([record[2], record[3]]);
    match kind {
        0x1001 => f(4, false),
        0x1002 => {
            f(4, false);
            if let Some(attributes) = word(record, 8)
                && matches!((attributes >> 5) & 0x7, 2 | 3)
            {
                f(12, false);
            }
        }
        0x1008 => {
            f(4, false);
            f(12, false);
        }
        0x1009 => {
            f(4, false);
            f(8, false);
            f(12, false);
            f(20, false);
        }
        0x1201 => {
            let Some(count) = word(record, 4) else { return };
            for i in 0..count.min(4096) as usize {
                f(8 + i * 4, false);
            }
        }
        0x1203 => {
            let mut at = 4;
            while at + 4 <= record.len() {
                let sub_kind = u16::from_le_bytes([record[at], record[at + 1]]);
                let measured = match sub_kind {
                    0x1400 | 0x151a => {
                        f(at + 4, false);
                        encoded_length(record, at + 8).map(|rest| 8 + rest)
                    }
                    0x1502 => encoded_length(record, at + 4).and_then(|rest| {
                        name_length(record, at + 4 + rest).map(|name| 4 + rest + name)
                    }),
                    0x150d => {
                        f(at + 4, false);
                        encoded_length(record, at + 8).and_then(|rest| {
                            name_length(record, at + 8 + rest).map(|name| 8 + rest + name)
                        })
                    }
                    0x150f => {
                        f(at + 4, false);
                        name_length(record, at + 8).map(|name| 8 + name)
                    }
                    0x1511 => {
                        f(at + 4, false);
                        let attributes = u16::from_le_bytes([record[at + 2], record[at + 3]]);
                        let fixed = if is_introducing_virtual(attributes) { 12 } else { 8 };
                        name_length(record, at + fixed).map(|name| fixed + name)
                    }
                    0x1510 | 0x150e => {
                        f(at + 4, false);
                        name_length(record, at + 8).map(|name| 8 + name)
                    }
                    0x1401 | 0x1402 => {
                        f(at + 4, false);
                        f(at + 8, false);
                        encoded_length(record, at + 12).and_then(|first| {
                            encoded_length(record, at + 12 + first)
                                .map(|second| 12 + first + second)
                        })
                    }
                    0x1409 | 0x1404 => {
                        f(at + 4, false);
                        Some(8)
                    }
                    _ => return,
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
        0x1205 => f(4, false),
        0x1206 => {
            let mut at = 4;
            while at + 8 <= record.len() {
                f(at + 4, false);
                let attributes = u16::from_le_bytes([record[at], record[at + 1]]);
                at += if is_introducing_virtual(attributes) { 12 } else { 8 };
            }
        }
        0x1503 => {
            f(4, false);
            f(8, false);
        }
        0x1504 | 0x1505 | 0x1519 => {
            f(8, false);
            f(12, false);
            f(16, false);
        }
        0x1506 => f(8, false),
        0x1507 => {
            f(8, false);
            f(12, false);
        }
        // LF_ALIAS: underlying type index followed by NUL-terminated name.
        0x150a => f(4, false),
        0x151d => {
            f(4, false);
            f(8, false);
        }
        0x1601 => {
            f(4, true);
            f(8, false);
        }
        0x1602 => {
            f(4, false);
            f(8, false);
        }
        0x1603 => {
            if record.len() < 6 {
                return;
            }
            let count = u16::from_le_bytes([record[4], record[5]]) as usize;
            for i in 0..count.min(4096) {
                f(6 + i * 4, true);
            }
        }
        0x1604 => {
            let Some(count) = word(record, 4) else { return };
            for i in 0..count.min(4096) as usize {
                f(8 + i * 4, true);
            }
        }
        0x1605 => f(4, true),
        0x1606 => {
            f(4, false);
            f(8, true);
        }
        0x1607 => f(4, false),
        _ => {}
    }
}

fn rewrite_type_record(record: &mut [u8], map: &[(bool, u32)]) {
    let mut scratch = Vec::new();
    rewrite_type_record_with_scratch(record, map, &mut scratch);
}

fn rewrite_type_record_with_scratch(
    record: &mut [u8],
    map: &[(bool, u32)],
    overflow: &mut Vec<(usize, bool)>,
) {
    let mut offsets: [usize; 16] = [0; 16];
    let mut want_ipis: [bool; 16] = [false; 16];
    let mut n = 0usize;
    overflow.clear();
    visit_type_refs(record, |at, want_ipi| {
        if n < 16 {
            offsets[n] = at;
            want_ipis[n] = want_ipi;
            n += 1;
        } else {
            overflow.push((at, want_ipi));
        }
    });
    let mut patch = |at: usize, want_ipi: bool| {
        if at + 4 > record.len() {
            return;
        }
        let cited =
            u32::from_le_bytes([record[at], record[at + 1], record[at + 2], record[at + 3]]);
        if cited < 0x1000 {
            return;
        }
        let Some(&(ipi, merged)) = map.get(cited as usize - 0x1000) else { return };
        if ipi != want_ipi {
            return;
        }
        record[at..at + 4].copy_from_slice(&merged.to_le_bytes());
    };
    for i in 0..n {
        patch(offsets[i], want_ipis[i]);
    }
    for &(at, want_ipi) in overflow.iter() {
        patch(at, want_ipi);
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
    let mut pairs = Vec::new();
    let mut record_slices = Vec::new();
    let mut at = 0usize;
    while at + 4 <= body.len() {
        let len = u16::from_le_bytes([body[at], body[at + 1]]) as usize;
        if len < 2 || at + 2 + len > body.len() {
            break;
        }
        let len = 2 + len;
        let count = record_slices.len() as u32;
        if count == 0 || (at + len) / 8192 > at / 8192 {
            pairs.push((0x1000 + count, at as u32));
        }
        record_slices.push((at, len));
        at += len.next_multiple_of(4);
    }
    let values = record_slices.len() * 4;
    let mut out = Vec::with_capacity(values + pairs.len() * 8);
    let hash =
        |&(start, len): &(usize, usize)| record_hash(&body[start..start + len]) % 0x0003_FFFF;
    if pdb_workers() > 1 && record_slices.len() >= 4096 {
        out.resize(values, 0);
        pdb_pool().install(|| {
            out.par_chunks_exact_mut(4)
                .zip(record_slices.par_iter())
                .with_min_len(256)
                .for_each(|(slot, record)| slot.copy_from_slice(&hash(record).to_le_bytes()));
        });
    } else {
        for record in &record_slices {
            put32(&mut out, hash(record));
        }
    }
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

fn type_header(body: &[u8], end: u32) -> [u8; 56] {
    let mut out = Vec::with_capacity(56);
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
    out.try_into().unwrap()
}

#[cfg(test)]
fn type_stream(body: &[u8], end: u32) -> Vec<u8> {
    [type_header(body, end).as_slice(), body].concat()
}

/// Exact byte length of `symbol_part(module)` without allocating or copying.
#[inline]
fn symbol_part_len(module: &Module<'_>) -> usize {
    if !module.symbols.is_empty() {
        4 + module.symbols.len()
    } else {
        4 + (module.name.len() + 9).next_multiple_of(4)
    }
}

/// Appends the symbol part of a module stream into `out` and fixes scope links.
#[cfg(test)]
fn write_symbol_part(module: &Module<'_>, out: &mut Vec<u8>) {
    let start = out.len();
    put32(out, 4); // The only signature ever observed.
    if !module.symbols.is_empty() {
        out.extend_from_slice(&module.symbols);
        // The scopes are tied once the records sit at their final offsets:
        // the copy may have dropped whole procedures and padding was added
        // (段階3-RUSTPDB).
        fix_scope_links_body(&mut out[start + 4..]);
        return;
    }
    let name = module.name;
    let whole = (name.len() + 9).next_multiple_of(4); // length word + kind + body
    let content = whole - 2;
    put16(out, content as u16);
    put16(out, S_OBJNAME);
    put32(out, 0); // The signature field of the record itself.
    out.extend_from_slice(name.as_bytes());
    out.push(0);
    while out.len() < start + 4 + 2 + content {
        out.push(0);
    }
    debug_assert_eq!(out.len(), start + 4 + 2 + content);
}

#[cfg(test)]
fn symbol_part(module: &Module<'_>) -> Vec<u8> {
    let mut out = Vec::with_capacity(symbol_part_len(module));
    write_symbol_part(module, &mut out);
    out
}

/// The whole module stream: the symbols, then C11 and C13 line information
/// (none written yet), then the length of the global-references array.
/// [ModiStream](https://raw.githubusercontent.com/llvm/llvm-project/main/llvm/docs/PDB/ModiStream.md)
/// puts that last word after the line info, and `llvm-pdbutil` reads it even
/// when the stream ends here -- leaving it out made `dump --symbols` crash with
/// an access violation (0xC0000005) rather than report an error.
#[cfg(test)]
fn module_stream<S: std::hash::BuildHasher>(
    module: &Module<'_>,
    local: &HashMap<u32, u32, S>,
) -> Vec<u8> {
    let sym_len = symbol_part_len(module);
    let line_len = if LINES && module.source_file_count > 0 { module.lines.len() } else { 0 };
    let mut out = Vec::with_capacity(sym_len + line_len + 4);
    write_symbol_part(module, &mut out);
    if line_len > 0 {
        let lines_start = out.len();
        out.extend_from_slice(&module.lines);
        rewrite_name_offsets(&mut out[lines_start..], local);
    }
    put32(&mut out, 0); // GlobalRefsSize: no global references.
    out
}

/// Copies the subsections that carry line information -- `0xf2` and the counted
/// table `0xf4` -- with their kind and size words, each padded to four bytes.
/// `lld-link` keeps the framing (measured in 段階4-B-xxviii), so the byte count
/// of the result is what `C13ByteSize` has to report.
pub fn copy_line_sections(bytes: &[u8], dest: &mut Vec<u8>) -> Vec<RecordMap> {
    let Ok(subs) = subsections(bytes) else { return Vec::new() };
    copy_line_sections_from_subs(&subs, dest)
}

/// Same as `copy_line_sections`, reusing pre-parsed `.debug$S` subsections.
pub fn copy_line_sections_from_subs(subs: &[Subsection<'_>], dest: &mut Vec<u8>) -> Vec<RecordMap> {
    let mut maps = Vec::new();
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

fn mod_info_len(module: &Module<'_>) -> usize {
    64 + module.name.len() + 1 + module.obj_name.len() + 1
}

/// One `ModInfo` record: the fixed 64 bytes and the two names. The nested
/// section contribution describes the first range the object contributed; the
/// full list is in its own substream.
fn write_mod_info_record(out: &mut [u8], module: &Module<'_>, stream: u16, index: usize) {
    let named = if module.has_debug_info { stream } else { u16::MAX };
    let symbols = if module.has_debug_info { symbol_part_len(module) as u32 } else { 0 };
    // The synthetic module leaves its nested contribution absent and puts its
    // real rows in the section contributions substream.
    let linker = module.obj_name.is_empty();
    let first = module.contributions.first();
    let fields = [
        0, // Unused1.
        if linker { u16::MAX } else { first.map_or(0, |c| c.section) } as u32,
        if linker { 0 } else { first.map_or(0, |c| c.offset) },
        if linker { u32::MAX } else { first.map_or(0, |c| c.length) },
        if linker { 0 } else { first.map_or(0, |c| c.characteristics) },
        if linker { u16::MAX } else { index as u16 } as u32, // ModuleIndex.
        if linker { 0 } else { first.map_or(0, |c| c.data_crc) },
        0,                                 // RelocCrc.
        u32::from(named) << 16,            // Flags and ModuleSymStream.
        symbols,                           // SymByteSize.
        0,                                 // C11ByteSize.
        module_lines(module).len() as u32, // C13ByteSize.
        u32::from(module.source_file_count),
        0, // Unused2.
        0, // SourceFileNameIndex.
        0, // PdbFilePathNameIndex.
    ];
    for (slot, field) in out[..64].as_chunks_mut::<4>().0.iter_mut().zip(fields) {
        *slot = field.to_le_bytes();
    }
    let obj_name_at = 64 + module.name.len() + 1;
    out[64..obj_name_at - 1].copy_from_slice(module.name.as_bytes());
    out[obj_name_at..obj_name_at + module.obj_name.len()]
        .copy_from_slice(module.obj_name.as_bytes());
}

#[cfg(test)]
fn mod_info_record(module: &Module<'_>, stream: u16, index: usize) -> Vec<u8> {
    let mut out = vec![0; mod_info_len(module)];
    write_mod_info_record(&mut out, module, stream, index);
    out
}

fn mod_info_stream(modules: &[Module<'_>]) -> (Vec<u8>, usize) {
    let mut len = 0;
    let mut next_stream = FIRST_MODULE_STREAM;
    let plan: Vec<_> = modules
        .iter()
        .map(|module| {
            let record_len = mod_info_len(module).next_multiple_of(4);
            let stream = next_stream as u16;
            next_stream += usize::from(module.has_debug_info);
            len += record_len;
            (record_len, stream)
        })
        .collect();
    let mut out = vec![0; len];
    let mut remaining = out.as_mut_slice();
    let jobs: Vec<_> = plan
        .into_iter()
        .map(|(len, stream)| (remaining.split_off_mut(..len).unwrap(), stream))
        .collect();
    jobs.into_par_iter().zip(modules).enumerate().for_each(|(index, ((out, stream), module))| {
        write_mod_info_record(out, module, stream, index);
    });
    (out, next_stream)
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
fn dbi_header(parts: &DbiParts, symbol_records: u16, globals: u16, publics: u16) -> [u8; 64] {
    let mut out = Vec::with_capacity(64);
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

    out.try_into().unwrap()
}

impl DbiParts {
    fn as_slices(&self) -> [&[u8]; 6] {
        // The optional debug header follows the EC substream on disk.
        [
            &self.mod_info,
            &self.contributions,
            &self.section_map,
            &self.file_info,
            &self.ec,
            &self.optional_header,
        ]
    }
}

#[cfg(test)]
fn dbi_stream(parts: &DbiParts, symbol_records: u16, globals: u16, publics: u16) -> Vec<u8> {
    let header = dbi_header(parts, symbol_records, globals, publics);
    let mut out = header.to_vec();
    for part in parts.as_slices() {
        out.extend_from_slice(part);
    }
    out
}

/// The section contribution substream: a version word and then 28 bytes per
/// range, in the same shape as the one nested in each `ModInfo`.
/// The CRC `lld-link` uses for a section contribution: CRC-32 in its reflected
/// form with an initial value of zero and no final inversion -- `JamCRC` in
/// LLVM, named for the jam test suite (`llvm/include/llvm/Support/CRC.h`,
/// 段階4-B-VS-CROSS).
pub fn jam_crc(bytes: &[u8]) -> u32 {
    jam_crc32(bytes)
}

fn jam_crc32(bytes: &[u8]) -> u32 {
    !zlib_rs::crc32::crc32(u32::MAX, bytes)
}

fn contribution_stream(modules: &[Module<'_>]) -> Vec<u8> {
    // `lld-link` lists the rows by image section and then by offset within it,
    // not by module, so two compilands sharing a section interleave there
    // (measured on a two-compiland link, 段階4-B-xxxv).
    // Bucket by `c.section` (typically <20 sections), sort each bucket in
    // parallel preserving input tie-break order via `seq`, and write into a
    // single pre-sized buffer.
    let mut max_sec = 0usize;
    let mut total = 0usize;
    for module in modules {
        total += module.contributions.len();
        for c in &module.contributions {
            max_sec = max_sec.max(c.section as usize);
        }
    }
    if total == 0 {
        let mut out = Vec::with_capacity(4);
        put32(&mut out, SECTION_CONTRIBUTION_VERSION);
        return out;
    }
    let mut buckets: Vec<Vec<(u32, u32, u16, Contribution)>> =
        (0..=max_sec).map(|_| Vec::new()).collect();
    let mut seq = 0u32;
    for (index, module) in modules.iter().enumerate() {
        let mod_idx = index as u16;
        for &c in &module.contributions {
            buckets[c.section as usize].push((c.offset, seq, mod_idx, c));
            seq += 1;
        }
    }
    let workers = pdb_workers();
    if workers > 1 && total >= 4096 {
        pdb_pool().install(|| {
            rayon::scope(|scope| {
                for bucket in &mut buckets {
                    if bucket.len() >= 1024 {
                        scope.spawn(move |_| {
                            bucket.sort_unstable_by_key(|&(off, s, _, _)| (off, s));
                        });
                    } else if bucket.len() > 1 {
                        bucket.sort_unstable_by_key(|&(off, s, _, _)| (off, s));
                    }
                }
            });
        });
    } else {
        for bucket in &mut buckets {
            bucket.sort_unstable_by_key(|&(off, s, _, _)| (off, s));
        }
    }
    let out_len = 4 + total * 28;
    let mut out = Vec::with_capacity(out_len);
    put32(&mut out, SECTION_CONTRIBUTION_VERSION);
    // Compute byte base per non-empty bucket and serialize in parallel.
    let mut bases = Vec::with_capacity(buckets.len());
    let mut cur = 4usize;
    for bucket in &buckets {
        bases.push(cur);
        cur += bucket.len() * 28;
    }
    debug_assert_eq!(cur, out_len);
    // SAFETY: Every byte in `4..out_len` is written below in disjoint slices.
    unsafe {
        out.set_len(out_len);
    }
    let out_ptr = out.as_mut_ptr() as usize;
    let write_bucket = |bucket: &[(u32, u32, u16, Contribution)], base: usize| {
        for (i, &(_, _, index, c)) in bucket.iter().enumerate() {
            let mut row = [0u8; 28];
            row[0..2].copy_from_slice(&c.section.to_le_bytes());
            row[4..8].copy_from_slice(&c.offset.to_le_bytes());
            row[8..12].copy_from_slice(&c.length.to_le_bytes());
            row[12..16].copy_from_slice(&c.characteristics.to_le_bytes());
            row[16..18].copy_from_slice(&index.to_le_bytes());
            row[20..24].copy_from_slice(&c.data_crc.to_le_bytes());
            // SAFETY: `[base + i*28 .. base + (i+1)*28]` is disjoint per bucket and entry.
            unsafe {
                std::ptr::copy_nonoverlapping(
                    row.as_ptr(),
                    (out_ptr as *mut u8).add(base + i * 28),
                    28,
                );
            }
        }
    };
    if workers > 1 && total >= 4096 {
        pdb_pool().install(|| {
            rayon::scope(|scope| {
                for (bucket, &base) in buckets.iter().zip(&bases) {
                    if bucket.len() >= 1024 {
                        scope.spawn(move |_| write_bucket(bucket, base));
                    } else if !bucket.is_empty() {
                        write_bucket(bucket, base);
                    }
                }
            });
        });
    } else {
        for (bucket, &base) in buckets.iter().zip(&bases) {
            if !bucket.is_empty() {
                write_bucket(bucket, base);
            }
        }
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
fn encode_names(names: &[&str]) -> (Vec<u8>, Vec<u32>) {
    let mut region = Vec::with_capacity(2 + names.iter().map(|name| name.len() + 1).sum::<usize>());
    region.extend_from_slice(&[0, 0]);
    let mut ids: Vec<u32> = Vec::with_capacity(names.len() + 1);
    ids.push(1);
    for &s in names {
        let at = region.len() as u32;
        region.extend_from_slice(s.as_bytes());
        region.push(0);
        ids.push(at);
    }
    // The ids the table holds: the empty string at offset 1 and every name.
    // The reader scans the whole array, so the slots do not have to match a
    // hash function -- only the values do.
    let buckets = ids.len().next_power_of_two().max(4);
    let mut out = Vec::with_capacity(12 + region.len() + 4 + buckets * 4 + 4);
    put32(&mut out, 0xEFFE_EFFE); // `lld-link`'s own first word, measured.
    put32(&mut out, 1);
    put32(&mut out, region.len() as u32);
    out.extend_from_slice(&region);
    put32(&mut out, buckets as u32);
    for slot in 0..buckets {
        put32(&mut out, ids.get(slot).copied().unwrap_or(0));
    }
    put32(&mut out, ids.len() as u32); // NameCount
    (out, ids)
}

/// Borrows the names from the encoded stream so module symbol and line buffers
/// can be prepared in place without borrowing the input modules for lookups.
fn encoded_name_offsets<'a>(bytes: &'a [u8], ids: &[u32]) -> FastMap<&'a str, u32> {
    let len = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let region = &bytes[12..12 + len as usize];
    let mut offsets = FastMap::with_capacity_and_hasher(ids.len() - 1, Default::default());
    for (&start, end) in ids[1..].iter().zip(ids.iter().copied().skip(2).chain([len])) {
        let name = std::str::from_utf8(&region[start as usize..end as usize - 1]).unwrap();
        offsets.insert(name, start);
    }
    offsets
}

#[cfg(test)]
fn names_stream<'a>(names: &[&'a str]) -> (Vec<u8>, FastMap<&'a str, u32>) {
    let (bytes, ids) = encode_names(names);
    let offsets = names.iter().copied().zip(ids.into_iter().skip(1)).collect();
    (bytes, offsets)
}

/// The offsets the names of a source-names (`0xf3`) table sit at: an object's
/// checksum entries point into this run, and the table opens with an empty
/// string (measured on `two.obj`: the first name sits at offset 1).
pub fn file_name_offsets<N: AsRef<str>>(names: &[N]) -> Vec<u32> {
    let mut at = 1u32;
    names
        .iter()
        .map(|name| {
            let offset = at;
            at += name.as_ref().len() as u32 + 1;
            offset
        })
        .collect()
}

/// What each offset in one object's own name table means inside `/names`.
#[cfg(test)]
fn local_name_map<N, K, S>(names: &[N], global: &HashMap<K, u32, S>) -> FastMap<u32, u32>
where
    N: AsRef<str>,
    K: std::borrow::Borrow<str> + Eq + std::hash::Hash,
    S: std::hash::BuildHasher,
{
    let mut map = FastMap::with_capacity_and_hasher(names.len(), Default::default());
    let mut offset = 1u32;
    for name in names {
        let s = name.as_ref();
        if let Some(&at) = global.get(s) {
            map.insert(offset, at);
        }
        offset += s.len() as u32 + 1;
    }
    map
}

/// Moves the file-name offsets inside a copied counted-table (`0xf4`) run: a
/// PDB module names its files through `/names`, not through the object's own
/// table, so every entry has to be re-pointed (段階4-B-xxxv).
fn rewrite_name_offsets<S: std::hash::BuildHasher>(body: &mut [u8], map: &HashMap<u32, u32, S>) {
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

fn is_fpm_block(block: usize, block_size: usize) -> bool {
    matches!(block % block_size, 1 | 2)
}

fn alloc_block(next: &mut usize, block_size: usize) -> u32 {
    while is_fpm_block(*next, block_size) {
        *next += 1;
    }
    let block = *next as u32;
    *next += 1;
    block
}

#[derive(Clone, Copy)]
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
    modules: Vec<Module<'_>>,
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
    build_with_block_size(
        image_with_zero_guid,
        age,
        signature,
        pdb_path,
        modules,
        section_headers,
        prov,
        types,
        linker_rows,
        groups,
        publics,
        timings,
        BLOCK,
    )
}

const GUID_CHUNK: usize = 512 * 1024;

struct MsfLayout {
    stream_lens: Vec<usize>,
    stream_blocks: Vec<Vec<u32>>,
    dir_blocks: Vec<u32>,
    directory_bytes: usize,
    blocks: usize,
    block_size: usize,
}

impl MsfLayout {
    fn new(stream_lens: Vec<usize>, block_size: usize) -> Self {
        let mut next = 4;
        let stream_blocks: Vec<Vec<u32>> = stream_lens
            .iter()
            .map(|len| {
                (0..len.div_ceil(block_size)).map(|_| alloc_block(&mut next, block_size)).collect()
            })
            .collect();
        let directory_bytes =
            4 + stream_lens.len() * 4 + stream_blocks.iter().map(Vec::len).sum::<usize>() * 4;
        let dir_blocks = (0..directory_bytes.div_ceil(block_size))
            .map(|_| alloc_block(&mut next, block_size))
            .collect();
        if next % block_size == 2 {
            next += 1;
        }
        Self { stream_lens, stream_blocks, dir_blocks, directory_bytes, blocks: next, block_size }
    }

    fn len(&self) -> usize {
        self.blocks * self.block_size
    }

    fn write_directory(&self, out: &mut [u8]) {
        let block_size = self.block_size;
        let blocks = self.blocks;
        let superblock = &mut out[..block_size];
        superblock.fill(0);
        superblock[..MAGIC.len()].copy_from_slice(MAGIC);
        let fields = [block_size as u32, 2, blocks as u32, self.directory_bytes as u32, 0, 3];
        for (field, slot) in
            fields.into_iter().zip(superblock[MAGIC.len()..].as_chunks_mut::<4>().0)
        {
            *slot = field.to_le_bytes();
        }

        let directory_map = &mut out[3 * block_size..4 * block_size];
        directory_map.fill(0);
        for (index, &block) in self.dir_blocks.iter().enumerate() {
            let at = index * 4;
            directory_map[at..at + 4].copy_from_slice(&block.to_le_bytes());
        }

        for (page, base) in (0..blocks - 1).step_by(block_size).enumerate() {
            out[(base + 1) * block_size..(base + 2) * block_size].fill(0xff);
            let fpm = &mut out[(base + 2) * block_size..(base + 3) * block_size];
            fpm.fill(0xff);
            let used = blocks.saturating_sub(page * block_size * 8).min(block_size * 8);
            fpm[..used / 8].fill(0);
            if !used.is_multiple_of(8) {
                fpm[used / 8] = 0xff << (used % 8);
            }
        }

        let mut directory = Vec::with_capacity(self.directory_bytes);
        put32(&mut directory, self.stream_lens.len() as u32);
        for &len in &self.stream_lens {
            put32(&mut directory, len as u32);
        }
        for blocks in &self.stream_blocks {
            for &block in blocks {
                put32(&mut directory, block);
            }
        }
        for (chunk, &block) in directory.chunks(block_size).zip(&self.dir_blocks) {
            let offset = block as usize * block_size;
            let page = &mut out[offset..offset + block_size];
            page[..chunk.len()].copy_from_slice(chunk);
            page[chunk.len()..].fill(0);
        }
    }

    fn chunks(&self) -> impl Iterator<Item = MsfChunk<'_>> {
        let chunk_blocks = GUID_CHUNK / self.block_size;
        self.stream_blocks.iter().zip(&self.stream_lens).enumerate().flat_map(
            move |(stream, (blocks, &len))| {
                blocks.chunks(chunk_blocks).enumerate().map(move |(index, blocks)| {
                    let offset = index * GUID_CHUNK;
                    MsfChunk { stream, blocks, offset, len: (len - offset).min(GUID_CHUNK) }
                })
            },
        )
    }

    fn write_chunks(
        &self,
        mut out_tail: &mut [u8],
        digests: &mut [[u8; 32]],
        write: impl Fn(&MsfChunk<'_>, usize, &mut [u8]) + Sync,
    ) {
        let block_size = self.block_size;
        let chunks: Vec<_> = self.chunks().collect();
        let mut remaining = chunks.as_slice();
        let mut jobs = Vec::new();
        let mut out_block = 0;
        let mut digest_tail = digests;
        while let Some(first) = remaining.first() {
            let start = first.blocks[0] as usize;
            let mut end = first.end_block();
            let mut count = 1;
            for chunk in &remaining[1..] {
                let next_end = chunk.end_block();
                if (next_end - start) * block_size > GUID_CHUNK {
                    break;
                }
                end = next_end;
                count += 1;
            }
            let (batch, rest) = remaining.split_at(count);
            remaining = rest;
            out_tail.split_off_mut(..(start - out_block) * block_size).unwrap();
            let bytes = out_tail.split_off_mut(..(end - start) * block_size).unwrap();
            let digests = if digest_tail.is_empty() {
                &mut [][..]
            } else {
                digest_tail.split_off_mut(..count).unwrap()
            };
            jobs.push((start, bytes, digests, batch));
            out_block = end;
        }

        // The stream allocator assigns increasing block numbers. Split off
        // disjoint slices in that order, including any interior FPM gaps.
        let write_job = |(start, bytes, digests, batch): MsfBatch<'_>| {
            for (index, chunk) in batch.iter().enumerate() {
                let digest = digests.get_mut(index);
                let mut logical = chunk.offset;
                let mut left = chunk.len;
                let mut runs = chunk.blocks.chunk_by(|a, b| *a + 1 == *b);
                let first = runs.next().unwrap();
                let mut write_run = |run: &[u32], consume: &mut dyn FnMut(&[u8])| {
                    let at = (run[0] as usize - start) * block_size;
                    let page = &mut bytes[at..at + run.len() * block_size];
                    let count = left.min(page.len());
                    write(chunk, logical, &mut page[..count]);
                    consume(&page[..count]);
                    page[count..].fill(0);
                    logical += count;
                    left -= count;
                };
                match digest {
                    Some(digest) if first.len() == chunk.blocks.len() => {
                        write_run(first, &mut |src| *digest = *blake3::hash(src).as_bytes());
                    }
                    Some(digest) => {
                        // Hash discontiguous runs as a single logical chunk.
                        let mut hasher = blake3::Hasher::new();
                        for run in std::iter::once(first).chain(runs) {
                            write_run(run, &mut |src| {
                                hasher.update(src);
                            });
                        }
                        *digest = *hasher.finalize().as_bytes();
                    }
                    None => {
                        for run in std::iter::once(first).chain(runs) {
                            write_run(run, &mut |_| {});
                        }
                    }
                }
            }
        };
        if jobs.len() <= 1 || pdb_workers() == 1 {
            jobs.into_iter().for_each(write_job);
            return;
        }
        // Claim batches from low to high blocks using the already-warm COFF
        // thread pool so we never spawn a redundant 24-thread rayon pool.
        let job_count = jobs.len();
        let jobs_cell: Vec<std::cell::UnsafeCell<Option<MsfBatch<'_>>>> =
            jobs.into_iter().map(|j| std::cell::UnsafeCell::new(Some(j))).collect();
        let jobs_ptr = jobs_cell.as_ptr() as usize;
        crate::parallel::parallel_for_range(job_count, 1, |lo, hi| {
            for i in lo..hi {
                // SAFETY: Each index `i` is claimed by exactly one worker.
                let job = unsafe {
                    (*(*(jobs_ptr as *const std::cell::UnsafeCell<Option<MsfBatch<'_>>>).add(i))
                        .get())
                    .take()
                    .unwrap()
                };
                write_job(job);
            }
        });
    }
}

type MsfBatch<'a> = (usize, &'a mut [u8], &'a mut [[u8; 32]], &'a [MsfChunk<'a>]);

struct MsfChunk<'a> {
    stream: usize,
    blocks: &'a [u32],
    offset: usize,
    len: usize,
}

impl MsfChunk<'_> {
    fn end_block(&self) -> usize {
        *self.blocks.last().unwrap() as usize + 1
    }
}

/// A fully constructed PDB ready to be scattered into an output buffer.
pub struct BuiltPdb {
    streams: Vec<Vec<u8>>,
    layout: MsfLayout,
    pub guid: [u8; 16],
}

impl BuiltPdb {
    /// Total MSF container size in bytes.
    pub fn msf_len(&self) -> usize {
        self.layout.len()
    }

    /// Writes the complete MSF 7.00 container directly into the buffer.
    pub fn write_msf_into(&self, out: &mut [u8]) {
        assert_eq!(out.len(), self.msf_len());
        self.layout.write_chunks(out, &mut [], |chunk, offset, dest| {
            dest.copy_from_slice(&self.streams[chunk.stream][offset..offset + dest.len()]);
        });
        self.layout.write_directory(out);
    }
}

fn module_lines<'m>(module: &'m Module<'_>) -> &'m [u8] {
    if LINES && module.source_file_count > 0 { &module.lines } else { &[] }
}

enum StreamSource<'m> {
    Empty,
    Owned(Vec<u8>),
    Borrowed(&'m [u8]),
    Type { header: [u8; 56], body: &'m [u8] },
    Module { module_index: usize },
    Dbi { header: [u8; 64], parts: Box<DbiParts> },
}

impl StreamSource<'_> {
    fn len(&self, modules: &[Module<'_>]) -> usize {
        match self {
            Self::Empty => 0,
            Self::Owned(bytes) => bytes.len(),
            Self::Borrowed(bytes) => bytes.len(),
            Self::Type { header, body } => header.len() + body.len(),
            Self::Module { module_index } => {
                let module = &modules[*module_index];
                symbol_part_len(module) + module_lines(module).len() + 4
            }
            Self::Dbi { header, parts } => {
                header.len() + parts.as_slices().iter().map(|p| p.len()).sum::<usize>()
            }
        }
    }

    fn copy_to(&self, modules: &[Module<'_>], offset: usize, dest: &mut [u8]) {
        match self {
            Self::Empty => assert!(dest.is_empty()),
            Self::Owned(bytes) => dest.copy_from_slice(&bytes[offset..offset + dest.len()]),
            Self::Borrowed(bytes) => dest.copy_from_slice(&bytes[offset..offset + dest.len()]),
            Self::Type { header, body } => {
                copy_stream_parts([header.as_slice(), body], offset, dest)
            }
            Self::Module { module_index } => {
                let module = &modules[*module_index];
                const C13: [u8; 4] = 4u32.to_le_bytes();
                const ZERO: [u8; 4] = [0; 4];
                // The final word is the length of the absent global references.
                let lines = module_lines(module);
                if module.symbols.is_empty() {
                    let name = module.name.as_bytes();
                    let record_len = symbol_part_len(module) - C13.len();
                    let mut objname = [0; 8];
                    objname[..2].copy_from_slice(&((record_len - 2) as u16).to_le_bytes());
                    objname[2..4].copy_from_slice(&S_OBJNAME.to_le_bytes());
                    let padding = &ZERO[..record_len - objname.len() - name.len()];
                    copy_stream_parts(
                        [&C13, &objname[..], name, padding, lines, &ZERO],
                        offset,
                        dest,
                    );
                } else {
                    copy_stream_parts([&C13, &module.symbols[..], lines, &ZERO], offset, dest);
                }
            }
            Self::Dbi { header, parts } => {
                copy_stream_parts(
                    std::iter::once(header.as_slice()).chain(parts.as_slices()),
                    offset,
                    dest,
                );
            }
        }
    }
}

fn copy_stream_parts<'a>(
    parts: impl IntoIterator<Item = &'a [u8]>,
    mut offset: usize,
    mut dest: &mut [u8],
) {
    for part in parts {
        if offset >= part.len() {
            offset -= part.len();
            continue;
        }
        let src = &part[offset..];
        let len = dest.len().min(src.len());
        dest.split_off_mut(..len).unwrap().copy_from_slice(&src[..len]);
        offset = 0;
        if dest.is_empty() {
            return;
        }
    }
    debug_assert!(dest.is_empty());
}

/// Prepared PDB metadata and borrowed stream bodies for direct MSF output.
pub struct StreamingPdb<'m, 'a> {
    streams: Vec<StreamSource<'m>>,
    modules: &'m [Module<'a>],
    image_with_zero_guid: &'m [u8],
    layout: MsfLayout,
    age: u32,
    signature: u32,
    timings: Option<mold_common::perf::TimerHandle>,
}

impl StreamingPdb<'_, '_> {
    /// Total MSF container size in bytes.
    pub fn msf_len(&self) -> usize {
        self.layout.len()
    }

    /// Writes the MSF and returns the GUID to stamp into the image.
    pub fn write_msf_and_finalize(&self, out: &mut [u8]) -> [u8; 16] {
        assert_eq!(out.len(), self.msf_len());
        let _t_msf = self.timings.as_ref().map(|handle| handle.child("pdb_msf_assembly"));
        let mut stream_digests = vec![[0; 32]; self.layout.chunks().count()];
        let img_chunks: Vec<&[u8]> = self.image_with_zero_guid.chunks(GUID_CHUNK).collect();
        let image_digests: Vec<[u8; 32]> = if img_chunks.len() >= 2 && pdb_workers() > 1 {
            crate::parallel::parallel_map(&img_chunks, |chunk| *blake3::hash(chunk).as_bytes())
        } else {
            img_chunks.iter().map(|chunk| *blake3::hash(chunk).as_bytes()).collect()
        };
        self.layout.write_chunks(out, &mut stream_digests, |chunk, offset, dest| {
            self.streams[chunk.stream].copy_to(self.modules, offset, dest);
        });
        let guid = pdb_guid(
            std::iter::once(self.image_with_zero_guid.len())
                .chain(self.layout.stream_lens.iter().copied()),
            image_digests.iter().chain(&stream_digests),
        );

        // Advance NTFS valid data length through the stream data before
        // finalizing the low pages and the directory.
        let pdb = pdb_stream(&guid, self.age, self.signature);
        let block_size = self.layout.block_size;
        let at = self.layout.stream_blocks[STREAM_PDB][0] as usize * block_size;
        let page = &mut out[at..at + block_size];
        page[..pdb.len()].copy_from_slice(&pdb);
        page[pdb.len()..].fill(0);
        self.layout.write_directory(out);
        guid
    }
}

fn pdb_guid<'a>(
    lengths: impl Iterator<Item = usize>,
    mut digests: impl Iterator<Item = &'a [u8; 32]>,
) -> [u8; 16] {
    let mut hash = blake3::Hasher::new();
    for len in lengths {
        hash.update(&(len as u64).to_le_bytes());
        for digest in digests.by_ref().take(len.div_ceil(GUID_CHUNK)) {
            hash.update(digest);
        }
    }
    debug_assert!(digests.next().is_none());
    hash.finalize().as_bytes()[..16].try_into().unwrap()
}

fn build_symbol_streams(
    publics: &[PublicSymbol<'_>],
    modules: &[Module<'_>],
    timings: Option<&mold_common::perf::TimerHandle>,
    parallel: bool,
) -> [Vec<u8>; 3] {
    let workers = if parallel { pdb_workers() } else { 1 };
    let (records, mut public_names, mut addresses, mut names) = {
        let _t_records = timings.map(|handle| handle.child("pdb_sym_records"));
        build_symbol_records(publics, modules, workers)
    };
    let _t_index = timings.map(|handle| handle.child("pdb_sym_index"));
    let hash_index = |names: &mut [IndexedSymbol<'_>]| {
        if names.is_empty() {
            Vec::new()
        } else if parallel {
            symbol_hash_index_parallel(names, workers)
        } else {
            symbol_hash_index(names)
        }
    };
    let (globals, public_hash) = if parallel {
        let (g, (p, ())) = rayon::join(
            || hash_index(&mut names),
            || rayon::join(|| hash_index(&mut public_names), || addresses.par_sort_unstable()),
        );
        (g, p)
    } else {
        let g = hash_index(&mut names);
        let p = hash_index(&mut public_names);
        addresses.sort_unstable();
        (g, p)
    };
    let mut public_stream = Vec::new();
    if !public_hash.is_empty() {
        public_stream.reserve_exact(28 + public_hash.len() + addresses.len() * 4);
        put32(&mut public_stream, public_hash.len() as u32);
        put32(&mut public_stream, (addresses.len() * 4) as u32);
        public_stream.resize(28, 0);
        public_stream.extend_from_slice(&public_hash);
        for (_, _, offset) in addresses {
            put32(&mut public_stream, offset);
        }
    }
    [records, globals, public_stream]
}

fn type_hash_source<'a>(
    fused: Option<&'a TypeHashIndex>,
    body: &[u8],
) -> (StreamSource<'a>, usize, usize) {
    if let Some((bytes, values, pairs)) = fused {
        (StreamSource::Borrowed(bytes), *values, *pairs)
    } else {
        let (bytes, values, pairs) = type_hash_index(body);
        (StreamSource::Owned(bytes), values, pairs)
    }
}

fn append_stream<'a>(streams: &mut Vec<StreamSource<'a>>, source: StreamSource<'a>) -> u16 {
    match &source {
        StreamSource::Owned(bytes) if bytes.is_empty() => return u16::MAX,
        StreamSource::Borrowed([]) => return u16::MAX,
        _ => {}
    }
    let index = u16::try_from(streams.len()).expect("too many PDB streams");
    streams.push(source);
    index
}

fn append_linker_module(
    modules: &mut Vec<Module<'_>>,
    section_headers: &[u8],
    prov: &Provenance<'_>,
    linker_rows: &[Contribution],
    groups: &[Group],
    timings: Option<&mold_common::perf::TimerHandle>,
) {
    let _t_setup = timings.map(|handle| handle.child("pdb_module_setup"));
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

#[allow(clippy::too_many_arguments)]
fn prepare_pdb_streams<'m>(
    age: u32,
    signature: u32,
    pdb_path: &str,
    modules: &[Module<'_>],
    section_headers: &'m [u8],
    types: &'m TypeStreams,
    publics: &[PublicSymbol<'_>],
    timings: Option<&mold_common::perf::TimerHandle>,
    block_size: usize,
) -> (Vec<StreamSource<'m>>, Vec<u32>, MsfLayout) {
    let child = |name| timings.map(|handle| handle.child(name));
    let (mut contributions, mut module_info, mut symbols, mut hashes) = (None, None, None, None);
    let build_module_info = || {
        let (names_bytes, name_ids) = {
            let _t_names = child("pdb_names");
            let mut all_names = Vec::new();
            let mut known: FastSet<&str> = FastSet::with_capacity_and_hasher(
                modules.iter().map(|module| module.source_files.len()).sum(),
                Default::default(),
            );
            for module in modules.iter() {
                for name in &module.source_files {
                    if known.insert(name.as_ref()) {
                        all_names.push(name.as_ref());
                    }
                }
            }
            encode_names(&all_names)
        };
        let (mod_info, section_index) = {
            let _t_mod_info = child("pdb_mod_info");
            mod_info_stream(modules)
        };
        let file_info = {
            let _t_file_info = child("pdb_file_info");
            file_info_stream(modules)
        };
        (names_bytes, name_ids, mod_info, section_index, file_info)
    };
    let use_rayon_scope = pdb_workers() > 1
        && (modules.len() >= 128
            || publics.len() >= 8192
            || (types.tpi_hash.is_none() && types.tpi.len() >= 4 * 1024 * 1024));
    if use_rayon_scope {
        pdb_pool().install(|| {
            rayon::scope(|scope| {
                scope.spawn(|_| {
                    let _t_contributions = child("pdb_contributions");
                    contributions = Some(contribution_stream(modules));
                });
                scope.spawn(|_| {
                    module_info = Some(build_module_info());
                });
                scope.spawn(|_| symbols = Some(build_symbol_streams(publics, modules, timings, true)));
                scope.spawn(|_| {
                    let _t_hashes = child("pdb_type_hashes");
                    hashes = Some(rayon::join(
                        || type_hash_source(types.tpi_hash.as_ref(), &types.tpi),
                        || type_hash_source(types.ipi_hash.as_ref(), &types.ipi),
                    ));
                });
            })
        });
    } else {
        {
            let _t_contributions = child("pdb_contributions");
            contributions = Some(contribution_stream(modules));
        }
        module_info = Some(build_module_info());
        symbols = Some(build_symbol_streams(publics, modules, timings, false));
        {
            let _t_hashes = child("pdb_type_hashes");
            hashes = Some((
                type_hash_source(types.tpi_hash.as_ref(), &types.tpi),
                type_hash_source(types.ipi_hash.as_ref(), &types.ipi),
            ));
        }
    }
    let (names_bytes, name_ids, mod_info, section_index, file_info) = module_info.unwrap();
    let (tpi_hash, ipi_hash) = hashes.unwrap();

    let mut streams = Vec::with_capacity(section_index + 6);
    streams.resize_with(FIRST_MODULE_STREAM, || StreamSource::Empty);
    streams[STREAM_PDB] = StreamSource::Owned(pdb_stream(&[0; 16], age, signature));
    streams[STREAM_NAMES] = StreamSource::Owned(names_bytes);
    streams.extend(modules.iter().enumerate().filter_map(|(module_index, module)| {
        module.has_debug_info.then_some(StreamSource::Module { module_index })
    }));
    debug_assert_eq!(streams.len(), section_index);
    let mut optional_header = vec![0xff; 22];
    if !section_headers.is_empty() {
        let index = append_stream(&mut streams, StreamSource::Borrowed(section_headers));
        optional_header[10..12].copy_from_slice(&index.to_le_bytes());
    }
    let [sym_stream, global_stream, public_stream] =
        symbols.unwrap().map(|bytes| append_stream(&mut streams, StreamSource::Owned(bytes)));
    for (index, body, end, (hash, values, pairs)) in [
        (STREAM_TPI, types.tpi.as_slice(), types.tpi_end, tpi_hash),
        (STREAM_IPI, types.ipi.as_slice(), types.ipi_end, ipi_hash),
    ] {
        let hash_index = append_stream(&mut streams, hash);
        let mut header = type_header(body, end);
        if hash_index != u16::MAX {
            set_type_hash(&mut header, hash_index, values, pairs);
        }
        streams[index] = StreamSource::Type { header, body };
    }

    {
        let _t_dbi = child("pdb_dbi");
        let parts = DbiParts {
            mod_info,
            contributions: contributions.unwrap(),
            section_map: section_map_stream(section_headers),
            file_info,
            optional_header,
            ec: ec_stream(pdb_path),
        };
        if std::env::var_os("MOLD_PDB_PARTS").is_some() {
            mold_common::notice!(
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
        let header = dbi_header(&parts, sym_stream, global_stream, public_stream);
        streams[STREAM_DBI] = StreamSource::Dbi { header, parts: Box::new(parts) };
    }
    let layout =
        MsfLayout::new(streams.iter().map(|source| source.len(modules)).collect(), block_size);

    (streams, name_ids, layout)
}

fn prepare_module_body(
    symbols: &mut [u8],
    lines: &mut [u8],
    source_files: &[Cow<'_, str>],
    name_offsets: &FastMap<&str, u32>,
    local: &mut FastMap<u32, u32>,
) {
    if !symbols.is_empty() {
        fix_scope_links_body(symbols);
    }
    if !lines.is_empty() {
        local.clear();
        let mut offset = 1u32;
        for name in source_files {
            if let Some(&global) = name_offsets.get(name.as_ref()) {
                local.insert(offset, global);
            }
            offset += name.len() as u32 + 1;
        }
        rewrite_name_offsets(lines, local);
    }
}

/// Prepares stream metadata and patches module symbols and lines in place.
#[allow(clippy::too_many_arguments)]
pub fn prepare_streaming_pdb_with_block_size<'m, 'a>(
    image_with_zero_guid: &'m [u8],
    age: u32,
    signature: u32,
    pdb_path: &str,
    modules: &'m mut Vec<Module<'a>>,
    section_headers: &'m [u8],
    prov: &Provenance<'_>,
    types: &'m TypeStreams,
    linker_rows: &[Contribution],
    groups: &[Group],
    publics: &[PublicSymbol<'_>],
    timings: Option<&mold_common::perf::TimerHandle>,
    block_size: usize,
) -> StreamingPdb<'m, 'a> {
    assert!(matches!(block_size, 4096 | 8192 | 16384 | 32768));

    append_linker_module(modules, section_headers, prov, linker_rows, groups, timings);
    let (streams, name_ids, layout) = prepare_pdb_streams(
        age,
        signature,
        pdb_path,
        modules,
        section_headers,
        types,
        publics,
        timings,
        block_size,
    );
    {
        let _t_modules = timings.map(|handle| handle.child("pdb_module_streams"));
        let StreamSource::Owned(names_bytes) = &streams[STREAM_NAMES] else { unreachable!() };
        let name_offsets = encoded_name_offsets(names_bytes, &name_ids);
        let mods_ptr = modules.as_mut_ptr() as usize;
        let n_mods = modules.len();
        let chunk = if n_mods >= 64 { (n_mods / 32).clamp(4, 32) } else { n_mods.max(1) };
        crate::parallel::parallel_for_range(n_mods, chunk, |lo, hi| {
            let mut local = FastMap::default();
            for i in lo..hi {
                // SAFETY: Disjoint indices `lo..hi` in `modules`.
                let module = unsafe { &mut *(mods_ptr as *mut Module<'a>).add(i) };
                if !module.has_debug_info {
                    continue;
                }
                let lines = if LINES && module.source_file_count > 0 {
                    module.lines.as_mut_slice()
                } else {
                    &mut []
                };
                prepare_module_body(
                    &mut module.symbols,
                    lines,
                    &module.source_files,
                    &name_offsets,
                    &mut local,
                );
            }
        });
    }
    StreamingPdb {
        streams,
        modules,
        image_with_zero_guid,
        layout,
        age,
        signature,
        timings: timings.cloned(),
    }
}

/// Builds owned streams for callers that need the GUID before writing the MSF.
#[allow(clippy::too_many_arguments)]
pub fn build_pdb_with_block_size<'a>(
    image_with_zero_guid: &[u8],
    age: u32,
    signature: u32,
    pdb_path: &str,
    modules: &mut Vec<Module<'a>>,
    section_headers: &[u8],
    prov: &Provenance<'_>,
    types: &TypeStreams,
    linker_rows: &[Contribution],
    groups: &[Group],
    publics: &[PublicSymbol<'_>],
    timings: Option<&mold_common::perf::TimerHandle>,
    block_size: usize,
) -> BuiltPdb {
    assert!(matches!(block_size, 4096 | 8192 | 16384 | 32768));
    append_linker_module(modules, section_headers, prov, linker_rows, groups, timings);
    let (mut sources, name_ids, layout) = prepare_pdb_streams(
        age,
        signature,
        pdb_path,
        modules,
        section_headers,
        types,
        publics,
        timings,
        block_size,
    );
    let StreamSource::Owned(names_bytes) =
        std::mem::replace(&mut sources[STREAM_NAMES], StreamSource::Empty)
    else {
        unreachable!()
    };
    let mut streams: Vec<_> = {
        let _t_modules = timings.map(|handle| handle.child("pdb_module_streams"));
        let name_offsets = encoded_name_offsets(&names_bytes, &name_ids);
        pdb_pool().install(|| {
            sources
                .into_par_iter()
                .map_init(FastMap::default, |local, source| {
                    match source {
                        StreamSource::Owned(bytes) => bytes,
                        StreamSource::Borrowed(bytes) => bytes.to_vec(),
                        _ => {
                            let mut bytes = vec![0; source.len(modules)];
                            source.copy_to(modules, 0, &mut bytes);
                            // Keep the caller's original symbols and lines available.
                            // Apply the same patches to the final owned module stream.
                            if let StreamSource::Module { module_index } = source {
                                let module = &modules[module_index];
                                let (symbols, rest) =
                                    bytes[4..].split_at_mut(symbol_part_len(module) - 4);
                                let symbols =
                                    if module.symbols.is_empty() { &mut [] } else { symbols };
                                let lines = &mut rest[..module_lines(module).len()];
                                prepare_module_body(
                                    symbols,
                                    lines,
                                    &module.source_files,
                                    &name_offsets,
                                    local,
                                );
                            }
                            bytes
                        }
                    }
                })
                .collect()
        })
    };
    streams[STREAM_NAMES] = names_bytes;
    let guid = {
        let _t_guid = timings.map(|handle| handle.child("pdb_guid_hash"));
        pdb_pool().install(|| {
            let lengths = std::iter::once(image_with_zero_guid.len())
                .chain(layout.stream_lens.iter().copied());
            let slices: Vec<_> = std::iter::once(image_with_zero_guid)
                .chain(streams.iter().map(Vec::as_slice))
                .flat_map(|bytes| bytes.chunks(GUID_CHUNK))
                .collect();
            let digests: Vec<_> =
                slices.into_par_iter().map(|chunk| *blake3::hash(chunk).as_bytes()).collect();
            pdb_guid(lengths, digests.iter())
        })
    };
    streams[STREAM_PDB][12..28].copy_from_slice(&guid);
    BuiltPdb { streams, layout, guid }
}

/// Builds a PDB using the given MSF block size.
#[allow(clippy::too_many_arguments)]
pub fn build_with_block_size(
    image_with_zero_guid: &[u8],
    age: u32,
    signature: u32,
    pdb_path: &str,
    mut modules: Vec<Module<'_>>,
    section_headers: &[u8],
    prov: &Provenance<'_>,
    types: &TypeStreams,
    linker_rows: &[Contribution],
    groups: &[Group],
    publics: &[PublicSymbol<'_>],
    timings: Option<&mold_common::perf::TimerHandle>,
    block_size: usize,
) -> (Vec<u8>, [u8; 16]) {
    let streaming = prepare_streaming_pdb_with_block_size(
        image_with_zero_guid,
        age,
        signature,
        pdb_path,
        &mut modules,
        section_headers,
        prov,
        types,
        linker_rows,
        groups,
        publics,
        timings,
        block_size,
    );
    let mut out = vec![0; streaming.msf_len()];
    let guid = streaming.write_msf_and_finalize(&mut out);
    (out, guid)
}

#[cfg(test)]
fn assemble_msf(streams: &[Vec<u8>], block_size: usize) -> Vec<u8> {
    let layout = MsfLayout::new(streams.iter().map(Vec::len).collect(), block_size);
    let built = BuiltPdb { streams: streams.to_vec(), layout, guid: [0; 16] };
    let mut out = vec![0; built.msf_len()];
    built.write_msf_into(&mut out);
    out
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
    copy_records_with_types::<FastBuildHasher>(dest, bytes, None, &[])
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

pub fn reset_kind_counts() {
    *KIND_COUNTS.lock().unwrap() = None;
}

fn kinds_traced() -> bool {
    // Read once: asking for the environment per record costs tens of
    // milliseconds on a link with 100,000 of them (measured: the `/DEBUG` wall
    // went from 128 ms to 187 ms, 段階4-OPT9).
    static TRACED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACED.get_or_init(|| std::env::var_os("MOLD_PDB_KINDS").is_some())
}

fn count_kind(kind: u16) {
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

pub fn copy_records_with_types<S: std::hash::BuildHasher>(
    dest: &mut Vec<u8>,
    bytes: &[u8],
    function_types: Option<&HashMap<u32, u32, S>>,
    dead: &[std::ops::Range<usize>],
) -> Option<Vec<RecordMap>> {
    let mut at = 0;
    let mut map = Vec::new();
    let traced = kinds_traced();
    let sorted = dead.windows(2).all(|w| w[0].start <= w[1].start && w[0].end <= w[1].end);
    let mut remaining = dead;
    while at + 4 <= bytes.len() {
        let len = u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
        let whole = 2 + len;
        if whole < 4 || at + whole > bytes.len() {
            return None;
        }
        let discarded = if sorted {
            while let Some((span, rest)) = remaining.split_first() {
                if at < span.end {
                    break;
                }
                remaining = rest;
            }
            remaining.first().is_some_and(|span| span.contains(&at))
        } else {
            dead.iter().any(|span| span.contains(&at))
        };
        if discarded {
            at += whole;
            continue;
        }
        let source_kind = u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]);
        let kind = match source_kind {
            0x1147 => 0x1110,
            0x1146 => 0x110f,
            0x114f => 0x0006,
            _ => source_kind,
        };
        // `lld-link` leaves `S_UDT` and `S_CONSTANT` out of module streams
        // entirely: measured on a CRT link, its PDB holds none of either while
        // ours carried 22,447 and 40,462, which made the module streams 1.8 MB
        // larger (段階4-OPT7). The kinds are **0x1108** (`S_UDT`) and 0x1107
        // (`S_CONSTANT`): counting what the copier sees under `MOLD_PDB_KINDS=1`
        // showed 1,191 of 0x1108 for a CRT link, exactly the number
        // `llvm-pdbutil` reports as `S_UDT` (段階4-OPT9). A relocation aimed
        // inside a dropped record finds no entry in the map and is skipped, as
        // for discarded procedures.
        if traced {
            count_kind(source_kind);
        }
        if matches!(source_kind, 0x1107 | 0x1108) {
            if traced {
                count_kind(source_kind | 0x8000);
            }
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
    fix_scope_links_with_offset(stream, 0, 4);
}

/// Fixes scope links in a module's symbol records. The offsets include the
/// four-byte signature that precedes these records in the module stream.
pub fn fix_scope_links_body(symbols: &mut [u8]) {
    fix_scope_links_with_offset(symbols, 4, 0);
}

fn fix_scope_links_with_offset(stream: &mut [u8], base_offset: usize, start_at: usize) {
    let mut opened: Vec<usize> = Vec::new();
    let mut at = start_at;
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
            let parent = opened.last().map_or(0, |&offset| (offset + base_offset) as u32);
            let end = (at + base_offset) as u32;
            stream[begin + 4..begin + 8].copy_from_slice(&parent.to_le_bytes());
            stream[begin + 8..begin + 12].copy_from_slice(&end.to_le_bytes());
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

fn symbol_record_len(name: &[u8]) -> usize {
    (15 + name.len()).next_multiple_of(4)
}

fn write_symbol_record(
    out: &mut [u8],
    kind: u16,
    flags: u32,
    offset: u32,
    section: u16,
    name: &[u8],
) {
    let length = (out.len() - 2) as u16;
    out[..2].copy_from_slice(&length.to_le_bytes());
    out[2..4].copy_from_slice(&kind.to_le_bytes());
    out[4..8].copy_from_slice(&flags.to_le_bytes());
    out[8..12].copy_from_slice(&offset.to_le_bytes());
    out[12..14].copy_from_slice(&section.to_le_bytes());
    out[14..14 + name.len()].copy_from_slice(name);
    out[14 + name.len()..].fill(0);
}

type SymbolAddress = (u16, u32, u32);
type SymbolRecordsBuilt<'a> =
    (Vec<u8>, Vec<IndexedSymbol<'a>>, Vec<SymbolAddress>, Vec<IndexedSymbol<'a>>);

fn public_name<'a>(symbol: &PublicSymbol<'a>) -> &'a [u8] {
    &symbol.name[..symbol.name.len().min(0xff00 - 15)]
}

impl<'a> IndexedSymbol<'a> {
    fn new(name: &'a [u8], offset: usize) -> Self {
        Self {
            name,
            bucket: gsi_bucket(name),
            offset: u32::try_from(offset).expect("symbol stream exceeds 4 GiB"),
        }
    }
}

/// Builds S_PUB32 records followed by S_PROCREF records, in input order.
fn build_symbol_records<'a>(
    publics: &[PublicSymbol<'a>],
    modules: &'a [Module<'_>],
    workers: usize,
) -> SymbolRecordsBuilt<'a> {
    if workers <= 1 || (publics.len() < 4096 && modules.len() < 64) {
        let mut records = Vec::new();
        let mut public_names = Vec::with_capacity(publics.len());
        let mut addresses = Vec::with_capacity(publics.len());
        for symbol in publics {
            let name = public_name(symbol);
            let indexed = IndexedSymbol::new(name, records.len());
            public_names.push(indexed);
            addresses.push((symbol.section, symbol.offset, indexed.offset));
            let at = records.len();
            records.resize(at + symbol_record_len(name), 0);
            write_symbol_record(
                &mut records[at..],
                0x110e,
                u32::from(symbol.is_function) * 2,
                symbol.offset,
                symbol.section,
                name,
            );
        }
        let mut names = Vec::new();
        for_each_procedure(modules, 0, |sym_off, mod_num, name| {
            let at = records.len();
            names.push(IndexedSymbol::new(name, at));
            records.resize(at + symbol_record_len(name), 0);
            write_symbol_record(&mut records[at..], 0x1125, 0, sym_off, mod_num, name);
        });
        return (records, public_names, addresses, names);
    }

    let pub_chunk_size = (publics.len() / (workers * 2)).max(1024);
    let mod_chunk_size = 64;
    let (mut public_chunks, mut proc_chunks) = pdb_pool().install(|| {
        rayon::join(
            || {
                publics
                    .par_chunks(pub_chunk_size)
                    .map(|symbols| {
                        let mut len = 0;
                        let mut names = Vec::with_capacity(symbols.len());
                        let mut addresses = Vec::with_capacity(symbols.len());
                        for symbol in symbols {
                            let name = public_name(symbol);
                            let indexed = IndexedSymbol::new(name, len);
                            names.push(indexed);
                            addresses.push((symbol.section, symbol.offset, indexed.offset));
                            len += symbol_record_len(name);
                        }
                        (len, names, addresses)
                    })
                    .collect::<Vec<_>>()
            },
            || {
                modules
                    .par_chunks(mod_chunk_size)
                    .enumerate()
                    .map(|(index, modules)| {
                        let mut len = 0;
                        let mut refs = Vec::new();
                        let mut names = Vec::new();
                        for_each_procedure(
                            modules,
                            index * mod_chunk_size,
                            |sym_off, mod_num, name| {
                                let indexed = IndexedSymbol::new(name, len);
                                names.push(indexed);
                                refs.push((sym_off, mod_num, name, indexed.offset));
                                len += symbol_record_len(name);
                            },
                        );
                        (len, refs, names)
                    })
                    .collect::<Vec<_>>()
            },
        )
    });

    let byte_cursor = public_chunks
        .iter()
        .map(|chunk| chunk.0)
        .chain(proc_chunks.iter().map(|chunk| chunk.0))
        .sum::<usize>();
    let _ = u32::try_from(byte_cursor).expect("symbol stream exceeds 4 GiB");
    let mut records = vec![0; byte_cursor];
    let mut remaining = records.as_mut_slice();
    let mut base = 0u32;
    let mut take_chunk = |len| {
        let out = remaining.split_off_mut(..len).unwrap();
        let offset = base;
        base += len as u32;
        (out, offset)
    };
    let public_jobs: Vec<_> = public_chunks.iter_mut().map(|chunk| take_chunk(chunk.0)).collect();
    let proc_jobs: Vec<_> = proc_chunks.iter_mut().map(|chunk| take_chunk(chunk.0)).collect();
    pdb_pool().install(|| {
        rayon::join(
            || {
                public_jobs
                    .into_par_iter()
                    .zip(&mut public_chunks)
                    .zip(publics.par_chunks(pub_chunk_size))
                    .for_each(|(((out, base), (_, names, addresses)), symbols)| {
                        for ((symbol, indexed), address) in symbols.iter().zip(names).zip(addresses)
                        {
                            let name = indexed.name;
                            let at = indexed.offset as usize;
                            write_symbol_record(
                                &mut out[at..at + symbol_record_len(name)],
                                0x110e,
                                u32::from(symbol.is_function) * 2,
                                symbol.offset,
                                symbol.section,
                                name,
                            );
                            indexed.offset += base;
                            address.2 += base;
                        }
                    })
            },
            || {
                proc_jobs.into_par_iter().zip(&mut proc_chunks).for_each(
                    |((out, base), (_, refs, names))| {
                        for (&(sym_off, mod_num, name, local_off), indexed) in
                            refs.iter().zip(names)
                        {
                            let at = local_off as usize;
                            write_symbol_record(
                                &mut out[at..at + symbol_record_len(name)],
                                0x1125,
                                0,
                                sym_off,
                                mod_num,
                                name,
                            );
                            indexed.offset += base;
                        }
                    },
                )
            },
        )
    });
    let mut public_names = Vec::with_capacity(publics.len());
    let mut addresses = Vec::with_capacity(publics.len());
    for (_, chunk_names, chunk_addresses) in public_chunks {
        public_names.extend(chunk_names);
        addresses.extend(chunk_addresses);
    }
    let mut names = Vec::with_capacity(proc_chunks.iter().map(|chunk| chunk.2.len()).sum());
    for (_, _, chunk_names) in proc_chunks {
        names.extend(chunk_names);
    }
    (records, public_names, addresses, names)
}

/// S_PROCREF uses the one-based module number and the offset including the C13 signature.
fn for_each_procedure<'a>(
    modules: &'a [Module<'_>],
    first_module: usize,
    mut visit: impl FnMut(u32, u16, &'a [u8]),
) {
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
            // Skip discarded procedures.
            {
                let sym_off = u32::try_from(4 + at).expect("module stream exceeds 4 GiB");
                let mod_num =
                    u16::try_from(first_module + index + 1).expect("too many PDB modules");
                visit(sym_off, mod_num, &name[..end]);
            }
            at += size;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct IndexedSymbol<'a> {
    name: &'a [u8],
    bucket: usize,
    offset: u32,
}

#[inline]
fn cmp_gsi_in_bucket(a: &IndexedSymbol<'_>, b: &IndexedSymbol<'_>) -> std::cmp::Ordering {
    a.name
        .len()
        .cmp(&b.name.len())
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

/// Parallel 4,096-bucket GSI/PSI hash index builder. Produces output
/// byte-for-byte identical to `symbol_hash_index`.
fn symbol_hash_index_parallel(symbols: &mut [IndexedSymbol<'_>], workers: usize) -> Vec<u8> {
    const BUCKETS: usize = 4096;
    let n = symbols.len();
    if workers <= 1 || n < 4096 {
        return symbol_hash_index(symbols);
    }

    let w = workers.min(n.div_ceil(1024)).max(1);
    let slice_len = n.div_ceil(w);
    let slices: Vec<&[IndexedSymbol<'_>]> = symbols.chunks(slice_len).collect();
    let w = slices.len();

    // Pass 1: count symbols per bucket in parallel.
    let mut local_counts: Vec<[u32; BUCKETS]> = vec![[0u32; BUCKETS]; w];
    let counts_ptr = local_counts.as_mut_ptr() as usize;
    pdb_pool().install(|| {
        rayon::scope(|scope| {
            let slices = &slices;
            for (ti, slice) in slices.iter().enumerate().take(w) {
                scope.spawn(move |_| {
                    let mut counts = [0u32; BUCKETS];
                    for sym in *slice {
                        counts[sym.bucket] += 1;
                    }
                    // SAFETY: each `ti` owns its exclusive slot `local_counts[ti]`.
                    unsafe {
                        *(counts_ptr as *mut [u32; BUCKETS]).add(ti) = counts;
                    }
                });
            }
        });
    });

    // Prefix sum across 4,096 buckets and `w` workers.
    let mut bucket_starts = [0usize; BUCKETS];
    let mut bucket_totals = [0usize; BUCKETS];
    let mut worker_offsets: Vec<[usize; BUCKETS]> = vec![[0usize; BUCKETS]; w];
    let mut cursor = 0usize;
    let mut non_empty = 0usize;
    for b in 0..BUCKETS {
        bucket_starts[b] = cursor;
        let mut b_total = 0usize;
        for ti in 0..w {
            worker_offsets[ti][b] = cursor + b_total;
            b_total += local_counts[ti][b] as usize;
        }
        bucket_totals[b] = b_total;
        if b_total > 0 {
            non_empty += 1;
        }
        cursor += b_total;
    }

    // Pass 2: scatter symbols into bucket-contiguous `sorted` buffer in parallel.
    let mut sorted: Vec<std::mem::MaybeUninit<IndexedSymbol<'_>>> = Vec::with_capacity(n);
    // SAFETY: Pass 2 initializes every index in `0..n` once.
    unsafe {
        sorted.set_len(n);
    }
    let sorted_ptr = sorted.as_mut_ptr() as usize;
    pdb_pool().install(|| {
        rayon::scope(|scope| {
            let slices = &slices;
            let worker_offsets = &worker_offsets;
            for ti in 0..w {
                scope.spawn(move |_| {
                    let mut pos = worker_offsets[ti];
                    let dst = sorted_ptr as *mut std::mem::MaybeUninit<IndexedSymbol<'_>>;
                    for &sym in slices[ti] {
                        let p = pos[sym.bucket];
                        pos[sym.bucket] = p + 1;
                        // SAFETY: each `(ti, b)` owns disjoint range `[worker_offsets[ti][b]..+count]`.
                        unsafe {
                            dst.add(p).write(std::mem::MaybeUninit::new(sym));
                        }
                    }
                });
            }
        });
    });
    // SAFETY: Every element of `sorted` was initialized in Pass 2.
    let mut sorted: Vec<IndexedSymbol<'_>> = unsafe { std::mem::transmute(sorted) };

    // Pass 3: sort each bucket slice in parallel.
    let next_bucket = std::sync::atomic::AtomicUsize::new(0);
    let sorted_mut_ptr = sorted.as_mut_ptr() as usize;
    pdb_pool().install(|| {
        rayon::scope(|scope| {
            let next_bucket = &next_bucket;
            let bucket_starts = &bucket_starts;
            let bucket_totals = &bucket_totals;
            for _ in 0..w {
                scope.spawn(move |_| {
                    loop {
                        let b_start =
                            next_bucket.fetch_add(16, std::sync::atomic::Ordering::Relaxed);
                        if b_start >= BUCKETS {
                            break;
                        }
                        let b_end = (b_start + 16).min(BUCKETS);
                        for b in b_start..b_end {
                            let len = bucket_totals[b];
                            if len <= 1 {
                                continue;
                            }
                            let off = bucket_starts[b];
                            // SAFETY: `[off..off+len]` is disjoint per bucket `b`.
                            let slice = unsafe {
                                std::slice::from_raw_parts_mut(
                                    (sorted_mut_ptr as *mut IndexedSymbol<'_>).add(off),
                                    len,
                                )
                            };
                            slice.sort_unstable_by(cmp_gsi_in_bucket);
                        }
                    }
                });
            }
        });
    });

    // Pass 4: serialize header, 8-byte HRFile records (in parallel), bitmap, and starts.
    let records_bytes = n * 8;
    let tail_words = 129 + non_empty;
    let total_bytes = 16 + records_bytes + tail_words * 4;
    let mut out = Vec::with_capacity(total_bytes);
    put32(&mut out, u32::MAX);
    put32(&mut out, 0xf12f_091a);
    put32(&mut out, records_bytes as u32);
    put32(&mut out, (tail_words * 4) as u32);
    // SAFETY: Next parallel pass initializes `[16..16 + records_bytes]`.
    unsafe {
        out.set_len(16 + records_bytes);
    }
    let out_rec_ptr = unsafe { out.as_mut_ptr().add(16) } as usize;
    let write_chunk = n.div_ceil(w);
    pdb_pool().install(|| {
        rayon::scope(|scope| {
            let sorted = &sorted;
            for ti in 0..w {
                let start = ti * write_chunk;
                if start >= n {
                    break;
                }
                let end = (start + write_chunk).min(n);
                scope.spawn(move |_| {
                    // SAFETY: Each thread writes disjoint `[start*8..end*8]`.
                    let dst = unsafe { (out_rec_ptr as *mut u8).add(start * 8) };
                    for (i, sym) in sorted[start..end].iter().enumerate() {
                        let rec = (sym.offset + 1).to_le_bytes();
                        let one = 1u32.to_le_bytes();
                        unsafe {
                            std::ptr::copy_nonoverlapping(rec.as_ptr(), dst.add(i * 8), 4);
                            std::ptr::copy_nonoverlapping(one.as_ptr(), dst.add(i * 8 + 4), 4);
                        }
                    }
                });
            }
        });
    });
    let mut bitmap = [0u32; 129];
    let mut starts = Vec::with_capacity(non_empty);
    for b in 0..BUCKETS {
        if bucket_totals[b] > 0 {
            bitmap[b / 32] |= 1 << (b % 32);
            starts
                .push(u32::try_from(bucket_starts[b] * 12).expect("global symbol index too large"));
        }
    }
    for word in bitmap.into_iter().chain(starts) {
        put32(&mut out, word);
    }
    out
}

fn symbol_hash_index(symbols: &mut [IndexedSymbol<'_>]) -> Vec<u8> {
    symbols.sort_unstable_by(|a, b| a.bucket.cmp(&b.bucket).then_with(|| cmp_gsi_in_bucket(a, b)));
    // The bitmap includes one sentinel word after the 4096 bucket bits.
    let mut bitmap = [0u32; 129];
    let mut starts = Vec::new();
    let mut out = Vec::with_capacity(16 + symbols.len() * 8 + 129 * 4);
    put32(&mut out, u32::MAX);
    put32(&mut out, 0xf12f_091a);
    put32(&mut out, (symbols.len() * 8) as u32);
    put32(&mut out, 0); // patched once `starts.len()` is known
    for (index, symbol) in symbols.iter().enumerate() {
        let word = &mut bitmap[symbol.bucket / 32];
        let mask = 1 << (symbol.bucket % 32);
        if *word & mask == 0 {
            *word |= mask;
            // GSI chain offsets count 12-byte in-memory records.
            starts.push(u32::try_from(index * 12).expect("global symbol index too large"));
        }
        put32(&mut out, symbol.offset + 1);
        put32(&mut out, 1); // reference count
    }
    let tail_bytes = ((bitmap.len() + starts.len()) * 4) as u32;
    out[12..16].copy_from_slice(&tail_bytes.to_le_bytes());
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
pub fn source_files_from_subs<'a>(subs: &[Subsection<'a>]) -> Vec<Cow<'a, str>> {
    let Some(sub) = subs.iter().find(|sub| sub.kind == crate::coff::CV_SECTION_FILE_NAMES) else {
        return Vec::new();
    };
    sub.bytes
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(String::from_utf8_lossy)
        .collect()
}

/// The file names a module's line tables point at, in first-use order, reusing
/// pre-parsed subsections and the already-extracted `0xf3` known file list.
pub fn referenced_source_files_from_subs<'a>(
    subs: &[Subsection<'a>],
    known: &[Cow<'a, str>],
) -> Option<Vec<Cow<'a, str>>> {
    let mut has_lines = false;
    let mut names: Vec<Cow<'a, str>> = Vec::new();
    let mut seen: FastSet<&str> = FastSet::default();
    let known_set: FastSet<&str> = known.iter().map(Cow::as_ref).collect();
    for sub in subs {
        if sub.kind != crate::coff::CV_SECTION_LINES {
            continue;
        }
        has_lines = true;
        let mut at = 12.min(sub.bytes.len());
        while at + 8 <= sub.bytes.len() {
            let Some(found) = sub.bytes[at + 8..].iter().position(|byte| *byte == 0) else {
                break;
            };
            let end = at + 8 + found;
            let raw = &sub.bytes[at + 8..end];
            if !raw.is_empty() {
                if let Ok(s) = std::str::from_utf8(raw) {
                    if known_set.contains(s) && seen.insert(s) {
                        names.push(Cow::Borrowed(s));
                    }
                } else {
                    let owned = String::from_utf8_lossy(raw).into_owned();
                    if known_set.contains(owned.as_str())
                        && !names.iter().any(|existing| existing.as_ref() == owned.as_str())
                    {
                        names.push(Cow::Owned(owned));
                    }
                }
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
    if !has_lines {
        return None;
    }
    // A walk that names nothing is treated as no information at all, so the
    // caller keeps the file the object was compiled from (段階4-FILEMAP).
    (!names.is_empty()).then_some(names)
}

/// The source files an object's CodeView names, in the order the `0xf3`
/// subsection lists them. Copied line subsections index into this run, so the
/// module's own list stays exactly as the object wrote it. The run starts with
/// a NUL byte (measured), which is not a name.
pub fn source_files(bytes: &[u8]) -> Vec<String> {
    let Ok(subs) = subsections(bytes) else { return Vec::new() };
    source_files_from_subs(&subs).into_iter().map(Cow::into_owned).collect()
}

/// The file names a module's line tables actually reference. The DBI's global
/// file table holds these and not the whole `0xf3` run: the run names every
/// file an object included, which is far more than a debugger can point at
/// (段階4-FILEMAP). None when the object carries no line subsection, which is
/// what an object assembled without `-g` looks like.
pub fn referenced_source_files(bytes: &[u8]) -> Option<Vec<String>> {
    let subs = subsections(bytes).ok()?;
    let known = source_files_from_subs(&subs);
    referenced_source_files_from_subs(&subs, &known)
        .map(|v| v.into_iter().map(Cow::into_owned).collect())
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
    let total_files: usize = modules
        .iter()
        .map(|m| {
            if m.referenced_files.is_empty() {
                usize::from(!m.source_files.is_empty())
            } else {
                m.referenced_files.len()
            }
        })
        .sum();
    let mut out = Vec::with_capacity(4 + modules.len() * 4 + total_files * 4 + 1024);
    put16(&mut out, modules.len() as u16); // NumModules
    put16(&mut out, total_files as u16); // NumSourceFiles (low 16 bits per PDB spec)
    let mut index = 0u16;
    for module in modules {
        put16(&mut out, index); // ModIndices
        let count = if module.referenced_files.is_empty() {
            usize::from(!module.source_files.is_empty())
        } else {
            module.referenced_files.len()
        };
        index = index.wrapping_add(count as u16);
    }
    for module in modules {
        let count = if module.referenced_files.is_empty() {
            usize::from(!module.source_files.is_empty())
        } else {
            module.referenced_files.len()
        };
        put16(&mut out, count as u16); // ModFileCounts
    }
    // Deduplicate file paths inside `NamesBuffer`, matching `lld-link` and
    // keeping DBI FileInfo compact for huge multi-thousand-TU targets like
    // Chromium's `chrome.dll`.
    let mut seen: FastMap<&str, u32> =
        FastMap::with_capacity_and_hasher(total_files.min(65_536), Default::default());
    let mut names_buf: Vec<u8> = Vec::new();
    for module in modules {
        let slice: &[Cow<'_, str>] = if module.referenced_files.is_empty() {
            &module.source_files[..usize::from(!module.source_files.is_empty())]
        } else {
            &module.referenced_files
        };
        for file in slice {
            let s: &str = file.as_ref();
            let offset = *seen.entry(s).or_insert_with(|| {
                let at = names_buf.len() as u32;
                names_buf.extend_from_slice(s.as_bytes());
                names_buf.push(0);
                at
            });
            put32(&mut out, offset); // FileNameOffsets
        }
    }
    out.extend_from_slice(&names_buf);
    out.resize(out.len().next_multiple_of(4), 0);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_procedure(name: &[u8], section: u16, symbols: &mut Vec<u8>) {
        let mut body = vec![0; 35];
        body[..8].fill(0xff); // Scope links are overwritten during preparation.
        body[32..34].copy_from_slice(&section.to_le_bytes());
        body.extend_from_slice(name);
        body.push(0);
        push_record(symbols, 0x1110, &body);
    }

    fn test_module(name: &str) -> Module<'_> {
        Module {
            name,
            obj_name: name,
            has_debug_info: true,
            contributions: vec![],
            symbols: vec![],
            lines: vec![],
            source_file_count: 0,
            source_files: vec![],
            referenced_files: vec![],
        }
    }

    #[test]
    fn streaming_pdb_matches_built_pdb_byte_for_byte_even_on_dirty_buffer() {
        let mut module = test_module("nested.obj");
        test_procedure(b"function", 1, &mut module.symbols);
        push_record(&mut module.symbols, 0x1103, &[0xff; 8]);
        push_record(&mut module.symbols, 0x0006, &[]);
        push_record(&mut module.symbols, 0x0006, &[]);
        // Keep a module stream larger than a single GUID chunk.
        for _ in 0..140 {
            push_record(&mut module.symbols, S_OBJNAME, &[b'x'; 4092]);
        }

        module.source_files = vec!["one.cc".into(), "two.cc".into()];
        module.referenced_files = vec!["two.cc".into()];
        module.source_file_count = 1;
        put32(&mut module.lines, CV_SECTION_LINES);
        put32(&mut module.lines, 12);
        module.lines.extend_from_slice(&[0; 12]);
        put32(&mut module.lines, CV_SECTION_COUNTED_TABLE);
        put32(&mut module.lines, 24);
        put32(&mut module.lines, 8); // Local offset of "two.cc".
        module.lines.extend_from_slice(&[16, 1]);
        module.lines.extend_from_slice(&[7; 16]);
        module.lines.extend_from_slice(&[0; 2]);

        let mut empty = test_module("empty.obj");
        empty.source_files = vec!["two.cc".into(), "three.cc".into()];
        let mut inactive = test_module("inactive.obj");
        inactive.has_debug_info = false;

        // At 4 KiB this crosses the second pair of reserved FPM blocks in
        // the middle of a TPI chunk. At larger page sizes it still crosses
        // several BLAKE3 chunk boundaries.
        let mut tpi = Vec::new();
        let mut record = vec![b'x'; 4096];
        record[..2].copy_from_slice(&4094u16.to_le_bytes());
        record[2..4].copy_from_slice(&0x150au16.to_le_bytes());
        record[4..8].copy_from_slice(&0x1000u32.to_le_bytes());
        record[4095] = 0;
        for i in 0..4100u32 {
            record[8..16].copy_from_slice(format!("{i:08x}").as_bytes());
            tpi.extend_from_slice(&record);
        }
        let ipi = vec![10, 0, 5, 0x16, 0, 0, 0, 0, b'i', 0, 0xf2, 0xf1];
        let types = TypeStreams {
            tpi_hash: Some(type_hash_index(&tpi)),
            ipi_hash: Some(type_hash_index(&ipi)),
            tpi,
            ipi,
            tpi_end: 0x1000 + 4100,
            ipi_end: 0x1001,
            ..Default::default()
        };
        let headers = headers();
        let prov = Provenance {
            producer: "mold-link",
            cwd: "C:/build",
            exe: "mold-link.exe",
            pdb: "large.pdb",
            cmd: "/DEBUG large.obj",
        };
        let publics =
            [PublicSymbol { name: b"function", section: 1, offset: 8, is_function: true }];
        let image: Vec<_> = (0..GUID_CHUNK + 17).map(|i| (i % 251) as u8).collect();
        let fixture = vec![module, inactive, empty];
        for block_size in [4096, 8192, 16384, 32768] {
            let mut reference_modules = fixture.clone();
            let built = build_pdb_with_block_size(
                &image,
                3,
                7,
                "large.pdb",
                &mut reference_modules,
                &headers,
                &prov,
                &types,
                &[],
                &[],
                &publics,
                None,
                block_size,
            );
            let mut reference = vec![0; built.msf_len()];
            built.write_msf_into(&mut reference);

            // Also check the independently packed module bytes, including the
            // synthesized S_OBJNAME and patched line offsets.
            let (_, offsets) = names_stream(&["one.cc", "two.cc", "three.cc"]);
            for (stream, module) in built.streams[FIRST_MODULE_STREAM..]
                .iter()
                .zip(fixture.iter().filter(|module| module.has_debug_info))
            {
                assert_eq!(
                    *stream,
                    module_stream(module, &local_name_map(&module.source_files, &offsets))
                );
            }

            let mut modules = fixture.clone();
            let streaming = prepare_streaming_pdb_with_block_size(
                &image,
                3,
                7,
                "large.pdb",
                &mut modules,
                &headers,
                &prov,
                &types,
                &[],
                &[],
                &publics,
                None,
                block_size,
            );
            let mut dirty = vec![0xaa; streaming.msf_len()];
            let guid = streaming.write_msf_and_finalize(&mut dirty);
            assert_eq!(built.guid, guid);
            assert_eq!(reference.len(), dirty.len());
            assert_eq!(reference.iter().zip(&dirty).position(|(a, b)| a != b), None);
            if block_size == 4096 {
                assert!(built.layout.blocks > block_size + 2);
                assert!(
                    dirty[(block_size + 1) * block_size..(block_size + 3) * block_size]
                        .iter()
                        .all(|&byte| byte == 0xff)
                );
            }
        }
    }

    #[test]
    fn build_symbol_records_parallel_matches_serial() {
        let public_names: Vec<_> = (0..5200)
            .map(|i| format!("public_{i:04}_{}", "x".repeat(i % 5)).into_bytes())
            .collect();
        let oversized = vec![b'x'; 0x1_0000];
        let publics: Vec<_> = public_names
            .iter()
            .map(Vec::as_slice)
            .chain([&[][..], oversized.as_slice()])
            .enumerate()
            .map(|(i, name)| PublicSymbol {
                name,
                section: (i % 4 + 1) as u16,
                offset: i as u32 / 2,
                is_function: i % 2 == 0,
            })
            .collect();
        let modules: Vec<_> = (0..75)
            .map(|i| {
                let mut module = test_module("test.obj");
                module.has_debug_info = i != 63;
                test_procedure(format!("global_{i}").as_bytes(), 1, &mut module.symbols);
                test_procedure(b"discarded", 0, &mut module.symbols);
                push_record(&mut module.symbols, 0x0006, &[]);
                test_procedure(b"duplicate", 2, &mut module.symbols);
                module
            })
            .collect();
        let (serial_bytes, serial_publics, serial_addresses, serial_names) =
            build_symbol_records(&publics, &modules, 1);
        let (parallel_bytes, parallel_publics, parallel_addresses, parallel_names) =
            build_symbol_records(&publics, &modules, 8);
        assert_eq!(serial_bytes, parallel_bytes);
        assert_eq!(serial_publics, parallel_publics);
        assert_eq!(serial_addresses, parallel_addresses);
        assert_eq!(serial_names.len(), 74 * 2);
        assert_eq!(serial_names, parallel_names);
    }

    #[test]
    fn jam_crc_matches_bitwise_reference_across_lengths_and_alignments() {
        let bytes: Vec<u8> = (0..4099).map(|i| (i * 31 + i / 7) as u8).collect();
        for offset in 0..4 {
            // LLVM's PDB CRC starts at zero and omits the final inversion.
            let mut expected = 0u32;
            assert_eq!(jam_crc32(&bytes[offset..offset]), expected);
            for (i, &byte) in bytes[offset..][..4096].iter().enumerate() {
                expected ^= u32::from(byte);
                for _ in 0..8 {
                    expected = (expected >> 1) ^ (0xedb8_8320 & (expected & 1).wrapping_neg());
                }
                let len = i + 1;
                assert_eq!(
                    jam_crc32(&bytes[offset..offset + len]),
                    expected,
                    "offset {offset}, length {len}",
                );
            }
        }
    }

    #[test]
    fn merge_types_ghash_fused_hash_matches_type_hash_index_and_multi_fallback() {
        // Store padding outside the declared length, as type_records permits.
        let named_type = |kind: u16, name: &[u8]| {
            let mut record = Vec::new();
            put16(&mut record, (7 + name.len()) as u16);
            put16(&mut record, kind);
            put32(&mut record, 0);
            record.extend_from_slice(name);
            record.push(0);
            while !record.len().is_multiple_of(4) {
                record.push(0xf0 + (4 - record.len() % 4) as u8);
            }
            record
        };
        let mut ghash_records = Vec::new();
        for kind in [0x150a, 0x1605] {
            // The short record's padding reaches 8192, while its declared
            // span ends at 8190. Only declared spans induce an offset pair.
            ghash_records.push(named_type(kind, &vec![b'x'; 8171]));
            ghash_records.push(named_type(kind, b"x"));
            for i in 0..1030 {
                ghash_records.push(named_type(kind, format!("cv_{i:04}").as_bytes()));
            }
        }
        let ghash: Vec<_> = (0..ghash_records.len() as u64)
            .flat_map(|i| ((i % 64) << 58 | i).to_le_bytes())
            .collect();
        let fallback_type = named_type(0x150a, b"fallback");
        let fallback_id = named_type(0x1605, b"fallback");
        let mut function_id = Vec::new();
        put16(&mut function_id, 14);
        put16(&mut function_id, 0x1601);
        put32(&mut function_id, 0);
        put32(&mut function_id, 0x1000);
        function_id.extend_from_slice(b"fn\0\xf1");
        let pruned_type = named_type(0x150a, b"pruned");
        let records = [
            ghash_records.iter().map(Vec::as_slice).collect::<Vec<_>>(),
            vec![&fallback_type, &fallback_id, &function_id],
            vec![&fallback_type, &pruned_type],
            vec![],
        ];
        let ghashes = [Some(ghash.as_slice()), None, None, None];
        let keep = [vec![true; ghash_records.len()], vec![true; 3], vec![true, false], vec![]];

        let serial = merge_types_ghash_with_workers(&records, &ghashes, &keep, 1);
        let parallel = merge_types_ghash_with_workers(&records, &ghashes, &keep, 4);
        assert_eq!(serial.tpi, parallel.tpi);
        assert_eq!(serial.ipi, parallel.ipi);
        assert_eq!(serial.tpi_end, parallel.tpi_end);
        assert_eq!(serial.ipi_end, parallel.ipi_end);
        assert_eq!(serial.maps, parallel.maps);
        assert_eq!(serial.function_types, parallel.function_types);
        assert_eq!(parallel.maps[1][0], parallel.maps[2][0]);
        assert_eq!(parallel.maps[2][1], (false, 0));
        assert_eq!(parallel.function_types[1].get(&0x1002), Some(&0x1000));
        for merged in [&serial, &parallel] {
            for (body, fused) in [(&merged.tpi, &merged.tpi_hash), (&merged.ipi, &merged.ipi_hash)]
            {
                let (bytes, values, pairs) = fused.as_ref().expect("aligned records fuse hashing");
                assert_eq!(fused.as_ref(), Some(&type_hash_index(body)));
                assert!(*pairs > 1);
                assert!(
                    bytes[*values..].as_chunks::<8>().0.iter().all(|pair| u32_at(pair, 4) != 8180),
                    "external padding does not induce an index pair",
                );
            }
        }

        // A record slice that actually omits the padding uses the fallback.
        let unpadded = &ghash_records[1][..10];
        let unpadded_records = [vec![unpadded]];
        let merged = merge_types_ghash_with_workers(
            &unpadded_records,
            &[Some(&ghash[..8])],
            &[vec![true]],
            1,
        );
        assert_eq!(merged.tpi, unpadded);
        assert!(merged.tpi_hash.is_none());
        assert_eq!(type_hash_index(&merged.tpi).1, 4);
    }

    #[test]
    fn fix_scope_links_body_matches_fix_scope_links() {
        let mut body = Vec::new();
        for kind in [0x1110, 0x114d, 0x1103] {
            // Twelve bytes on disk, including one byte of external padding.
            put16(&mut body, 9);
            put16(&mut body, kind);
            body.extend_from_slice(&[0xff; 8]);
        }
        for kind in [0x0006, 0x114e, 0x0006] {
            put16(&mut body, 2);
            put16(&mut body, kind);
        }
        let mut stream = vec![4, 0, 0, 0];
        stream.extend_from_slice(&body);
        fix_scope_links(&mut stream);
        fix_scope_links_body(&mut body);
        assert_eq!(body, stream[4..]);
        assert_eq!((u32_at(&body, 4), u32_at(&body, 8)), (0, 48));
        assert_eq!((u32_at(&body, 16), u32_at(&body, 20)), (4, 44));
        assert_eq!((u32_at(&body, 28), u32_at(&body, 32)), (16, 40));
    }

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
    fn the_container_uses_the_requested_block_size() {
        let block_size = 8192;
        let (file, _) = build_with_block_size(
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
            block_size,
        );
        assert!(file.starts_with(MAGIC));
        assert_eq!(u32_at(&file, 32) as usize, block_size);
        assert_eq!(u32_at(&file, 36), 2);
        let blocks = u32_at(&file, 40) as usize;
        assert_eq!(file.len(), blocks * block_size);
        let fpm = &file[2 * block_size..3 * block_size];
        assert!((0..blocks).all(|bit| fpm[bit / 8] & (1 << (bit % 8)) == 0));
        assert_ne!(fpm[blocks / 8] & (1 << (blocks % 8)), 0);
        let map = u32_at(&file, 52) as usize;
        let dir = u32_at(&file, map * block_size) as usize;
        assert_eq!(u32_at(&file, dir * block_size) as usize, FIRST_MODULE_STREAM + 3);
    }

    #[test]
    fn streams_and_directory_skip_fpm_blocks_across_intervals() {
        // Place the directory at block 32768, one block before an FPM pair.
        let stream_blocks = BLOCK * 8 - 4 - 2 * 7;
        let file = assemble_msf(&[vec![0x5a; stream_blocks * BLOCK]], BLOCK);
        let blocks = u32_at(&file, 40) as usize;
        assert!(blocks > BLOCK * 8);
        let page = |block: usize| &file[block * BLOCK..(block + 1) * BLOCK];
        let map = page(u32_at(&file, 52) as usize);
        assert_eq!(u32_at(map, 0), 32768);
        assert_eq!(u32_at(map, 4), 32771);
        let dir_size = u32_at(&file, 44) as usize;
        let mut directory = Vec::new();
        for index in 0..dir_size.div_ceil(BLOCK) {
            let block = u32_at(map, index * 4) as usize;
            assert!(!matches!(block % BLOCK, 1 | 2));
            directory.extend_from_slice(page(block));
        }
        assert_eq!(u32_at(&directory, 4) as usize, stream_blocks * BLOCK);
        for index in 0..stream_blocks {
            let block = u32_at(&directory, 8 + index * 4) as usize;
            assert!(!matches!(block % BLOCK, 1 | 2));
            assert_eq!(page(block)[0], 0x5a);
        }
        assert_eq!(u32_at(&directory, 8 + (4096 - 4) * 4), 4096);
        assert_eq!(u32_at(&directory, 8 + (4096 - 3) * 4), 4099);
        for (interval, base) in (0..blocks - 1).step_by(BLOCK).enumerate() {
            assert!(page(base + 1).iter().all(|&byte| byte == 0xff));
            let fpm = page(base + 2);
            for bit in 0..BLOCK * 8 {
                let free = fpm[bit / 8] & (1 << (bit % 8)) != 0;
                assert_eq!(free, interval * BLOCK * 8 + bit >= blocks);
            }
        }
    }

    #[test]
    fn the_file_table_lists_each_source_file_once() {
        // The DBI's file info substream: the counts, one index and one count per
        // module, an offset per file, then the names. Measured byte for byte
        // against `lld-link`'s 84 bytes in 段階4-B-xxxi.
        let mut first = sample();
        first[0].source_files = vec![Cow::Borrowed("C:\\work\\one.c")];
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
        let names = vec!["C:\\a.c"];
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
        assert_eq!(offsets[names[0]], 2, "the map says where the name is");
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

    #[test]
    fn parse_ghashes_validates_header_and_count() {
        let mut buf = Vec::new();
        put32(&mut buf, 0x0133_C9C5);
        put16(&mut buf, 0);
        put16(&mut buf, 2);
        buf.extend_from_slice(&0x1111_2222_3333_4444u64.to_le_bytes());
        buf.extend_from_slice(&0x5555_6666_7777_8888u64.to_le_bytes());
        assert_eq!(parse_ghashes(&buf, 2), Some(&buf[8..]));
        assert_eq!(parse_ghashes(&buf, 1), None, "record count mismatch must be rejected");
        assert_eq!(parse_ghashes(&buf[..7], 0), None, "short header must be rejected");

        let mut bad_magic = buf.clone();
        bad_magic[0] ^= 0xff;
        assert_eq!(parse_ghashes(&bad_magic, 2), None);

        let mut bad_alg = buf.clone();
        bad_alg[6] = 0;
        bad_alg[7] = 0;
        assert_eq!(parse_ghashes(&bad_alg, 2), None);
    }

    #[test]
    fn remap_input_ghashes_matches_the_full_merge_for_reordered_and_pruned_records() {
        let arglist = [6, 0, 0x01, 0x12, 0, 0, 0, 0]; // LF_ARGLIST
        let pointer = [10, 0, 0x02, 0x10, 0x74, 0, 0, 0, 0x0c, 0, 1, 0]; // LF_POINTER
        let type_record = |kind, first: u32, second: u32, last: &[u8]| {
            let mut body = Vec::new();
            put32(&mut body, first);
            put32(&mut body, second);
            body.extend_from_slice(last);
            let mut record = Vec::new();
            push_record(&mut record, kind, &body);
            record
        };
        let procedure = type_record(0x1008, 0x74, 0, &0x1000u32.to_le_bytes());
        let moved_procedure = type_record(0x1008, 0x74, 0, &0x1001u32.to_le_bytes());
        let func_id = type_record(0x1601, 0, 0x1002, b"f\0");
        let moved_func_id = type_record(0x1601, 0, 0x1003, b"f\0");
        let dead_id = type_record(0x1601, 0, 0x1002, b"dead\0");
        let novel_dead_id = type_record(0x1601, 0, 0x1003, b"novel_dead\0");

        // The pointer and function ID deliberately share a hash in different streams.
        let hashes: Vec<_> = [1u64, 2, 3, 2, 4].into_iter().flat_map(u64::to_le_bytes).collect();
        let changed_hashes: Vec<_> =
            [2u64, 1, 1, 3, 2, 5].into_iter().flat_map(u64::to_le_bytes).collect();
        let records = [
            vec![arglist.as_slice(), &pointer, &procedure, &func_id, &dead_id],
            vec![
                pointer.as_slice(),
                &arglist,
                &arglist,
                &moved_procedure,
                &moved_func_id,
                &novel_dead_id,
            ],
        ];
        let ghashes = [Some(hashes.as_slice()), Some(changed_hashes.as_slice())];
        let keep =
            [vec![true, true, true, true, false], vec![true, true, false, true, true, false]];
        let base = merge_types_ghash(&records[..1], &ghashes[..1], &keep[..1]);
        let index = build_type_ghash_index(&records[..1], &ghashes[..1], &keep[..1], &base.maps);
        let full = merge_types_ghash(&records, &ghashes, &keep);
        assert_eq!(base.tpi, full.tpi);
        assert_eq!(base.ipi, full.ipi);
        for (oi, input) in records.iter().enumerate() {
            let (row, function_types) =
                remap_input_ghashes(&index, input, ghashes[oi].unwrap(), &keep[oi]).unwrap();
            assert_eq!(row, full.maps[oi]);
            assert_eq!(function_types, full.function_types[oi]);
        }
        assert_eq!(
            full.maps[1],
            [
                (false, 0x1001),
                (false, 0x1000),
                (false, 0),
                (false, 0x1002),
                (true, 0x1000),
                (false, 0)
            ]
        );
        assert_eq!(full.function_types[0].get(&0x1003), Some(&0x1002));
        assert_eq!(full.function_types[1].get(&0x1004), Some(&0x1003));
        assert_eq!(full.function_types[1].len(), 1, "the novel pruned function ID was skipped");
    }

    #[test]
    fn remap_input_ghashes_rejects_new_kept_hashes_wrong_streams_and_malformed_input() {
        let arglist = [6, 0, 0x01, 0x12, 0, 0, 0, 0]; // LF_ARGLIST
        let string_id = [10, 0, 0x05, 0x16, 0, 0, 0, 0, b'a', 0, 0xf2, 0xf1]; // LF_STRING_ID
        let records = [vec![arglist.as_slice(), &string_id]];
        let tpi_hash = 1u64.to_le_bytes();
        let ipi_hash = 2u64.to_le_bytes();
        let hashes = [tpi_hash, ipi_hash].concat();
        let ghashes = [Some(hashes.as_slice())];
        let keep = [vec![true, true]];
        let base = merge_types_ghash(&records, &ghashes, &keep);
        let index = build_type_ghash_index(&records, &ghashes, &keep, &base.maps);
        let remap =
            |record: &[u8], hash: &[u8]| remap_input_ghashes(&index, &[record], hash, &[true]);

        assert_eq!(remap(&arglist, &3u64.to_le_bytes()), None, "novel hash");
        assert_eq!(remap(&arglist, &ipi_hash), None, "hash exists only in IPI");
        assert_eq!(remap(&string_id, &tpi_hash), None, "hash exists only in TPI");
        assert_eq!(remap(&arglist, &tpi_hash[..7]), None, "truncated hash");
        assert_eq!(remap(&arglist, &hashes), None, "extra hash");
        assert_eq!(remap(&arglist[..3], &tpi_hash), None, "truncated kept record");
    }

    #[test]
    fn build_type_ghash_index_keeps_the_first_mapped_index() {
        let record = [6, 0, 0x01, 0x12, 0, 0, 0, 0];
        let records = [vec![record.as_slice(); 5], vec![record.as_slice()]];
        let hashes: Vec<_> = [1u64, 1, 1, 2, 3].into_iter().flat_map(u64::to_le_bytes).collect();
        let ghashes = [Some(hashes.as_slice()), Some(&hashes[..8])];
        let keep = [vec![true, true, true, false, true], vec![true]];
        let maps = [vec![(false, 0), (false, 0x1000), (false, 0x1001), (false, 0x1002)]];
        let index = build_type_ghash_index(&records, &ghashes, &keep, &maps);
        assert_eq!(index.tpi.len(), 1);
        assert_eq!(index.tpi.get(&1), Some(&0x1000));
        assert!(index.ipi.is_empty());
    }

    #[test]
    fn merge_types_ghash_dedups_differing_local_type_indices_and_supports_mixed_fallback() {
        // Helper to build a 4-byte aligned CodeView type record.
        let make_rec = |kind: u16, payload: &[u8]| -> Vec<u8> {
            let mut body = Vec::new();
            let raw_len = 2 + payload.len();
            let padded_total = (2 + raw_len).next_multiple_of(4);
            put16(&mut body, (padded_total - 2) as u16);
            put16(&mut body, kind);
            body.extend_from_slice(payload);
            while body.len() < padded_total {
                body.push(0xf0 + (padded_total - body.len()) as u8);
            }
            body
        };
        let make_pointer = |referent: u32| -> Vec<u8> {
            let mut p = Vec::new();
            put32(&mut p, referent);
            put32(&mut p, 0x0001_000C); // 64-bit pointer attrs
            make_rec(0x1002, &p) // LF_POINTER
        };
        let make_string_id = |s: &[u8]| -> Vec<u8> {
            let mut p = Vec::new();
            put32(&mut p, 0);
            p.extend_from_slice(s);
            p.push(0);
            make_rec(0x1605, &p) // LF_STRING_ID (IPI)
        };

        // Input 0 (GHASH): [0x1000 = ptr(int32), 0x1001 = ptr(0x1000), 0x1002 = string_id("a")]
        let a0 = make_pointer(0x0074);
        let a1 = make_pointer(0x1000);
        let a2 = make_string_id(b"a");
        // Input 1 (GHASH): [0x1000 = ptr(uint32), 0x1001 = ptr(int32), 0x1002 = ptr(0x1001), 0x1003 = string_id("a")]
        // Note: `b2` is semantically identical to `a1` (int**) even though its raw
        // local referent is `0x1001` instead of `0x1000`!
        let b0 = make_pointer(0x0075);
        let b1 = make_pointer(0x0074);
        let b2 = make_pointer(0x1001);
        let b3 = make_string_id(b"a");
        // Input 2 (NO GHASH fallback): [0x1000 = ptr(int64)]
        let c0 = make_pointer(0x0076);

        let h_int_ptr = 0xaaaa_0000_0000_0001u64;
        let h_int_ptr_ptr = 0xbbbb_0000_0000_0002u64;
        let h_uint_ptr = 0xcccc_0000_0000_0003u64;
        let h_str_a = 0xdddd_0000_0000_0004u64;

        let mut gh0 = Vec::new();
        for h in [h_int_ptr, h_int_ptr_ptr, h_str_a] {
            gh0.extend_from_slice(&h.to_le_bytes());
        }
        let mut gh1 = Vec::new();
        for h in [h_uint_ptr, h_int_ptr, h_int_ptr_ptr, h_str_a] {
            gh1.extend_from_slice(&h.to_le_bytes());
        }

        let records: Vec<Vec<&[u8]>> = vec![
            vec![a0.as_slice(), a1.as_slice(), a2.as_slice()],
            vec![b0.as_slice(), b1.as_slice(), b2.as_slice(), b3.as_slice()],
            vec![c0.as_slice()],
        ];
        let ghashes: Vec<Option<&[u8]>> = vec![Some(&gh0), Some(&gh1), None];
        let keep = vec![vec![true, true, true], vec![true, true, true, true], vec![true]];

        let merged = merge_types_ghash(&records, &ghashes, &keep);
        // Unique TPI: a0 (0x1000), a1 (0x1001), b0 (0x1002), c0 (0x1003) -> 4 records!
        assert_eq!(merged.tpi_end, 0x1004);
        // Unique IPI: a2 (0x1000) -> 1 record!
        assert_eq!(merged.ipi_end, 0x1001);
        // Input 1's `b1` (int*) and `b2` (int**) must map onto Input 0's `0x1000` and `0x1001`!
        assert_eq!(merged.maps[0], vec![(false, 0x1000), (false, 0x1001), (true, 0x1000)]);
        assert_eq!(
            merged.maps[1],
            vec![(false, 0x1002), (false, 0x1000), (false, 0x1001), (true, 0x1000)]
        );
        // Fallback input 2's `c0` appended cleanly at 0x1003.
        assert_eq!(merged.maps[2], vec![(false, 0x1003)]);
        // Verify rewritten referent inside `a1` (second TPI record) points to `0x1000`.
        let second_off = a0.len();
        assert_eq!(u32_at(&merged.tpi, second_off + 4), 0x1000);

        let index = build_type_ghash_index(&records, &ghashes, &keep, &merged.maps);
        for (oi, hashes) in [gh0.as_slice(), gh1.as_slice()].into_iter().enumerate() {
            let remapped = remap_input_ghashes(&index, &records[oi], hashes, &keep[oi]);
            assert_eq!(
                remapped,
                Some((merged.maps[oi].clone(), merged.function_types[oi].clone()))
            );
        }
        let fallback_hash = xxh3::xxh3_64(&c0).to_le_bytes();
        assert_eq!(remap_input_ghashes(&index, &records[2], &fallback_hash, &keep[2]), None);
    }

    #[test]
    fn file_info_stream_deduplicates_shared_paths() {
        let mut mods = vec![sample().pop().unwrap(), sample().pop().unwrap()];
        mods[0].referenced_files =
            vec![Cow::Borrowed("C:\\src\\shared.h"), Cow::Borrowed("C:\\src\\a.cc")];
        mods[1].referenced_files =
            vec![Cow::Borrowed("C:\\src\\shared.h"), Cow::Borrowed("C:\\src\\b.cc")];
        let table = file_info_stream(&mods);
        // Header: NumModules(2) + NumSourceFiles(2) + ModIndices(4) + ModFileCounts(4) = 12 bytes
        // FileNameOffsets: 4 * 4 = 16 bytes -> NamesBuffer starts at offset 28.
        let off0 = u32_at(&table, 12);
        let off1 = u32_at(&table, 16);
        let off2 = u32_at(&table, 20);
        let off3 = u32_at(&table, 24);
        assert_eq!(off0, 0, "first path sits at offset 0");
        assert_eq!(off2, off0, "shared header reuses deduplicated NamesBuffer offset");
        assert_ne!(off1, off3);
        let names = &table[28..];
        assert!(names.starts_with(b"C:\\src\\shared.h\0C:\\src\\a.cc\0C:\\src\\b.cc\0"));
    }

    #[test]
    fn parallel_symbol_records_and_hash_index_match_serial_byte_for_byte() {
        let owned_names: Vec<Vec<u8>> = (0..5000usize)
            .map(|i| {
                if i % 7 == 0 {
                    format!("Sym_MixedCase_{i:04}_Dup{}", i % 13).into_bytes()
                } else if i % 11 == 0 {
                    format!("sym_mixedcase_{i:04}_dup{}", i % 13).into_bytes()
                } else if i % 29 == 0 {
                    // Include non-ASCII UTF-8 bytes to exercise the non-ASCII branch.
                    format!("sym_utf8_α_{i}").into_bytes()
                } else {
                    format!("?func_{i}@@YAHXZ").into_bytes()
                }
            })
            .collect();
        let publics: Vec<PublicSymbol<'_>> = owned_names
            .iter()
            .enumerate()
            .map(|(i, name)| PublicSymbol {
                name: name.as_slice(),
                section: ((i % 4) + 1) as u16,
                offset: (i as u32) * 16,
                is_function: i % 2 == 0,
            })
            .collect();
        let modules: Vec<Module<'_>> = Vec::new();

        let (rec_s, mut pub_s, mut addr_s, mut proc_s) =
            build_symbol_records(&publics, &modules, 1);
        let (rec_p, mut pub_p, mut addr_p, mut proc_p) =
            build_symbol_records(&publics, &modules, 4);
        assert_eq!(rec_s, rec_p, "S_PUB32 records must match byte-for-byte");
        assert_eq!(addr_s, addr_p, "public addresses must match");
        assert_eq!(proc_s.len(), proc_p.len());
        addr_s.sort_unstable();
        addr_p.sort_unstable();
        assert_eq!(addr_s, addr_p);

        let hash_s = symbol_hash_index(&mut pub_s);
        let hash_p = symbol_hash_index_parallel(&mut pub_p, 4);
        assert_eq!(hash_s, hash_p, "GSI/PSI hash index must match serial byte-for-byte");
        let _ = (&mut proc_s, &mut proc_p);
    }

    #[test]
    fn graph_aware_unhashed_merge_prevents_local_index_collision_and_dedups_structural_twins() {
        let make_rec = |kind: u16, payload: &[u8]| -> Vec<u8> {
            let mut body = Vec::new();
            let raw_len = 2 + payload.len();
            let padded_total = (2 + raw_len).next_multiple_of(4);
            put16(&mut body, (padded_total - 2) as u16);
            put16(&mut body, kind);
            body.extend_from_slice(payload);
            while body.len() < padded_total {
                body.push(0xf0 + (padded_total - body.len()) as u8);
            }
            body
        };
        let make_ptr = |referent: u32| -> Vec<u8> {
            let mut p = Vec::new();
            put32(&mut p, referent);
            put32(&mut p, 0x0001_000C);
            make_rec(0x1002, &p)
        };
        // Object 0: 0x1000 = ptr(int32), 0x1001 = ptr(0x1000) [= int**]
        let a0 = make_ptr(0x0074);
        let a1 = make_ptr(0x1000);
        // Object 1: 0x1000 = ptr(uint32), 0x1001 = ptr(0x1000) [= uint**, SAME raw bytes as a1!],
        //           0x1002 = ptr(int32), 0x1003 = ptr(0x1002) [= int**, DIFFERENT local index from a1!]
        let b0 = make_ptr(0x0075);
        let b1 = make_ptr(0x1000);
        let b2 = make_ptr(0x0074);
        let b3 = make_ptr(0x1002);
        assert_eq!(a1, b1, "raw bytes collide across distinct local referents");
        assert_ne!(a1, b3, "raw bytes differ for structurally identical int**");

        let records = vec![vec![a0.as_slice(), a1.as_slice()], vec![b0.as_slice(), b1.as_slice(), b2.as_slice(), b3.as_slice()]];
        let ghashes: Vec<Option<&[u8]>> = vec![None, None];
        let keep = vec![vec![true; 2], vec![true; 4]];

        let serial = merge_types_ghash_with_workers(&records, &ghashes, &keep, 1);
        let parallel = merge_types_ghash_with_workers(&records, &ghashes, &keep, 4);
        assert_eq!(serial.tpi, parallel.tpi);
        assert_eq!(serial.maps, parallel.maps);
        // Must have exactly 4 distinct TPI records: int*, int**, uint*, uint**
        assert_eq!(serial.tpi_end, 0x1004);
        // a1 (int**) and b1 (uint**) MUST NOT collide despite identical raw bytes!
        assert_ne!(serial.maps[0][1], serial.maps[1][1]);
        // a1 (int**) and b3 (int**) MUST deduplicate despite differing local indices!
        assert_eq!(serial.maps[0][1], serial.maps[1][3]);
        // a0 (int*) and b2 (int*) MUST deduplicate!
        assert_eq!(serial.maps[0][0], serial.maps[1][2]);
        // Fused TPI hash index must be populated and match type_hash_index.
        assert_eq!(serial.tpi_hash.as_ref(), Some(&type_hash_index(&serial.tpi)));
    }
}
