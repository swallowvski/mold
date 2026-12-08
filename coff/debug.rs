//! CodeView records, PDB input streams, and the PE debug directory.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use crate::cache::{DaemonState, TargetKey};
use crate::coff::*;
use crate::context::Link;
use crate::hash::FastMap;
use crate::input_files::Input;
use crate::layout::{name_base, section_bytes_mut};
use crate::parallel::{configured_threads, par_inputs, parallel_map};
use crate::{pdb, reader, writer};

/// `MOLD_PDB_PARTS=1` reports how much of the two type streams the emitted
/// symbol records could reach. Every four-byte word inside the index range is
/// taken as a possible citation, so the reachable set is deliberately larger
/// than the true one and the bytes reported as unreachable are a lower bound
/// on what pruning could save (段階4-TPISIZE5).
pub(crate) fn report_type_reach(types: &pdb::TypeStreams, modules: &[pdb::Module<'_>]) {
    if std::env::var_os("MOLD_PDB_PARTS").is_none() {
        return;
    }
    // (index, start, end) for every record of a stream body.
    let table = |body: &[u8]| -> Vec<(u32, usize, usize)> {
        let mut out = Vec::new();
        let mut at = 0;
        let mut index = 0x1000u32;
        while at + 4 <= body.len() {
            let len = u16::from_le_bytes([body[at], body[at + 1]]) as usize;
            if len < 2 || at + 2 + len > body.len() {
                break;
            }
            out.push((index, at, at + 2 + len));
            index += 1;
            at = (at + 2 + len + 3) & !3;
        }
        out
    };
    let tpi = table(&types.tpi);
    let ipi = table(&types.ipi);
    let high = |table: &[(u32, usize, usize)]| table.last().map_or(0x1000, |last| last.0 + 1);

    let mut reached: HashSet<(bool, u32)> = HashSet::new();
    let mut queue: Vec<(bool, u32)> = Vec::new();
    let add = |queue: &mut Vec<(bool, u32)>, reached: &mut HashSet<(bool, u32)>, cite| {
        if reached.insert(cite) {
            queue.push(cite);
        }
    };
    for module in modules {
        // A module's symbols are a plain run of records rather than a CodeView
        // section, so every word of them is offered as a possible citation.
        for word in module.symbols.as_chunks::<4>().0 {
            let value = u32::from_le_bytes(*word);
            if value >= 0x1000 && value < high(&tpi) {
                add(&mut queue, &mut reached, (false, value));
            }
            if value >= 0x1000 && value < high(&ipi) {
                add(&mut queue, &mut reached, (true, value));
            }
        }
    }
    while let Some((ipi_side, index)) = queue.pop() {
        let table = if ipi_side { &ipi } else { &tpi };
        let Some(&(_, start, end)) = table.iter().find(|entry| entry.0 == index) else {
            continue;
        };
        let body = if ipi_side { &types.ipi } else { &types.tpi };
        for word in body[start..end].as_chunks::<4>().0 {
            let value = u32::from_le_bytes(*word);
            if value >= 0x1000 && value < high(&tpi) {
                add(&mut queue, &mut reached, (false, value));
            }
            if value >= 0x1000 && value < high(&ipi) {
                add(&mut queue, &mut reached, (true, value));
            }
        }
    }
    let summary = |table: &[(u32, usize, usize)], ipi_side: bool| -> (usize, usize, usize, usize) {
        let mut bytes_all = 0;
        let mut bytes_unreached = 0;
        let mut count_unreached = 0;
        for (index, start, end) in table {
            bytes_all += end - start;
            if !reached.contains(&(ipi_side, *index)) {
                bytes_unreached += end - start;
                count_unreached += 1;
            }
        }
        (table.len(), bytes_all, count_unreached, bytes_unreached)
    };
    let (tpi_records, tpi_bytes, tpi_free, tpi_free_bytes) = summary(&tpi, false);
    let (ipi_records, ipi_bytes, ipi_free, ipi_free_bytes) = summary(&ipi, true);
    mold_common::notice!(
        "mold-link: types reach: symbol bytes {}; tpi {}/{} records unreachable, {} of {} B; ipi \
         {}/{} records unreachable, {} of {} B",
        modules.iter().map(|module| module.symbols.len()).sum::<usize>(),
        tpi_free,
        tpi_records,
        tpi_free_bytes,
        tpi_bytes,
        ipi_free,
        ipi_records,
        ipi_free_bytes,
        ipi_bytes,
    );
}

/// Where the debug directory entries and their payloads were put.
pub(crate) struct DebugRecord {
    pub(crate) section: usize,
    pub(crate) entry: usize,
    pub(crate) dir_size: usize,
    /// `(payload_offset_in_section, padded_payload_size)` for CodeView RSDS.
    pub(crate) codeview: Option<(usize, usize)>,
    /// `payload_offset_in_section` for the 4-byte `ExDllCharacteristics` flags.
    pub(crate) cet_compat: Option<usize>,
}

pub(crate) struct DebugChunk {
    pub(crate) bytes: Vec<u8>,
    pub(crate) dir_size: usize,
    /// `(offset_from_chunk_start, padded_size)` for CodeView RSDS.
    pub(crate) codeview: Option<(usize, usize)>,
    /// `offset_from_chunk_start` for the 4-byte `ExDllCharacteristics` payload.
    pub(crate) cet_compat: Option<usize>,
}

pub(crate) fn expand_pdb_alt_path(alt: &str, pdb: &str) -> String {
    const TOKEN: &str = "%_pdb%";
    let basename = Path::new(pdb).file_name().and_then(|name| name.to_str()).unwrap_or(pdb);
    let mut expanded = String::with_capacity(alt.len());
    let mut start = 0;
    for (index, _) in alt.to_ascii_lowercase().match_indices(TOKEN) {
        expanded.push_str(&alt[start..index]);
        expanded.push_str(basename);
        start = index + TOKEN.len();
    }
    expanded.push_str(&alt[start..]);
    expanded
}

/// The bytes of the debug directory entry and the CodeView record it names.
/// `lld-link`'s `createMiscChunks` puts these at the **front** of `.rdata`,
/// ahead of every input piece (measured: the entry at 0002:0000, the record at
/// 0002:0028, and the object's own `.xdata` right behind them), so `layout`
/// writes them before the pieces and each piece is aligned against them the way
/// it is aligned against its neighbours. Rounding a later insert instead -- the
/// shape this had before -- left the input ranges further along than
/// `lld-link`'s and needed a 16-byte pad to keep a Rust image running
/// (段階4-B-MISC).
///
/// The two address fields stay zero until the placement is known, and the GUID
/// stays zero until the PDB is built. The returned length is what the CodeView
/// record occupies once padded to four bytes -- what the DBI's contribution row
/// states (measured: a 91-byte record for a 66-character path reads as 92).
pub(crate) fn debug_chunk_bytes(pdb: Option<&str>, cet_compat: bool) -> DebugChunk {
    let entry_count = usize::from(pdb.is_some()) + usize::from(cet_compat);
    let dir_size = entry_count * 28;
    let mut body = Vec::new();
    let push_entry = |buf: &mut Vec<u8>, kind: u32, size: u32| {
        buf.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
        buf.extend_from_slice(&0u32.to_le_bytes()); // TimeDateStamp
        buf.extend_from_slice(&0u16.to_le_bytes()); // MajorVersion
        buf.extend_from_slice(&0u16.to_le_bytes()); // MinorVersion
        buf.extend_from_slice(&kind.to_le_bytes()); // Type
        buf.extend_from_slice(&size.to_le_bytes()); // SizeOfData
        buf.extend_from_slice(&[0; 8]); // AddressOfRawData, PointerToRawData
    };
    if let Some(pdb) = pdb {
        let record_size = 4 + 4 + 16 + pdb.len() + 1;
        push_entry(&mut body, IMAGE_DEBUG_TYPE_CODEVIEW, record_size as u32);
    }
    if cet_compat {
        push_entry(&mut body, IMAGE_DEBUG_TYPE_EX_DLLCHARACTERISTICS, 4);
    }
    let codeview = pdb.map(|pdb| {
        let offset = body.len();
        let record_size = 4 + 4 + 16 + pdb.len() + 1;
        // CodeView PDB70: signature, GUID, age, then the NUL-terminated PDB path.
        body.extend_from_slice(b"RSDS");
        body.extend_from_slice(&[0; 16]);
        body.extend_from_slice(&1u32.to_le_bytes());
        body.extend_from_slice(pdb.as_bytes());
        body.push(0);
        (offset, record_size.next_multiple_of(4))
    });
    let cet_offset = cet_compat.then(|| {
        // Align the 4-byte ExDllCharacteristics payload after any CodeView record.
        body.resize(body.len().next_multiple_of(4), 0);
        let offset = body.len();
        body.extend_from_slice(&IMAGE_DLLCHARACTERISTICS_EX_CET_COMPAT.to_le_bytes());
        offset
    });
    DebugChunk { bytes: body, dir_size, codeview, cet_compat: cet_offset }
}

/// Writes each debug directory entry's payload RVA and file offset now that
/// placement is known.
pub(crate) fn patch_debug_record(
    image: &mut [u8],
    sections: &[writer::OutputSection],
    debug: &DebugRecord,
) {
    let (sec_rva, sec_file_off) = {
        let section = &sections[debug.section];
        (section.rva, section.file_offset)
    };
    let contents = section_bytes_mut(image, &sections[debug.section]);
    let mut slot = debug.entry;
    if let Some((record, _)) = debug.codeview {
        let rva = sec_rva + record as u32;
        let offset = sec_file_off + record as u32;
        contents[slot + 20..slot + 24].copy_from_slice(&rva.to_le_bytes());
        contents[slot + 24..slot + 28].copy_from_slice(&offset.to_le_bytes());
        slot += 28;
    }
    if let Some(cet_offset) = debug.cet_compat {
        let rva = sec_rva + cet_offset as u32;
        let offset = sec_file_off + cet_offset as u32;
        contents[slot + 20..slot + 24].copy_from_slice(&rva.to_le_bytes());
        contents[slot + 24..slot + 28].copy_from_slice(&offset.to_le_bytes());
    }
}

/// The PDB names every input that put bytes in the image, together with the
/// ranges each one holds -- the same pairs the map lists, shaped the way the
/// DBI stream wants them.
/// The image's section table as written, which the PDB keeps a copy of: the
/// docs call `DbgStreamArray[5]` "a dump of all section headers from the
/// original executable", and `llvm-pdbutil dump --section-contribs` reads the
/// section names from it. Taken from the bytes already built, so it cannot
/// drift from what the file holds.
pub(crate) fn image_section_table(image: &[u8]) -> Vec<u8> {
    if image.len() < 0x40 {
        return Vec::new();
    }
    let lfanew = u32::from_le_bytes([image[0x3c], image[0x3d], image[0x3e], image[0x3f]]) as usize;
    if lfanew + 24 + 40 > image.len() {
        return Vec::new();
    }
    let count = u16::from_le_bytes([image[lfanew + 6], image[lfanew + 7]]) as usize;
    let optional = u16::from_le_bytes([image[lfanew + 20], image[lfanew + 21]]) as usize;
    let table = lfanew + 24 + optional;
    if table + count * 40 > image.len() {
        return Vec::new();
    }
    image[table..table + count * 40].to_vec()
}

/// Looks up the copied record covering `offset` in a sorted `RecordMap` slice.
#[inline]
fn find_record_map(maps: &[pdb::RecordMap], offset: usize) -> Option<&pdb::RecordMap> {
    let idx = maps.partition_point(|m| m.from + m.len <= offset);
    let m = maps.get(idx)?;
    (offset >= m.from && offset < m.from + m.len).then_some(m)
}

#[inline]
fn relocs_in_range(
    relocs: &[crate::coff::Relocation],
    sorted: bool,
    lo: usize,
    hi: usize,
) -> &[crate::coff::Relocation] {
    if !sorted {
        return relocs;
    }
    let start = relocs.partition_point(|r| (r.virtual_address.get() as usize) < lo);
    let end = start + relocs[start..].partition_point(|r| (r.virtual_address.get() as usize) < hi);
    &relocs[start..end]
}

#[inline]
fn sym_by_pos<'a>(
    input: &'a Input<'a>,
    sym_pos: &[u32],
    record_idx: usize,
) -> Option<&'a reader::Symbol<'a>> {
    let pos = *sym_pos.get(record_idx)?;
    (pos != u32::MAX).then(|| &input.object.symbols[pos as usize])
}

#[allow(clippy::too_many_arguments)]
/// The symbol records an input's CodeView section carries: the contents of the
/// subsections that hold symbol records, in the order the object holds them.
/// Their relocations are not applied yet, so the values inside still name the
/// input's own sections (段階4-B-xxii stops there; `link/tests/pdbfile.rs`
/// prints what `lld-link` puts in the same fields).
///
/// Only the layout `clang -g` and `cl /Z7` write is understood: subsection
/// headers follow one another from the offset named first, each ending on a
/// 4-byte boundary. An input whose section does not fit that shape is left with
/// the module stream we write ourselves rather than failing the link -- the
/// import stubs of `msvcrt.lib`, whose 70-byte `.debug$S` is no chain at all,
/// take that path (measured in 段階4-B-xxiii).
fn cv_symbol_records(
    link: &Link<'_>,
    oi: usize,
    input: &Input<'_>,
    sym_pos: &[u32],
    debug_s: &[(&reader::Section<'_>, Vec<pdb::Subsection<'_>>, bool)],
    preparsed: Option<&PreparsedDebugS>,
    types: &ResolvedTypeStreams,
    sec_rows: &[u16],
) -> Vec<u8> {
    let mut out = Vec::new();
    for (ds_idx, (section, subs, relocs_sorted)) in debug_s.iter().enumerate() {
        let mut sym_sub_idx = 0usize;
        for sub in subs.iter().filter(|sub| sub.kind == crate::coff::CV_SECTION_SYMBOL_RECORDS) {
            let cached_dead = preparsed
                .and_then(|p| p.dead_spans.get(ds_idx))
                .and_then(|v| v.get(sym_sub_idx))
                .map(Vec::as_slice);
            sym_sub_idx += 1;
            let computed_dead;
            let dead = match cached_dead {
                Some(spans) => spans,
                None => {
                    computed_dead = dead_procedure_spans(
                        link,
                        oi,
                        input,
                        sym_pos,
                        section,
                        *relocs_sorted,
                        sub.offset,
                        sub.bytes,
                    );
                    &computed_dead
                }
            };
            let Some(maps) = pdb::copy_records_with_types(
                &mut out,
                sub.bytes,
                types.function_types_for(oi),
                dead,
            ) else {
                return Vec::new();
            };
            let sub_end = sub.offset + sub.bytes.len();
            let rels = relocs_in_range(section.relocations, *relocs_sorted, sub.offset, sub_end);
            for reloc in rels {
                let at = reloc.virtual_address.get() as usize;
                if at < sub.offset || at >= sub_end {
                    continue;
                }
                let inside = at - sub.offset;
                let Some(map) = find_record_map(&maps, inside) else {
                    continue;
                };
                let dest = map.to + (inside - map.from);
                let Some(symbol) =
                    sym_by_pos(input, sym_pos, reloc.symbol_table_index.get() as usize)
                else {
                    continue;
                };
                let number = symbol.record.section_number.get();
                if number == 0 {
                    continue;
                }
                let Some(Some((gi, offset))) = link.placed[oi].get(number as usize - 1).copied()
                else {
                    continue;
                };
                let additive = pdb::defrange_needs_placement(map.kind);
                let in_section = offset as u32 + symbol.record.value.get();
                match reloc.symbol_type.get() {
                    crate::coff::IMAGE_REL_AMD64_SECREL if dest + 4 <= out.len() => {
                        let current = u32::from_le_bytes(out[dest..dest + 4].try_into().unwrap());
                        let value =
                            if additive { current.wrapping_add(offset as u32) } else { in_section };
                        out[dest..dest + 4].copy_from_slice(&value.to_le_bytes());
                    }
                    crate::coff::IMAGE_REL_AMD64_SECTION if dest + 2 <= out.len() => {
                        out[dest..dest + 2].copy_from_slice(&sec_rows[gi].to_le_bytes());
                    }
                    _ => {}
                }
            }
        }
    }
    if let Some(map) = types.map_for(oi) {
        pdb::remap_type_indices(&mut out, map);
    }
    out
}

/// The spans of procedure records whose code never reached the image.
#[allow(clippy::too_many_arguments)]
fn dead_procedure_spans(
    link: &Link<'_>,
    oi: usize,
    input: &Input<'_>,
    sym_pos: &[u32],
    section: &reader::Section<'_>,
    relocs_sorted: bool,
    sub_start: usize,
    bytes: &[u8],
) -> Vec<std::ops::Range<usize>> {
    // S_GPROC32_ID, S_LPROC32_ID, S_GPROC32, S_LPROC32 open a procedure scope;
    // S_THUNK32, S_BLOCK32, S_WITH32, S_SEPCODE open nested S_END-closed scopes
    // so their S_END does not close an enclosing procedure early.
    const PROC_OPEN: [u16; 4] = [0x1147, 0x1146, 0x1110, 0x110f];
    const NESTED_OPEN: [u16; 4] = [0x1102, 0x1103, 0x1104, 0x1132];
    const CLOSE: [u16; 2] = [0x114F, 0x0006];
    let mut spans = Vec::new();
    let mut stack: Vec<Option<(usize, bool)>> = Vec::new();
    let sub_rels =
        relocs_in_range(section.relocations, relocs_sorted, sub_start, sub_start + bytes.len());
    let mut rel_cursor = 0usize;
    let mut at = 0usize;
    while at + 4 <= bytes.len() {
        let len = u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
        let whole = 2 + len;
        if whole < 4 || at + whole > bytes.len() {
            break;
        }
        let kind = u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]);
        if PROC_OPEN.contains(&kind) {
            let lo = sub_start + at;
            let hi = lo + whole;
            let placed = if relocs_sorted {
                while rel_cursor < sub_rels.len()
                    && (sub_rels[rel_cursor].virtual_address.get() as usize) < lo
                {
                    rel_cursor += 1;
                }
                let mut end = rel_cursor;
                while end < sub_rels.len() && (sub_rels[end].virtual_address.get() as usize) < hi {
                    end += 1;
                }
                procedure_is_placed_slice(
                    link,
                    oi,
                    input,
                    sym_pos,
                    &sub_rels[rel_cursor..end],
                    lo,
                    hi,
                )
            } else {
                procedure_is_placed_slice(link, oi, input, sym_pos, sub_rels, lo, hi)
            };
            stack.push(Some((at, placed)));
        } else if NESTED_OPEN.contains(&kind) {
            stack.push(None);
        } else if CLOSE.contains(&kind)
            && let Some(Some((start, false))) = stack.pop()
        {
            spans.push(start..at + whole);
        }
        at += whole;
    }
    spans
}

/// Whether a procedure record's own address relocation names placed code. A
/// record with no such relocation is kept: there is nothing to judge it by.
fn procedure_is_placed_slice(
    link: &Link<'_>,
    oi: usize,
    input: &Input<'_>,
    sym_pos: &[u32],
    relocs: &[crate::coff::Relocation],
    lo: usize,
    hi: usize,
) -> bool {
    let mut judged = false;
    for reloc in relocs {
        let site = reloc.virtual_address.get() as usize;
        if site < lo || site >= hi {
            continue;
        }
        if reloc.symbol_type.get() != crate::coff::IMAGE_REL_AMD64_SECREL {
            continue;
        }
        let Some(symbol) = sym_by_pos(input, sym_pos, reloc.symbol_table_index.get() as usize)
        else {
            continue;
        };
        judged = true;
        let number = symbol.record.section_number.get();
        if number == 0 {
            continue;
        }
        if link.placed[oi].get(number as usize - 1).is_some_and(Option::is_some) {
            return true;
        }
    }
    !judged
}

/// The line-carrying subsections of an input's CodeView, copied with their
/// framing for the tail of its module stream (段階4-B-xxviii).
fn cv_line_sections(
    link: &Link<'_>,
    oi: usize,
    input: &Input<'_>,
    sym_pos: &[u32],
    debug_s: &[(&reader::Section<'_>, Vec<pdb::Subsection<'_>>, bool)],
    sec_rows: &[u16],
) -> Vec<u8> {
    let mut out = Vec::new();
    for (section, subs, _relocs_sorted) in debug_s {
        let maps = pdb::copy_line_sections_from_subs(subs, &mut out);
        if maps.is_empty() {
            continue;
        }
        for reloc in section.relocations {
            let at = reloc.virtual_address.get() as usize;
            let Some(map) = find_record_map(&maps, at) else {
                continue;
            };
            let dest = map.to + (at - map.from);
            let Some(symbol) = sym_by_pos(input, sym_pos, reloc.symbol_table_index.get() as usize)
            else {
                continue;
            };
            let number = symbol.record.section_number.get();
            if number == 0 {
                continue;
            }
            let Some(Some((gi, offset))) = link.placed[oi].get(number as usize - 1).copied() else {
                continue;
            };
            let in_section = offset as u32 + symbol.record.value.get();
            match reloc.symbol_type.get() {
                crate::coff::IMAGE_REL_AMD64_SECREL if dest + 4 <= out.len() => {
                    out[dest..dest + 4].copy_from_slice(&in_section.to_le_bytes());
                }
                crate::coff::IMAGE_REL_AMD64_SECTION if dest + 2 <= out.len() => {
                    out[dest..dest + 2].copy_from_slice(&sec_rows[gi].to_le_bytes());
                }
                _ => {}
            }
        }
    }
    out
}

type InputTypeMap = (Vec<(bool, u32)>, pdb::FastMap<u32, u32>);

#[derive(Default)]
struct PreparsedDebugS {
    relocs_sorted: Vec<bool>,
    dead_spans: Vec<Vec<Vec<std::ops::Range<usize>>>>,
}

#[derive(Default)]
pub(crate) struct ResolvedTypeStreams {
    types: Arc<pdb::TypeStreams>,
    map_overrides: FastMap<usize, InputTypeMap>,
    preparsed_debug_s: Vec<Option<PreparsedDebugS>>,
}

impl ResolvedTypeStreams {
    pub(crate) fn streams(&self) -> &pdb::TypeStreams {
        &self.types
    }

    fn map_for(&self, oi: usize) -> Option<&[(bool, u32)]> {
        if let Some((row, _)) = self.map_overrides.get(&oi) {
            return Some(row);
        }
        self.types.maps.get(oi).map(Vec::as_slice)
    }

    fn function_types_for(&self, oi: usize) -> Option<&pdb::FastMap<u32, u32>> {
        if let Some((_, function_types)) = self.map_overrides.get(&oi) {
            return Some(function_types);
        }
        self.types.function_types.get(oi)
    }
}

pub(crate) struct CachedTypeMerge {
    types: Arc<pdb::TypeStreams>,
    input_type_hashes: Vec<u64>,
    ghash_index: Option<pdb::TypeGhashIndex>,
}

impl CachedTypeMerge {
    fn resolve(&self, link: &Link<'_>, hashes: &[u64]) -> Option<ResolvedTypeStreams> {
        if hashes.len() != self.input_type_hashes.len() {
            return None;
        }
        let mut map_overrides = FastMap::default();
        for (oi, (current, base)) in hashes.iter().zip(&self.input_type_hashes).enumerate() {
            if current == base {
                continue;
            }
            if map_overrides.len() == 64 {
                return None;
            }
            let index = self.ghash_index.as_ref()?;
            let types = link.inputs[oi].cached.as_ref()?.debug_types.get()?;
            let row =
                pdb::remap_input_ghashes(index, &types.records, types.ghashes?, &types.reached)?;
            map_overrides.insert(oi, row);
        }
        Some(ResolvedTypeStreams {
            types: self.types.clone(),
            map_overrides,
            preparsed_debug_s: Vec::new(),
        })
    }
}

/// The merged type and id streams for the whole link, built from every input's
/// `.debug$T` (段階4-B-xxxiii). An object cites its own type indices; the PDB
/// cites indices in these merged streams, so the map below rewrites the records
/// as they are copied.
pub(crate) fn type_streams(
    link: &Link<'_>,
    target_key: Option<&TargetKey>,
    mut daemon: Option<&mut DaemonState>,
) -> ResolvedTypeStreams {
    // The bodies are held back: an object's type records cite each other by the
    // object's own numbers (measured: `LF_BUILDINFO` lists the id records as
    // 0x1006…0x100a), and writing the records without rewriting those interior
    // indices made `llvm-pdbutil dump --symbols` crash with an access violation
    // even with the line subsections still withheld. The parse, the split and
    // the map are in place and covered by unit tests; rewriting the interior
    // indices is 段階4-B-xxxiv (段階4-B-xxxiii).
    const TYPES: bool = true;
    if !TYPES {
        return Default::default();
    }
    let mut input_type_hashes = None;
    if let (Some(key), Some(daemon)) = (target_key, daemon.as_deref_mut())
        && std::env::var_os("MOLD_NO_TYPE_CACHE").is_none()
    {
        input_type_hashes = par_inputs(link.inputs.len(), |oi| {
            link.inputs[oi].cached.as_ref().map(|object| object.read_debug_types().type_hash)
        })
        .into_iter()
        .collect::<Option<Vec<_>>>();
        if let (Some(cached), Some(hashes)) =
            (&daemon.target_cache[key].type_merge, &input_type_hashes)
            && let Some(resolved) = cached.resolve(link, hashes)
        {
            daemon.stats.type_merge_skips += 1;
            return resolved;
        }
    }

    let per_input = par_inputs(link.inputs.len(), |oi| {
        let input = &link.inputs[oi];
        if let Some(cached) = &input.cached {
            let types = cached.read_debug_types();
            (types.records.clone(), types.ghashes, types.reached.clone(), None)
        } else {
            read_debug_types_for_link(link, oi)
        }
    });
    let mut records: Vec<Vec<&[u8]>> = Vec::with_capacity(per_input.len());
    let mut ghashes: Vec<Option<&[u8]>> = Vec::with_capacity(per_input.len());
    let mut keep_flags: Vec<Vec<bool>> = Vec::with_capacity(per_input.len());
    let mut preparsed_debug_s: Vec<Option<PreparsedDebugS>> = Vec::with_capacity(per_input.len());
    for (list, ghash, reached, preparsed) in per_input {
        records.push(list);
        ghashes.push(ghash);
        keep_flags.push(reached);
        preparsed_debug_s.push(preparsed);
    }
    let types = Arc::new(pdb::merge_types_ghash(&records, &ghashes, &keep_flags));
    if let Some(daemon) = daemon {
        if let (Some(key), Some(input_type_hashes)) = (target_key, input_type_hashes) {
            let ghash_index = ghashes
                .iter()
                .any(Option::is_some)
                .then(|| pdb::build_type_ghash_index(&records, &ghashes, &keep_flags, &types.maps));
            let merged = CachedTypeMerge { types: types.clone(), input_type_hashes, ghash_index };
            if let Some(old) = daemon.target_cache.get_mut(key).unwrap().type_merge.replace(merged)
            {
                daemon.defer_drop(old);
            }
        }
        daemon.defer_drop(keep_flags);
    } else {
        std::mem::forget(records);
        std::mem::forget(keep_flags);
    }
    ResolvedTypeStreams { types, map_overrides: FastMap::default(), preparsed_debug_s }
}

pub(crate) type DebugTypes<'a> = (Vec<&'a [u8]>, Option<&'a [u8]>, Vec<bool>);

pub(crate) fn read_debug_types<'a>(object: &reader::Object<'a>) -> DebugTypes<'a> {
    let (list, ghash, reached, _) = read_debug_types_inner(object, None);
    (list, ghash, reached)
}

fn read_debug_types_for_link<'a>(
    link: &Link<'a>,
    oi: usize,
) -> (Vec<&'a [u8]>, Option<&'a [u8]>, Vec<bool>, Option<PreparsedDebugS>) {
    read_debug_types_inner(&link.inputs[oi].object, Some((link, oi)))
}

fn read_debug_types_inner<'a>(
    object: &reader::Object<'a>,
    live_ctx: Option<(&Link<'a>, usize)>,
) -> (Vec<&'a [u8]>, Option<&'a [u8]>, Vec<bool>, Option<PreparsedDebugS>) {
    let mut t_secs = 0usize;
    let mut h_sec: Option<&[u8]> = None;
    let mut h_secs = 0usize;
    let mut list: Vec<&[u8]> = Vec::new();
    for sec in &object.sections {
        if sec.name == b".debug$T" {
            t_secs += 1;
            if let Ok(recs) = pdb::type_records(sec.contents) {
                list.extend(recs);
            }
        } else if sec.name == b".debug$H" {
            h_secs += 1;
            h_sec = Some(sec.contents);
        }
    }
    let ghash = if t_secs == 1 && h_secs == 1 {
        h_sec.and_then(|bytes| pdb::parse_ghashes(bytes, list.len()))
    } else {
        None
    };
    if list.is_empty() {
        return (list, ghash, Vec::new(), None);
    }
    let mut reached = vec![false; list.len()];
    let mut queue: Vec<usize> = Vec::new();
    let offer = |value: u32, queue: &mut Vec<usize>, reached: &mut Vec<bool>| {
        if value < 0x1000 {
            return;
        }
        let position = value as usize - 0x1000;
        if position < list.len() && !reached[position] {
            reached[position] = true;
            queue.push(position);
        }
    };
    let scan_records = |mut bytes: &[u8],
                        mut dead: &[std::ops::Range<usize>],
                        queue: &mut Vec<usize>,
                        reached: &mut Vec<bool>| {
        let end = bytes.len();
        while let Some(header) = bytes.first_chunk::<4>() {
            let whole = 2 + u16::from_le_bytes([header[0], header[1]]) as usize;
            let (record, rest) = match bytes.split_at_checked(whole) {
                Some((record, rest)) if whole >= 4 => {
                    let at = end - bytes.len();
                    while let Some((span, next)) = dead.split_first() {
                        if span.end > at {
                            break;
                        }
                        dead = next;
                    }
                    if let Some(span) = dead.first()
                        && span.start <= at
                    {
                        let skip = (span.end - at).max(whole).min(bytes.len());
                        bytes = &bytes[skip..];
                        continue;
                    }
                    (record, rest)
                }
                // Keep scanning the remainder of a malformed subsection.
                _ => (bytes, &[][..]),
            };
            for word in record.as_chunks::<4>().0 {
                offer(u32::from_le_bytes(*word), queue, reached);
            }
            bytes = rest;
        }
    };
    let mut preparsed = live_ctx.map(|_| PreparsedDebugS::default());
    for section in object.sections.iter().filter(|sec| sec.name == b".debug$S") {
        let Ok(subs) = pdb::subsections(section.contents) else {
            if let Some(p) = &mut preparsed {
                p.relocs_sorted.push(true);
                p.dead_spans.push(Vec::new());
            }
            continue;
        };
        let relocs_sorted = if live_ctx.is_some() {
            section
                .relocations
                .windows(2)
                .all(|w| w[0].virtual_address.get() <= w[1].virtual_address.get())
        } else {
            false
        };
        let mut sec_dead_spans = Vec::new();
        for sub in subs.into_iter().filter(|sub| sub.kind == crate::coff::CV_SECTION_SYMBOL_RECORDS)
        {
            if let Some((link, oi)) = live_ctx {
                let input = &link.inputs[oi];
                let dead = dead_procedure_spans(
                    link,
                    oi,
                    input,
                    &input.object.sym_index_to_pos,
                    section,
                    relocs_sorted,
                    sub.offset,
                    sub.bytes,
                );
                scan_records(sub.bytes, &dead, &mut queue, &mut reached);
                sec_dead_spans.push(dead);
            } else {
                scan_records(sub.bytes, &[], &mut queue, &mut reached);
            }
        }
        if let Some(p) = &mut preparsed {
            p.relocs_sorted.push(relocs_sorted);
            p.dead_spans.push(sec_dead_spans);
        }
    }
    while let Some(position) = queue.pop() {
        let rec = list[position];
        pdb::visit_type_refs(rec, |at, _want_ipi| {
            if at + 4 <= rec.len() {
                let value = u32::from_le_bytes([rec[at], rec[at + 1], rec[at + 2], rec[at + 3]]);
                offer(value, &mut queue, &mut reached);
            }
        });
    }
    (list, ghash, reached, preparsed)
}

/// The byte groups inside each image section, named after the input sections
/// that produced them. The linker's own ranges are left out, as `lld-link`
/// leaves them (段階4-B-xxxv).
fn collect_group_chunk<'a>(
    link: &Link<'a>,
    sec_rows: &[u16],
    lo: usize,
    hi: usize,
) -> FastMap<(u16, &'a [u8], u32), (u32, u32)> {
    let mut local: FastMap<(u16, &'a [u8], u32), (u32, u32)> = FastMap::default();
    for (rel_oi, input) in link.inputs[lo..hi].iter().enumerate() {
        let oi = lo + rel_oi;
        for (si, sec) in input.object.sections.iter().enumerate() {
            let Some((gi, offset)) = link.placed[oi][si] else {
                continue;
            };
            if sec.name.starts_with(b".debug$") || sec.contents.is_empty() {
                continue;
            }
            let key = (sec_rows[gi], name_base(sec.name), sec.record.characteristics.get());
            let off = offset as u32;
            let len = sec.contents.len() as u32;
            local
                .entry(key)
                .and_modify(|(min_off, total_len)| {
                    *min_off = (*min_off).min(off);
                    *total_len += len;
                })
                .or_insert((off, len));
        }
    }
    local
}

pub(crate) fn pdb_groups<'a>(
    link: &Link<'a>,
    sections: &[writer::OutputSection],
) -> Vec<pdb::Group> {
    let mut sec_rows: Vec<u16> = Vec::with_capacity(sections.len());
    let mut row = 0u16;
    for s in sections {
        if s.virtual_len() > 0 {
            row += 1;
        }
        sec_rows.push(row);
    }

    let n = link.inputs.len();
    let partials = if n >= 128 {
        let chunk = (n / (configured_threads() * 2)).clamp(32, 256);
        let ranges: Vec<(usize, usize)> =
            (0..n).step_by(chunk).map(|s| (s, (s + chunk).min(n))).collect();
        parallel_map(&ranges, |&(lo, hi)| collect_group_chunk(link, &sec_rows, lo, hi))
    } else {
        vec![collect_group_chunk(link, &sec_rows, 0, n)]
    };

    let mut out: Vec<pdb::Group> = Vec::new();
    let mut index: FastMap<(u16, &'a [u8], u32), usize> = FastMap::default();
    for part in partials {
        for (key, (off, len)) in part {
            match index.get(&key).copied() {
                Some(idx) => {
                    let group = &mut out[idx];
                    group.offset = group.offset.min(off);
                    group.length += len;
                }
                None => {
                    let idx = out.len();
                    index.insert(key, idx);
                    out.push(pdb::Group {
                        name: String::from_utf8_lossy(key.1).into_owned(),
                        section: key.0,
                        offset: off,
                        length: len,
                        characteristics: key.2,
                    });
                }
            }
        }
    }
    out.sort_by_key(|group| (group.section, group.offset));
    out
}

/// The name a PDB module gets: for an archive member, the path the archive
/// stores inside it, without the archive in front (段階4-NAMES). A plain object
/// keeps its own name.
fn module_display_name(name: &str) -> &str {
    let Some(without) = name.strip_suffix(')') else {
        return name;
    };
    match without.rfind('(') {
        // The last opening parenthesis opens the member name; anything before
        // it -- including parentheses in a directory such as `(x86)` -- is the
        // archive.
        Some(at) => &without[(at + 1)..],
        None => name,
    }
}

/// The object name a PDB module gets: for an archive member, the archive's own
/// path ✓（`lld-link` writes that, not the member display ✓ 段階4-NAMES2 ✓).
fn module_object_name(name: &str) -> &str {
    let Some(without) = name.strip_suffix(')') else {
        return name;
    };
    match without.rfind('(') {
        Some(at) => &without[..at],
        None => name,
    }
}

pub(crate) fn pdb_modules<'a>(
    link: &'a Link<'_>,
    types: &ResolvedTypeStreams,
    sections: &[writer::OutputSection],
) -> Vec<pdb::Module<'a>> {
    // Precompute one-based section table row per output section once.
    let mut sec_rows: Vec<u16> = Vec::with_capacity(sections.len());
    let mut row = 0u16;
    for s in sections {
        if s.virtual_len() > 0 {
            row += 1;
        }
        sec_rows.push(row);
    }
    let build_module = |oi: usize| {
        let input = &link.inputs[oi];
        let mut contributions = Vec::new();
        for (si, sec) in input.object.sections.iter().enumerate() {
            let Some((gi, offset)) = link.placed[oi][si] else { continue };
            if sec.contents.is_empty() {
                continue;
            }
            let data_crc = pdb::jam_crc(sec.contents);
            contributions.push(pdb::Contribution {
                section: sec_rows[gi],
                offset: offset as u32,
                length: sec.contents.len() as u32,
                characteristics: sec.record.characteristics.get(),
                data_crc,
            });
        }
        let has_debug_info =
            input.object.sections.iter().any(|sec| sec.name.starts_with(b".debug$"));
        let nothing_placed = contributions.is_empty();
        let (symbols, lines, source_files, referenced_files) = if has_debug_info {
            let sym_pos = &input.object.sym_index_to_pos;
            let preparsed = types.preparsed_debug_s.get(oi).and_then(Option::as_ref);
            // Parse each `.debug$S` section's subsections ONCE and reuse for
            // symbol records, line blocks, source file lists, and referenced files.
            let mut debug_s_ok = true;
            let mut debug_s = Vec::new();
            for (ds_idx, sec) in
                input.object.sections.iter().filter(|sec| sec.name == b".debug$S").enumerate()
            {
                match pdb::subsections(sec.contents) {
                    Ok(subs) => {
                        let sorted = preparsed
                            .and_then(|p| p.relocs_sorted.get(ds_idx).copied())
                            .unwrap_or_else(|| {
                                sec.relocations.windows(2).all(|w| {
                                    w[0].virtual_address.get() <= w[1].virtual_address.get()
                                })
                            });
                        debug_s.push((sec, subs, sorted));
                    }
                    Err(_) => {
                        debug_s_ok = false;
                        debug_s.push((sec, Vec::new(), true));
                    }
                }
            }
            let symbols = if debug_s_ok {
                cv_symbol_records(link, oi, input, sym_pos, &debug_s, preparsed, types, &sec_rows)
            } else {
                Vec::new()
            };
            let lines = if !nothing_placed {
                cv_line_sections(link, oi, input, sym_pos, &debug_s, &sec_rows)
            } else {
                Vec::new()
            };
            let mut source_files = Vec::new();
            let mut referenced_files = Vec::new();
            for (_, subs, _) in &debug_s {
                if subs.is_empty() {
                    continue;
                }
                let sf = pdb::source_files_from_subs(subs);
                if let Some(rf) = pdb::referenced_source_files_from_subs(subs, &sf) {
                    referenced_files.extend(rf);
                }
                source_files.extend(sf);
            }
            (symbols, lines, source_files, referenced_files)
        } else {
            (Vec::new(), Vec::new(), Vec::new(), Vec::new())
        };
        let source_file_count = source_files.len() as u16;
        pdb::Module {
            name: module_display_name(&input.name),
            obj_name: module_object_name(&input.name),
            has_debug_info,
            contributions,
            symbols,
            lines,
            source_file_count,
            source_files,
            referenced_files,
        }
    };
    let n = link.inputs.len();
    if n < 8 || mold_common::error::is_daemon_active() {
        return par_inputs(n, build_module);
    }
    // LPT scheduling: process inputs with the largest `.debug$S` bytes first so
    // huge Rust/C++ translation units don't stall the parallel tail.
    let mut order: Vec<(usize, usize)> = (0..n)
        .map(|oi| {
            let weight: usize = link.inputs[oi]
                .object
                .sections
                .iter()
                .filter(|sec| sec.name == b".debug$S")
                .map(|sec| sec.contents.len())
                .sum();
            (weight, oi)
        })
        .collect();
    order.sort_unstable_by(|a, b| b.0.cmp(&a.0));
    let mut out: Vec<std::mem::MaybeUninit<pdb::Module<'a>>> = Vec::with_capacity(n);
    // SAFETY: `MaybeUninit<pdb::Module>` needs no initialization.
    unsafe {
        out.set_len(n);
    }
    let out_ptr = out.as_mut_ptr() as usize;
    let chunk = (n / 128).clamp(1, 8);
    crate::parallel::parallel_for_range(n, chunk, |lo, hi| {
        for &(_, oi) in &order[lo..hi] {
            let val = build_module(oi);
            // SAFETY: `order` is a permutation of `0..n`, so `oi` is unique.
            unsafe {
                (*(out_ptr as *mut std::mem::MaybeUninit<pdb::Module<'a>>).add(oi)).write(val);
            }
        }
    });
    // SAFETY: Every slot `0..n` was written exactly once.
    unsafe {
        let mut md = std::mem::ManuallyDrop::new(out);
        Vec::from_raw_parts(md.as_mut_ptr().cast::<pdb::Module<'a>>(), md.len(), md.capacity())
    }
}
