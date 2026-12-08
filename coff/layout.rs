//! Placement of input pieces into PE output sections.

use std::collections::HashMap;
use std::sync::Arc;

use mold_common::bits::align_to;
use mold_common::fatal;
use mold_common::parallel::SyncUnsafeCell;
use mold_common::perf::Timers;

use crate::cache::COMDAT_DEPTH;
use crate::cmdline::IcfMode;
use crate::coff::*;
use crate::context::Link;
use crate::gc_sections::drop_unreachable;
use crate::guard::is_guard_metadata_section;
use crate::hash::{FastMap, IdentityBuildHasher, IdentityMap, PreHashed, SHARDS, shard_of};
use crate::icf::{address_significant, fold_comdat_twins};
use crate::import_tables::ImportPlan;
use crate::input_files::Input;
use crate::parallel::{
    global_pool, parallel_bucket_shards, parallel_for_range, parallel_map, parallel_sort_by,
};
use crate::symbols::{Definition, Definitions, NO_SYM, SymId, SymbolTable, display};
use crate::{comdat, reader, writer};

/// A runtime-function record in `.pdata`: three words.
const RUNTIME_FUNCTION_SIZE: usize = 12;

/// The exception table is a run of 12-byte records, and the loader finds a
/// function in it by binary search. A table that does not divide by 12 cannot
/// be searched at all, so the link is refused with the words `lld-link` uses
/// (`unexpected .pdata size: 8 is not a multiple of 12`, 段階4-B-xxxv).
pub(crate) fn check_pdata(sections: &[writer::OutputSection]) -> Result<(), String> {
    let Some(section) = sections.iter().find(|s| s.name == b".pdata") else {
        return Ok(());
    };
    let len = section.raw_len();
    if len % RUNTIME_FUNCTION_SIZE != 0 {
        return Err(format!(
            "unexpected .pdata size: {len} is not a multiple of {RUNTIME_FUNCTION_SIZE}"
        ));
    }
    Ok(())
}

pub(crate) fn section_bytes<'a>(image: &'a [u8], section: &writer::OutputSection) -> &'a [u8] {
    let from = section.file_offset as usize;
    &image[from..from + section.raw_len()]
}

pub(crate) fn section_bytes_mut<'a>(
    image: &'a mut [u8],
    section: &writer::OutputSection,
) -> &'a mut [u8] {
    let from = section.file_offset as usize;
    &mut image[from..from + section.raw_len()]
}

/// The row a group takes in the image's section table, counted from one.
/// A group that holds nothing -- no bytes and no zero-filled extent -- is
/// left out of the table altogether (段階 FIELD-2), so its row and the rows
/// of every later group can sit below the group's index.
pub(crate) fn section_row(sections: &[writer::OutputSection], gi: usize) -> u16 {
    sections[..=gi].iter().filter(|s| s.virtual_len() > 0).count() as u16
}

/// What names a section inside its group: the part before the `$` that COFF
/// tacks the group key onto (`.text$?twin@@YAHXZ` is a `.text`).
pub(crate) fn name_base(name: &[u8]) -> &[u8] {
    name.split(|&byte| byte == b'$').next().unwrap_or(name)
}

/// Where a group sits in the order `lld-link` builds its output sections: the
/// built-in names in the sequence `createSections` creates them, and anything
/// else after them, by name.
pub(crate) fn section_rank(name: &[u8]) -> u8 {
    const BUILT_IN: [&[u8]; 8] = [
        b".text".as_slice(),
        b".bss",
        b".rdata",
        b".data",
        b".pdata",
        b".idata",
        b".edata",
        b".rsrc",
    ];
    BUILT_IN.iter().position(|known| *known == name).map_or(BUILT_IN.len() as u8, |rank| rank as u8)
}

#[allow(clippy::too_many_arguments)]
/// Gathers each input section into the image section it belongs to, then
/// places the pieces of each group.
///
/// An object may cut one image section into pieces and say where each belongs
/// by its name: `.text$mn`, `.data$r`, and the CRT's `.CRT$XIA` through
/// `.CRT$XIZ` are pieces of `.text`, `.data` and `.CRT`. A name longer than
/// eight bytes cannot be written in an image header, which is the other half
/// of the same fact. The name is also the order within the group: the CRT
/// reads its initializer arrays in that order, so pieces are sorted by their
/// own name, and pieces sharing a name stay in command-line order.
pub(crate) fn layout<'a>(
    inputs: Vec<Input<'a>>,
    merges: &[(Vec<u8>, Vec<u8>)],
    discard_unreferenced: bool,
    icf_mode: IcfMode,
    want_map: bool,
    roots: &[Vec<u8>],
    aliases: &HashMap<Vec<u8>, Vec<u8>>,
    misc_chunk: &[u8],
    timers: &Timers,
) -> Link<'a> {
    /// One object section waiting to be placed.
    #[derive(Clone, Copy)]
    struct Piece<'a> {
        /// The name the object gave this piece, which says where it sits in
        /// the group.
        full: &'a [u8],
        input: usize,
        section: usize,
        /// The section's characteristics without its object-side alignment.
        characteristics: u32,
        /// Section alignment in bytes (precomputed per-object to avoid random
        /// cache misses during prefix-sum placement).
        align: u32,
        /// How much room it needs. For uninitialized storage this is not
        /// something the file carries.
        extent: usize,
        /// Where a `/MERGE:` left this piece relative to the destination's own
        /// pieces: `link.exe` and `lld-link` keep the destination's own pieces
        /// first, but a `.tls` fold has to come to the front, because the
        /// loader takes the TLS template from the start of the section that
        /// holds it (段階4-B-xxxv). 0 = before the destination's own,
        /// 1 = the destination's own, 2 = merged in behind them.
        place: u8,
    }
    struct Group<'a> {
        name: Vec<u8>,
        pieces: Vec<Piece<'a>>,
        /// The uninitialized pieces, which come after the file-backed part of
        /// the section: the loader zeroes them, which is the whole meaning of
        /// a virtual size larger than the size of the raw data.
        uninit: Vec<Piece<'a>>,
        /// Set when a `/MERGE:` moved pieces into this group. The merged
        /// section keeps the characteristics the destination had on its own:
        /// measured against `lld-link`, `/MERGE:.data=.text` leaves `.text`
        /// with `0x60000020` -- code, execute, read -- and the data bytes are
        /// placed inside it without making it writable.
        merged_chars: Option<u32>,
    }

    let mut timer = timers.start("layout_comdat");
    let mut groups: Vec<Group<'a>> = Vec::new();
    // Group choices precede placement, so associative sections follow their
    // head's decision. Intern external symbols and head keys together.
    const UNDEFINED: u8 = 0;
    const DEFINED_EXT: u8 = 1;
    const COMDAT_HEAD: u8 = 2;
    type InternEntry<'a> = (u32, u8, PreHashed<'a>);

    let per_object = parallel_map(&inputs, |input| {
        let groups = input.cached.as_ref().map_or_else(
            || comdat::all(&input.object, COMDAT_DEPTH),
            |cached| cached.comdats.clone(),
        );
        let mut kids = vec![Vec::new(); groups.len()];
        let mut entries = Vec::<InternEntry<'a>>::new();
        for (pos, sym) in input.object.symbols.iter().enumerate() {
            let defined = reader::is_defined(sym);
            if defined && sym.record.storage_class != IMAGE_SYM_CLASS_EXTERNAL {
                continue;
            }
            let kind = if defined { DEFINED_EXT } else { UNDEFINED };
            entries.push((pos as u32, kind, PreHashed::new(sym.name)));
        }
        for (si, group) in groups.iter().enumerate() {
            let Some(group) = group else { continue };
            if let Some(parent) = group.parent {
                kids[parent].push(si);
            } else if group.is_external {
                entries.push((si as u32, COMDAT_HEAD, PreHashed::new(group.key)));
            }
        }
        let nsec = input.object.sections.len();
        let placed_row = vec![None; nsec];
        let dropped_row = vec![false; nsec];
        let sym_ids = vec![NO_SYM; input.object.symbols.len()];
        let key_ids = vec![NO_SYM; nsec];
        (groups, kids, entries, placed_row, dropped_row, sym_ids, key_ids)
    });

    let mut comdats = Vec::with_capacity(inputs.len());
    let mut children = Vec::with_capacity(inputs.len());
    let mut placed = Vec::with_capacity(inputs.len());
    let mut dropped = Vec::with_capacity(inputs.len());
    let mut obj_sym_ids = Vec::with_capacity(inputs.len());
    let mut comdat_key_ids = Vec::with_capacity(inputs.len());
    let mut per_object_entries = Vec::with_capacity(inputs.len());
    for (g, k, e, p, d, sym_ids, key_ids) in per_object {
        comdats.push(g);
        children.push(k);
        placed.push(p);
        dropped.push(d);
        obj_sym_ids.push(sym_ids);
        comdat_key_ids.push(key_ids);
        per_object_entries.push(e);
    }

    // Every shard sees inputs in command-line order, including all heads
    // within the same input in section order.
    let chunks = parallel_bucket_shards::<Vec<_>>(inputs.len(), |lo, hi, buckets| {
        for (offset, entries) in per_object_entries[lo..hi].iter().enumerate() {
            for &(idx, kind, key) in entries {
                buckets[shard_of(key.0)].push(((lo + offset) as u32, idx, kind, key));
            }
        }
    });
    drop(per_object_entries);

    struct InternShard<'a> {
        map: IdentityMap<PreHashed<'a>, SymId>,
        names: Vec<&'a [u8]>,
        defined_ext: Vec<u8>,
        chosen: Vec<(u32, u32)>,
        scatter: Vec<(u32, u32, bool, SymId)>,
        dropped_heads: Vec<(usize, usize)>,
        first_err: Option<((usize, usize), String)>,
        has_same_obj_dup: bool,
    }
    let shard_ids: [usize; SHARDS] = std::array::from_fn(|i| i);
    let total_intern_entries: usize = chunks.iter().flat_map(|c| c.iter()).map(Vec::len).sum();
    let intern_shard = |s: usize| {
        let est: usize = chunks.iter().map(|c| c[s].len()).sum();
        let mut shard = InternShard {
            map: IdentityMap::with_capacity_and_hasher(est, IdentityBuildHasher::default()),
            names: Vec::new(),
            defined_ext: Vec::new(),
            chosen: Vec::new(),
            scatter: Vec::with_capacity(est),
            dropped_heads: Vec::new(),
            first_err: None,
            has_same_obj_dup: false,
        };
        let same_size = u16::from(IMAGE_COMDAT_SELECT_SAME_SIZE);
        let exact = u16::from(IMAGE_COMDAT_SELECT_EXACT_MATCH);
        let largest = u16::from(IMAGE_COMDAT_SELECT_LARGEST);
        'outer: for chunk in &chunks {
            for &(oi, idx, kind, key) in &chunk[s] {
                let local_id = *shard.map.entry(key).or_insert_with(|| {
                    let id = shard.names.len() as SymId;
                    shard.names.push(key.1);
                    shard.defined_ext.push(0);
                    shard.chosen.push((u32::MAX, u32::MAX));
                    id
                });
                let is_comdat = kind == COMDAT_HEAD;
                shard.scatter.push((oi, idx, is_comdat, local_id));
                if kind == DEFINED_EXT {
                    shard.defined_ext[local_id as usize] = 1;
                }
                if !is_comdat {
                    continue;
                }

                let winner = &mut shard.chosen[local_id as usize];
                let (owner, kept) = *winner;
                if owner == u32::MAX {
                    *winner = (oi, idx);
                } else if owner == oi {
                    shard.has_same_obj_dup = true;
                } else {
                    let (oi, si) = (oi as usize, idx as usize);
                    let (owner, kept) = (owner as usize, kept as usize);
                    let key = key.1;
                    let group = comdats[oi][si].as_ref().unwrap();
                    let previous = comdats[owner][kept].as_ref().unwrap();
                    let first = &inputs[owner];
                    let second = &inputs[oi];
                    if previous.selection == same_size || group.selection == same_size {
                        if previous.selection != group.selection {
                            let k = display(key);
                            shard.first_err = Some((
                                (oi, si),
                                format!(
                                    "mold-link: duplicate symbol: {k}: incompatible SAME_SIZE selection in {} and {}",
                                    first.name, second.name
                                ),
                            ));
                            break 'outer;
                        }
                        let size = first.object.sections[kept].record.size_of_raw_data.get();
                        let other = second.object.sections[si].record.size_of_raw_data.get();
                        if size != other {
                            let k = display(key);
                            shard.first_err = Some((
                                (oi, si),
                                format!(
                                    "mold-link: duplicate symbol: {k}: SAME_SIZE sections have different sizes in {} ({size}) and {} ({other})",
                                    first.name, second.name
                                ),
                            ));
                            break 'outer;
                        }
                    }
                    if (previous.selection == exact || group.selection == exact)
                        && first.object.sections[kept].contents
                            != second.object.sections[si].contents
                    {
                        let k = display(key);
                        shard.first_err = Some((
                            (oi, si),
                            format!(
                                "mold-link: duplicate symbol: {k}: SAME_CONTENTS sections have different contents in {} and {}",
                                first.name, second.name
                            ),
                        ));
                        break 'outer;
                    }
                    let size = first.object.sections[kept].record.size_of_raw_data.get();
                    let other = second.object.sections[si].record.size_of_raw_data.get();
                    if (previous.selection == largest || group.selection == largest) && other > size
                    {
                        shard.dropped_heads.push((owner, kept));
                        *winner = (oi as u32, si as u32);
                        continue;
                    }
                    shard.dropped_heads.push((oi, si));
                }
            }
        }
        shard
    };
    let mut shard_results: Vec<_> = if total_intern_entries < 2048 {
        (0..SHARDS).map(intern_shard).collect()
    } else {
        parallel_map(&shard_ids, |&s| intern_shard(s))
    };
    drop(chunks);

    if let Some((_, msg)) =
        shard_results.iter_mut().filter_map(|s| s.first_err.take()).min_by_key(|(pos, _)| *pos)
    {
        fatal!("{msg}");
    }
    let any_same_obj_dup = shard_results.iter().any(|s| s.has_same_obj_dup);
    let mut shard_base = [0; SHARDS];
    let mut total_names = 0usize;
    for (s, shard) in shard_results.iter().enumerate() {
        shard_base[s] = total_names as SymId;
        total_names += shard.names.len();
        for &(oi, si) in &shard.dropped_heads {
            dropped[oi][si] = true;
        }
    }
    if total_names > NO_SYM as usize {
        fatal!("mold-link: too many symbols");
    }

    {
        let sym_rows: Vec<_> =
            obj_sym_ids.iter_mut().map(|row| SyncUnsafeCell::from_mut(row)).collect();
        let key_rows: Vec<_> =
            comdat_key_ids.iter_mut().map(|row| SyncUnsafeCell::from_mut(row)).collect();
        let shards = SyncUnsafeCell::from_mut(&mut shard_results);
        let scatter_shard = |s: usize| {
            // SAFETY: Each worker owns its range of shards exclusively.
            let shard = unsafe { &mut *shards[s].get() };
            let base = shard_base[s];
            for id in shard.map.values_mut() {
                *id += base;
            }
            for &(oi, idx, is_comdat, local_id) in &shard.scatter {
                let row = if is_comdat { key_rows[oi as usize] } else { sym_rows[oi as usize] };
                // SAFETY: Each entry was emitted exactly once for this
                // (object, kind, index), so no other shard writes this cell.
                unsafe { *row[idx as usize].get() = base + local_id };
            }
        };
        if total_names < 2048 {
            for s in 0..SHARDS {
                scatter_shard(s);
            }
        } else {
            parallel_for_range(SHARDS, 4, |lo, hi| {
                for s in lo..hi {
                    scatter_shard(s);
                }
            });
        }
    }

    let mut names = Vec::with_capacity(total_names);
    let mut has_defined_ext = Vec::with_capacity(total_names);
    let mut chosen_owner = Vec::new();
    if any_same_obj_dup {
        chosen_owner.reserve_exact(total_names);
    }
    let mut maps = shard_results.into_iter().map(|shard| {
        names.extend(shard.names);
        has_defined_ext.extend(shard.defined_ext);
        if any_same_obj_dup {
            chosen_owner.extend(shard.chosen.into_iter().map(|(owner, _)| owner));
        }
        shard.map
    });
    let shards = std::array::from_fn(|_| maps.next().unwrap());
    let sym_table = SymbolTable { names, has_defined_ext, shards, obj_sym_ids, comdat_key_ids };

    // Propagate associative drops per object concurrently now that every head
    // has been decided across all shards. When no object contained duplicate
    // external COMDAT heads of the same key, every lost head is already marked
    // in `dropped[oi][root]`, so no shard re-probe is needed.
    let dropped_ptr = dropped.as_mut_ptr() as usize;
    let inputs_ref = &inputs;
    let comdats_ref = &comdats;
    let key_ids = &sym_table.comdat_key_ids;
    parallel_for_range(inputs.len(), 32, |lo, hi| {
        for oi in lo..hi {
            // SAFETY: Each `oi` in `0..inputs.len()` is visited by one worker.
            let d = unsafe { &mut *(dropped_ptr as *mut Vec<bool>).add(oi) };
            let groups_of_input = &comdats_ref[oi];
            for (si, group) in groups_of_input.iter().enumerate() {
                let Some(group) = group.as_ref() else { continue };
                let Some(parent) = group.parent else { continue };
                let mut ancestor = parent;
                loop {
                    let section = &inputs_ref[oi].object.sections[ancestor];
                    let empty_ancestor = section.contents.is_empty()
                        && (section.record.characteristics.get()
                            & IMAGE_SCN_CNT_UNINITIALIZED_DATA
                            == 0
                            || section.record.size_of_raw_data.get() == 0);
                    if d[ancestor] || empty_ancestor {
                        d[si] = true;
                        break;
                    }
                    let Some(parent) = comdats_ref[oi][ancestor].as_ref().and_then(|g| g.parent)
                    else {
                        if any_same_obj_dup && group.is_external {
                            let id = key_ids[oi][ancestor];
                            if id != NO_SYM && chosen_owner[id as usize] != oi as u32 {
                                d[si] = true;
                            }
                        }
                        break;
                    };
                    ancestor = parent;
                }
            }
        }
    });
    drop(chosen_owner);

    timer.stop();
    let mut timer = timers.start("layout_gc");
    // `/OPT:REF`: leave out the groups nothing can reach. Measured against
    // `lld-link` on `tests/coff/fixtures/optref`: an unreferenced COMDAT group
    // goes, a section belonging to no group stays even when nothing reaches it,
    // and a name the link was forced to ask for survives however little uses it.
    if discard_unreferenced {
        drop_unreachable(&inputs, &sym_table, &comdats, &mut dropped, &children, roots, aliases);
    }

    timer.stop();
    let mut timer = timers.start("layout_icf");
    // `/OPT:ICF`: fold the twin groups onto the copy that came first. The
    // survivor keeps its bytes; the twin's head and halves leave the image,
    // and their group keys answer at the survivor from here on.
    let mut folded: FastMap<&'a [u8], (usize, usize)> = FastMap::default();
    let mut folded_sections = FastMap::default();
    let mut fold_rows: Vec<(usize, usize, String, String)> = Vec::new();
    if icf_mode != IcfMode::None {
        let keep_unique: Vec<Vec<bool>> = match icf_mode {
            IcfMode::Safe => parallel_map(&inputs, address_significant),
            IcfMode::All => inputs.iter().map(|i| vec![false; i.object.sections.len()]).collect(),
            IcfMode::None => unreachable!(),
        };
        let twins =
            fold_comdat_twins(&inputs, &sym_table, &comdats, &children, &dropped, &keep_unique);
        // Only collect `/MAP` fold rows when `/MAP` was requested; scanning
        // every folded object's symbol table and cloning thousands of strings
        // is otherwise pure dead work.
        let mut folded_symbols: FastMap<usize, FastMap<usize, Vec<&'a [u8]>>> = FastMap::default();
        if want_map {
            for &((foi, fsi), _) in &twins {
                folded_symbols.entry(foi).or_default().insert(fsi, Vec::new());
            }
            for (&oi, sections) in &mut folded_symbols {
                for sym in &inputs[oi].object.symbols {
                    if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                        && let Some(si) = (sym.record.section_number.get() as usize).checked_sub(1)
                        && let Some(names) = sections.get_mut(&si)
                    {
                        names.push(sym.name);
                    }
                }
            }
        }
        for ((foi, fsi), (soi, ssi)) in twins {
            if std::env::var_os("MOLD_DEBUG_ICF").is_some() {
                mold_common::notice!(
                    "icf: {}({}) folded onto {}({})",
                    inputs[foi].name,
                    display(comdats[foi][fsi].as_ref().unwrap().key),
                    inputs[soi].name,
                    display(comdats[soi][ssi].as_ref().unwrap().key)
                );
            }
            dropped[foi][fsi] = true;
            for &si in &children[foi][fsi] {
                dropped[foi][si] = true;
            }
            if want_map {
                for &name in &folded_symbols[&foi][&fsi] {
                    fold_rows.push((
                        soi,
                        ssi,
                        String::from_utf8_lossy(name).into_owned(),
                        inputs[foi].name.clone(),
                    ));
                }
            }
            folded_sections.insert((foi, fsi), (soi, ssi));
            let group = comdats[foi][fsi].as_ref().unwrap();
            if group.is_external {
                folded.insert(group.key, (soi, ssi));
            }
        }
    }

    timer.stop();
    let mut timer = timers.start("layout_group");
    let mut t_lg_collect = timer.handle().child("lg_collect");
    struct CollectedPieces<'a> {
        pieces: Vec<(bool, &'a [u8], Piece<'a>)>,
        common_requests: Vec<(SymId, u32)>,
    }
    let obj_indices: Vec<usize> = (0..inputs.len()).collect();
    let collected = parallel_map(&obj_indices, |&oi| {
        let input = &inputs[oi];
        // Which of this object's sections answer a name. An empty section
        // that defines a symbol still needs a place in the image, because
        // what refers to it is the address: `rustc` files a static of a
        // size-zero type -- `log`'s NOP logger, any empty singleton -- in a
        // COMDAT holding no bytes, and other units point at it from their
        // type metadata (段階 FIELD-2).
        let mut defines_name = vec![false; input.object.sections.len()];
        let mut common_requests = Vec::new();
        for (pos, sym) in input.object.symbols.iter().enumerate() {
            if reader::is_common(sym) {
                let id = sym_table.obj_sym_ids[oi][pos];
                if id != NO_SYM && !sym_table.has_defined_ext(id) {
                    common_requests.push((id, sym.record.value.get()));
                }
            }
            if !matches!(
                sym.record.storage_class,
                IMAGE_SYM_CLASS_EXTERNAL | IMAGE_SYM_CLASS_STATIC
            ) {
                continue;
            }
            let sec = sym.record.section_number.get();
            if sec < 1 {
                continue;
            }
            let idx = sec as usize - 1;
            if idx >= defines_name.len() {
                continue;
            }
            let name = &input.object.sections[idx].name;
            if sym.name == *name || sym.name == name_base(name) {
                continue;
            }
            defines_name[idx] = true;
        }
        let mut out = Vec::with_capacity(input.object.sections.len());
        for (si, sec) in input.object.sections.iter().enumerate() {
            let ch = sec.record.characteristics.get();
            if dropped[oi][si] {
                continue;
            }
            if sec.name.starts_with(b".drectve") || is_guard_metadata_section(sec.name) {
                continue;
            }
            if ch & IMAGE_SCN_LNK_REMOVE != 0 {
                continue;
            }
            if ch & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
                let extent =
                    sec.record.virtual_size.get().max(sec.record.size_of_raw_data.get()) as usize;
                if extent == 0 && !defines_name[si] {
                    continue;
                }
                let base = sec.name.split(|&byte| byte == b'$').next().unwrap_or(sec.name);
                let align = if extent == 0 { 1 } else { sec.alignment().max(1) as u32 };
                out.push((
                    true,
                    base,
                    Piece {
                        full: sec.name,
                        input: oi,
                        section: si,
                        characteristics: ch & !IMAGE_SCN_ALIGN_MASK,
                        align,
                        extent,
                        place: 1,
                    },
                ));
                continue;
            }
            if ch & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA) == 0 {
                continue;
            }
            if sec.name.starts_with(b".debug") {
                continue;
            }
            if sec.contents.is_empty() && !defines_name[si] {
                continue;
            }
            let base = sec.name.split(|&byte| byte == b'$').next().unwrap_or(sec.name);
            let extent = sec.contents.len();
            let align = if extent == 0 { 1 } else { sec.alignment().max(1) as u32 };
            out.push((
                false,
                base,
                Piece {
                    full: sec.name,
                    input: oi,
                    section: si,
                    characteristics: ch & !IMAGE_SCN_ALIGN_MASK,
                    align,
                    extent,
                    place: 1,
                },
            ));
        }
        CollectedPieces { pieces: out, common_requests }
    });
    let mut per_obj_pieces = Vec::with_capacity(collected.len());
    let mut common_sizes: FastMap<&'a [u8], u32> = FastMap::default();
    for obj in collected {
        per_obj_pieces.push(obj.pieces);
        for (id, size) in obj.common_requests {
            let room = common_sizes.entry(sym_table.name(id)).or_insert(0);
            *room = (*room).max(size);
        }
    }
    t_lg_collect.stop();
    let mut t_lg_merge = timer.handle().child("lg_merge");
    if per_obj_pieces.len() >= 128 {
        let num_chunks = (global_pool().num_workers + 1).min(per_obj_pieces.len());
        let chunk_ids: Vec<usize> = (0..num_chunks).collect();
        // Pass 1: per chunk, intern the small set (~15-30) of section base
        // names locally and count pieces/uninit per local group.
        type ChunkGroupStat<'b> = (Vec<&'b [u8]>, Vec<usize>, Vec<usize>, Vec<u16>);
        let chunk_stats: Vec<ChunkGroupStat<'a>> = parallel_map(&chunk_ids, |&c| {
            let lo = c * per_obj_pieces.len() / num_chunks;
            let hi = (c + 1) * per_obj_pieces.len() / num_chunks;
            let mut local_names: Vec<&'a [u8]> = Vec::new();
            let mut local_map: FastMap<&'a [u8], u16> = FastMap::default();
            let mut p_counts: Vec<usize> = Vec::new();
            let mut u_counts: Vec<usize> = Vec::new();
            let total_in_chunk: usize = per_obj_pieces[lo..hi].iter().map(Vec::len).sum();
            let mut local_gis: Vec<u16> = Vec::with_capacity(total_in_chunk);
            for obj_list in &per_obj_pieces[lo..hi] {
                for &(is_uninit, base, _) in obj_list {
                    let lgi = match local_map.get(base).copied() {
                        Some(id) => id,
                        None => {
                            let id = local_names.len() as u16;
                            local_names.push(base);
                            local_map.insert(base, id);
                            p_counts.push(0);
                            u_counts.push(0);
                            id
                        }
                    };
                    local_gis.push(lgi);
                    if is_uninit {
                        u_counts[lgi as usize] += 1;
                    } else {
                        p_counts[lgi as usize] += 1;
                    }
                }
            }
            (local_names, p_counts, u_counts, local_gis)
        });
        // Merge the tiny per-chunk group lists in exact first-seen order and
        // prefix-sum write offsets for each chunk.
        let mut group_index: FastMap<&'a [u8], usize> = FastMap::default();
        let mut remaps: Vec<Vec<usize>> = Vec::with_capacity(num_chunks);
        let mut piece_totals: Vec<usize> = Vec::new();
        let mut uninit_totals: Vec<usize> = Vec::new();
        for (local_names, _, _, _) in &chunk_stats {
            let mut remap = Vec::with_capacity(local_names.len());
            for &base in local_names {
                let gi = match group_index.get(base).copied() {
                    Some(gi) => gi,
                    None => {
                        let gi = groups.len();
                        group_index.insert(base, gi);
                        groups.push(Group {
                            name: base.to_vec(),
                            pieces: Vec::new(),
                            uninit: Vec::new(),
                            merged_chars: None,
                        });
                        piece_totals.push(0);
                        uninit_totals.push(0);
                        gi
                    }
                };
                remap.push(gi);
            }
            remaps.push(remap);
        }
        let num_groups = groups.len();
        let mut piece_offs: Vec<Vec<usize>> = Vec::with_capacity(num_chunks);
        let mut uninit_offs: Vec<Vec<usize>> = Vec::with_capacity(num_chunks);
        for (c, (_, p_counts, u_counts, _)) in chunk_stats.iter().enumerate() {
            piece_offs.push(piece_totals.clone());
            uninit_offs.push(uninit_totals.clone());
            for (lgi, &gi) in remaps[c].iter().enumerate() {
                piece_totals[gi] += p_counts[lgi];
                uninit_totals[gi] += u_counts[lgi];
            }
        }
        // Allocate exact uninitialized backing buffers for each group and
        // scatter pieces in parallel while preserving exact input order.
        let mut piece_ptrs: Vec<usize> = Vec::with_capacity(num_groups);
        let mut uninit_ptrs: Vec<usize> = Vec::with_capacity(num_groups);
        for (gi, group) in groups.iter_mut().enumerate() {
            group.pieces = Vec::with_capacity(piece_totals[gi]);
            group.uninit = Vec::with_capacity(uninit_totals[gi]);
            piece_ptrs.push(group.pieces.as_mut_ptr() as usize);
            uninit_ptrs.push(group.uninit.as_mut_ptr() as usize);
        }
        parallel_for_range(num_chunks, 1, |c_lo, c_hi| {
            for c in c_lo..c_hi {
                let lo = c * per_obj_pieces.len() / num_chunks;
                let hi = (c + 1) * per_obj_pieces.len() / num_chunks;
                let remap = &remaps[c];
                let local_gis = &chunk_stats[c].3;
                let mut p_cur = piece_offs[c].clone();
                let mut u_cur = uninit_offs[c].clone();
                let mut idx = 0usize;
                for obj_list in &per_obj_pieces[lo..hi] {
                    for &(is_uninit, _, piece) in obj_list {
                        let gi = remap[local_gis[idx] as usize];
                        idx += 1;
                        if is_uninit {
                            let pos = u_cur[gi];
                            u_cur[gi] = pos + 1;
                            // SAFETY: Disjoint `[uninit_offs[c][gi]..]` slice per chunk `c`.
                            unsafe {
                                (uninit_ptrs[gi] as *mut Piece<'a>).add(pos).write(piece);
                            }
                        } else {
                            let pos = p_cur[gi];
                            p_cur[gi] = pos + 1;
                            // SAFETY: Disjoint `[piece_offs[c][gi]..]` slice per chunk `c`.
                            unsafe {
                                (piece_ptrs[gi] as *mut Piece<'a>).add(pos).write(piece);
                            }
                        }
                    }
                }
            }
        });
        for (gi, group) in groups.iter_mut().enumerate() {
            // SAFETY: Every slot `0..piece_totals[gi]` and `0..uninit_totals[gi]`
            // was written exactly once above.
            unsafe {
                group.pieces.set_len(piece_totals[gi]);
                group.uninit.set_len(uninit_totals[gi]);
            }
        }
        if !mold_common::error::is_daemon_active() {
            std::mem::forget(per_obj_pieces);
            std::mem::forget(chunk_stats);
        }
    } else {
        let mut group_index: FastMap<&[u8], usize> = FastMap::default();
        let mut piece_counts: Vec<usize> = Vec::new();
        let mut uninit_counts: Vec<usize> = Vec::new();
        for obj_list in &per_obj_pieces {
            for &(is_uninit, base, _) in obj_list {
                let gi = match group_index.get(base).copied() {
                    Some(gi) => gi,
                    None => {
                        let gi = groups.len();
                        group_index.insert(base, gi);
                        groups.push(Group {
                            name: base.to_vec(),
                            pieces: Vec::new(),
                            uninit: Vec::new(),
                            merged_chars: None,
                        });
                        piece_counts.push(0);
                        uninit_counts.push(0);
                        gi
                    }
                };
                if is_uninit {
                    uninit_counts[gi] += 1;
                } else {
                    piece_counts[gi] += 1;
                }
            }
        }
        for (gi, group) in groups.iter_mut().enumerate() {
            group.pieces.reserve(piece_counts[gi]);
            group.uninit.reserve(uninit_counts[gi]);
        }
        for obj_list in per_obj_pieces {
            for (is_uninit, base, piece) in obj_list {
                let gi = group_index[base];
                if is_uninit {
                    groups[gi].uninit.push(piece);
                } else {
                    groups[gi].pieces.push(piece);
                }
            }
        }
        drop(group_index);
    }

    // A merge asked for by `/MERGE:` or by an input's directives: the bytes of
    // one output section go into another. The CRT asks for this itself --
    // `/MERGE:.rtc=.rdata` in `initsect.obj` and `/merge:.CRT=.rdata` in
    // `initializers.obj` -- and the specs are applied in the order they were
    // asked for, so the result does not depend on a map's ordering. A merge
    // whose subject the link does not have is nothing to do.
    // `lld-link` applies every merge except the `.bss` one first, so the
    // uninitialized bytes land at the end of whichever section takes them
    // (`mergeSections` in LLVM's `Writer.cpp`).
    let mut order: Vec<&(Vec<u8>, Vec<u8>)> =
        merges.iter().filter(|(from, _)| from != b".bss").collect();
    order.extend(merges.iter().filter(|(from, _)| from == b".bss"));
    for (from, to) in order {
        let Some(at) = groups.iter().position(|group| &group.name == from) else { continue };
        let moving = groups.remove(at);
        match groups.iter_mut().find(|group| &group.name == to) {
            Some(dest) => {
                // What the destination holds on its own decides the merged
                // section's characteristics; the moved pieces bring bytes, not
                // permissions.
                let own = dest.pieces.iter().fold(0u32, |acc, piece| acc | piece.characteristics);
                dest.merged_chars = Some(dest.merged_chars.unwrap_or(own));
                let mut moved = moving.pieces;
                // A `.tls` fold goes to the front of the destination: the TLS
                // template has to begin at the start of the section that ends
                // up holding it (段階4-B-xxxv).
                let rank = if from.as_slice() == b".tls" { 0 } else { 2 };
                moved.iter_mut().for_each(|piece| piece.place = rank);
                dest.pieces.extend(moved);
                let mut moved_tail = moving.uninit;
                moved_tail.iter_mut().for_each(|piece| piece.place = rank);
                dest.uninit.extend(moved_tail);
            }
            None => {
                // Nothing of the target's own is in the image: the pieces keep
                // their bytes and take the name the merge asked for. Only
                // uninitialized pieces can arrive this way (a `.bss` into a
                // `.data` nobody wrote), so their permissions count too.
                let own = moving
                    .pieces
                    .iter()
                    .chain(moving.uninit.iter())
                    .fold(0u32, |acc, piece| acc | piece.characteristics);
                groups.push(Group {
                    name: to.clone(),
                    pieces: moving.pieces,
                    uninit: moving.uninit,
                    merged_chars: Some(own),
                });
            }
        }
    }

    // `lld-link` creates its built-in sections in the order `link.exe` uses --
    // .text, .bss, .rdata, .data, .pdata, .idata, .edata, then the rest -- and
    // the image's section table follows that order (`createSections` in LLVM's
    // `Writer.cpp`, "try to match the section order used by link.exe"). Sorting
    // before placement means the section indices, the relocations and the PDB's
    // section map all speak the same numbering (段階4-B-xxxv).
    // The linker's own chunk needs a section to sit at the front of, even when
    // no input brought one: `lld-link` creates `.rdata` for it in that case.
    if !misc_chunk.is_empty() && !groups.iter().any(|group| group.name == b".rdata") {
        groups.push(Group {
            name: b".rdata".to_vec(),
            pieces: Vec::new(),
            uninit: Vec::new(),
            merged_chars: Some(IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ),
        });
    }
    groups.sort_by(|a, b| {
        (section_rank(&a.name), a.name.as_slice()).cmp(&(section_rank(&b.name), b.name.as_slice()))
    });

    // O(n) stable bucket/counting sort by `(place, full)` — most output
    // sections have only 1..60 distinct subsection names across 100k+ pieces,
    // avoiding O(n log n) byte-slice comparisons and multi-pass merge copies.
    fn sort_pieces<'a>(pieces: &mut Vec<Piece<'a>>) {
        if pieces.len() <= 1 {
            return;
        }
        let first = (pieces[0].place, pieces[0].full);
        let mut sorted = true;
        let mut prev = first;
        for p in &pieces[1..] {
            let cur = (p.place, p.full);
            if cur < prev {
                sorted = false;
                break;
            }
            prev = cur;
        }
        if sorted {
            return;
        }
        let mut key_to_bucket: FastMap<(u8, &'a [u8]), u32> = FastMap::default();
        let mut keys: Vec<(u8, &'a [u8])> = Vec::new();
        let mut bucket_of: Vec<u32> = Vec::with_capacity(pieces.len());
        for p in pieces.iter() {
            let k = (p.place, p.full);
            let b = match key_to_bucket.get(&k).copied() {
                Some(b) => b,
                None => {
                    let b = keys.len() as u32;
                    key_to_bucket.insert(k, b);
                    keys.push(k);
                    b
                }
            };
            bucket_of.push(b);
        }
        if keys.len() > 4096 {
            pieces.sort_by(|a, b| (a.place, a.full).cmp(&(b.place, b.full)));
            return;
        }
        let mut order: Vec<u32> = (0..keys.len() as u32).collect();
        order.sort_by(|&a, &b| keys[a as usize].cmp(&keys[b as usize]));
        let mut rank_of = vec![0usize; keys.len()];
        for (rank, &old) in order.iter().enumerate() {
            rank_of[old as usize] = rank;
        }
        let mut counts = vec![0usize; keys.len()];
        for &b in &bucket_of {
            counts[rank_of[b as usize]] += 1;
        }
        let mut offsets = vec![0usize; keys.len()];
        let mut acc = 0usize;
        for (r, &c) in counts.iter().enumerate() {
            offsets[r] = acc;
            acc += c;
        }
        let mut out: Vec<std::mem::MaybeUninit<Piece<'a>>> = Vec::with_capacity(pieces.len());
        // SAFETY: Every slot in `0..pieces.len()` is written once below.
        unsafe {
            out.set_len(pieces.len());
        }
        for (piece, b) in pieces.drain(..).zip(bucket_of) {
            let r = rank_of[b as usize];
            let pos = offsets[r];
            offsets[r] = pos + 1;
            out[pos].write(piece);
        }
        // SAFETY: All slots in `out` were initialized.
        let sorted_vec = unsafe {
            let mut md = std::mem::ManuallyDrop::new(out);
            Vec::from_raw_parts(md.as_mut_ptr().cast::<Piece<'a>>(), md.len(), md.capacity())
        };
        *pieces = sorted_vec;
    }

    struct CopyPiece {
        input: usize,
        section: usize,
        prev_end: usize,
        offset: usize,
        pad: u8,
    }
    struct PlannedGroup {
        name: Vec<u8>,
        characteristics: u32,
        total_len: usize,
        virtual_extra: u32,
        copies: Vec<CopyPiece>,
    }

    let misc_gi =
        if misc_chunk.is_empty() { None } else { groups.iter().position(|g| g.name == b".rdata") };
    let misc_at: Option<(usize, usize)> = misc_gi.map(|gi| (gi, 0));

    // Plan all non-`.pdata` groups concurrently (sorting pieces, computing
    // offsets, and scattering `placed`), then plan `.pdata` once `.text`
    // placements are visible in `placed`.
    t_lg_merge.stop();
    let mut t_lg_plan = timer.handle().child("lg_plan");
    let placed_ptrs: Vec<usize> = placed.iter_mut().map(|v| v.as_mut_ptr() as usize).collect();
    let plan_one_group = |gi: usize,
                          mut group: Group<'a>,
                          has_misc: bool,
                          placed_ptrs: &[usize]|
     -> Result<PlannedGroup, String> {
        sort_pieces(&mut group.pieces);
        sort_pieces(&mut group.uninit);
        let mut cursor = if has_misc { misc_chunk.len() } else { 0 };
        let merged = group.merged_chars.is_some();
        let mut characteristics = group.merged_chars.unwrap_or(0);
        let mut copies = Vec::with_capacity(group.pieces.len());
        for piece in group.pieces {
            let kind =
                piece.characteristics & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA);
            let have = characteristics & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA);
            if !merged && have != 0 && kind != 0 && have != kind {
                let input = &inputs[piece.input];
                let sec = &input.object.sections[piece.section];
                let label = format!("{}({})", input.name, display(sec.name));
                return Err(format!(
                    "{label}: a section of this name is already {}, so it cannot hold {}",
                    if have & IMAGE_SCN_CNT_CODE != 0 { "code" } else { "data" },
                    if kind & IMAGE_SCN_CNT_CODE != 0 { "code" } else { "data" }
                ));
            }
            let offset = align_to(cursor as u64, piece.align as u64) as usize;
            let end = offset + piece.extent;
            let pad = if kind & IMAGE_SCN_CNT_CODE != 0 { 0xcc } else { 0 };
            // SAFETY: Every `(piece.input, piece.section)` pair is unique across all groups.
            unsafe {
                let row = placed_ptrs[piece.input] as *mut Option<(usize, usize)>;
                *row.add(piece.section) = Some((gi, offset));
            }
            copies.push(CopyPiece {
                input: piece.input,
                section: piece.section,
                prev_end: cursor,
                offset,
                pad,
            });
            cursor = end;
            if !merged {
                characteristics |= piece.characteristics;
            }
        }
        let total_len = cursor;
        for piece in group.uninit {
            let offset = align_to(cursor as u64, piece.align as u64) as usize;
            cursor = offset + piece.extent;
            if !merged {
                characteristics |= piece.characteristics;
            }
            // SAFETY: Every `(piece.input, piece.section)` pair is unique across all groups.
            unsafe {
                let row = placed_ptrs[piece.input] as *mut Option<(usize, usize)>;
                *row.add(piece.section) = Some((gi, offset));
            }
        }
        let virtual_extra = (cursor - total_len) as u32;
        Ok(PlannedGroup { name: group.name, characteristics, total_len, virtual_extra, copies })
    };

    let num_groups = groups.len();
    let mut non_pdata: Vec<(usize, Group<'a>)> = Vec::with_capacity(num_groups);
    let mut pdata_groups: Vec<(usize, Group<'a>)> = Vec::new();
    for (gi, group) in groups.into_iter().enumerate() {
        if group.name == b".pdata" {
            pdata_groups.push((gi, group));
        } else {
            non_pdata.push((gi, group));
        }
    }
    let mut planned_slots: Vec<Option<PlannedGroup>> = (0..num_groups).map(|_| None).collect();
    if non_pdata.len() > 1 {
        let non_pdata_ptrs: Vec<usize> = non_pdata.iter().map(|_| 0).collect();
        let _ = non_pdata_ptrs;
        let mut slots: Vec<Option<Group<'a>>> =
            non_pdata.into_iter().map(|(_, g)| Some(g)).collect();
        let gis: Vec<usize> =
            (0..num_groups).filter(|&gi| !pdata_groups.iter().any(|(pg, _)| *pg == gi)).collect();
        let slot_ptrs: usize = slots.as_mut_ptr() as usize;
        let results: Vec<Result<(usize, PlannedGroup), String>> = parallel_map(&gis, |&gi| {
            let idx = gis.iter().position(|&x| x == gi).unwrap();
            // SAFETY: Each `idx` is distinct across `gis`.
            let group =
                unsafe { (*(slot_ptrs as *mut Option<Group<'a>>).add(idx)).take().unwrap() };
            plan_one_group(gi, group, misc_gi == Some(gi), &placed_ptrs).map(|pg| (gi, pg))
        });
        for res in results {
            match res {
                Ok((gi, pg)) => planned_slots[gi] = Some(pg),
                Err(err) => fatal!("{err}"),
            }
        }
    } else {
        for (gi, group) in non_pdata {
            match plan_one_group(gi, group, misc_gi == Some(gi), &placed_ptrs) {
                Ok(pg) => planned_slots[gi] = Some(pg),
                Err(err) => fatal!("{err}"),
            }
        }
    }

    t_lg_plan.stop();
    let mut t_lg_pdata = timer.handle().child("lg_pdata");
    for (gi, mut group) in pdata_groups {
        // `.pdata` is the exception table: the loader finds a function's record
        // by binary-searching it in order of the function's address, so this
        // group cannot keep the name order every other group uses.
        let keys = parallel_map(&group.pieces, |piece| unwind_record_key(&inputs, &placed, piece));
        let mut order: Vec<((usize, usize), u32)> =
            keys.into_iter().enumerate().map(|(idx, key)| (key, idx as u32)).collect();
        let pieces_ref = &group.pieces;
        parallel_sort_by(&mut order, 8192, |a, b| {
            a.0.cmp(&b.0)
                .then_with(|| pieces_ref[a.1 as usize].full.cmp(pieces_ref[b.1 as usize].full))
        });
        let mut reordered: Vec<Piece<'a>> = Vec::with_capacity(group.pieces.len());
        let old = &group.pieces;
        for (_, idx) in order {
            let p = &old[idx as usize];
            reordered.push(Piece {
                full: p.full,
                input: p.input,
                section: p.section,
                characteristics: p.characteristics,
                align: p.align,
                extent: p.extent,
                place: p.place,
            });
        }
        group.pieces = reordered;
        sort_pieces(&mut group.uninit);
        let mut cursor = 0usize;
        let merged = group.merged_chars.is_some();
        let mut characteristics = group.merged_chars.unwrap_or(0);
        let mut copies = Vec::with_capacity(group.pieces.len());
        for piece in group.pieces {
            let kind =
                piece.characteristics & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA);
            let have = characteristics & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA);
            if !merged && have != 0 && kind != 0 && have != kind {
                let input = &inputs[piece.input];
                let sec = &input.object.sections[piece.section];
                let label = format!("{}({})", input.name, display(sec.name));
                fatal!(
                    "{label}: a section of this name is already {}, so it cannot hold {}",
                    if have & IMAGE_SCN_CNT_CODE != 0 { "code" } else { "data" },
                    if kind & IMAGE_SCN_CNT_CODE != 0 { "code" } else { "data" }
                );
            }
            let offset = align_to(cursor as u64, piece.align as u64) as usize;
            let end = offset + piece.extent;
            let pad = if kind & IMAGE_SCN_CNT_CODE != 0 { 0xcc } else { 0 };
            // SAFETY: Every `(piece.input, piece.section)` pair is unique across all groups.
            unsafe {
                let row = placed_ptrs[piece.input] as *mut Option<(usize, usize)>;
                *row.add(piece.section) = Some((gi, offset));
            }
            copies.push(CopyPiece {
                input: piece.input,
                section: piece.section,
                prev_end: cursor,
                offset,
                pad,
            });
            cursor = end;
            if !merged {
                characteristics |= piece.characteristics;
            }
        }
        let total_len = cursor;
        for piece in group.uninit {
            let offset = align_to(cursor as u64, piece.align as u64) as usize;
            cursor = offset + piece.extent;
            if !merged {
                characteristics |= piece.characteristics;
            }
            placed[piece.input][piece.section] = Some((gi, offset));
        }
        let virtual_extra = (cursor - total_len) as u32;
        planned_slots[gi] = Some(PlannedGroup {
            name: group.name,
            characteristics,
            total_len,
            virtual_extra,
            copies,
        });
    }
    let mut piece_pad: Vec<_> = placed.iter().map(|row| vec![(0, 0); row.len()]).collect();
    let mut section_pieces = Vec::with_capacity(num_groups);
    let mut sections = Vec::with_capacity(num_groups);
    for pg in planned_slots.into_iter().map(Option::unwrap) {
        let mut out = writer::OutputSection::new(pg.name, pg.characteristics);
        out.deferred_len = pg.total_len;
        out.virtual_extra = pg.virtual_extra;
        let mut pieces = Vec::with_capacity(pg.copies.len());
        for piece in pg.copies {
            piece_pad[piece.input][piece.section] =
                ((piece.offset - piece.prev_end) as u32, piece.pad);
            pieces.push((piece.offset, piece.input, piece.section));
        }
        sections.push(out);
        section_pieces.push(pieces);
    }
    t_lg_pdata.stop();

    /// Where a `.pdata` record's function will sit: the record's first field
    /// (`BeginAddress`) is a section-relative relocation to the function, and
    /// that function's output section is already placed by the time this group
    /// is reached. A record that cannot be answered sorts last, by name, so the
    /// order stays a property of the input and never of a hash or a thread.
    fn unwind_record_key(
        inputs: &[Input<'_>],
        placed: &[Vec<Option<(usize, usize)>>],
        piece: &Piece<'_>,
    ) -> (usize, usize) {
        const UNANSWERED: usize = usize::MAX;
        let input = &inputs[piece.input];
        let section = &input.object.sections[piece.section];
        for reloc in section.relocations {
            if reloc.virtual_address.get() != 0 {
                continue;
            }
            // `rustc` writes the record's first field as `ADDR32NB` against the
            // `.text` section symbol; clang's objects use `SECREL` against the
            // function's own section. Both are seen in real inputs.
            let kind = reloc.symbol_type.get();
            if kind != IMAGE_REL_AMD64_SECREL && kind != IMAGE_REL_AMD64_ADDR32NB {
                continue;
            }
            let Some(symbol) = input.object.symbol_at(reloc.symbol_table_index.get() as usize)
            else {
                continue;
            };
            let index = symbol.record.section_number.get();
            if index == 0 {
                continue;
            }
            if let Some(Some((group, offset))) =
                placed[piece.input].get(index as usize - 1).copied()
            {
                // `(section, offset)` orders the same way as the RVA the record
                // will hold, because sections are placed in table order.
                return (group, offset + symbol.record.value.get() as usize);
            }
        }
        (UNANSWERED, 0)
    }

    // A common definition occupies memory and stores no bytes: C's tentative
    // definitions (`int x;`) and the CRT's `__dyn_tls_init_callback` are written
    // that way. One name takes the largest size asked for anywhere, as
    // `lld-link` does, and the room goes at the end of the image's `.data`, in
    // the part that occupies memory and stores no bytes in the file: `lld-link`
    // puts them there rather than in a `.bss` of their own, which is why its
    // image carries four sections fewer (段階2-BSSSEC).
    //
    // A common is a request for room, not a definition: where some input
    // actually defines the name, the definition's own size is all the room
    // the image gives and the requests ask for nothing (`COFF-TEST
    // common-symbols.sh`, C4d -- `lld-link` keeps a common only where no
    // definition won, and a 64 KiB request beside a four-byte definition adds
    // no page to its image). The room is then also the wrong answer to give:
    // a reference beyond the definition reads zero in mold's generous image
    // where MSVC and `lld-link` fail the process.
    let _t_lg_commons = timer.handle().child("lg_commons");
    let mut commons: FastMap<&'a [u8], Definition> = FastMap::default();
    if !common_sizes.is_empty() {
        let gi = sections.iter().position(|s| s.name == b".data").unwrap_or_else(|| {
            sections.push(writer::OutputSection::new(
                b".data".to_vec(),
                crate::coff::IMAGE_SCN_CNT_INITIALIZED_DATA
                    | crate::coff::IMAGE_SCN_MEM_READ
                    | crate::coff::IMAGE_SCN_MEM_WRITE,
            ));
            sections.len() - 1
        });
        // Sorted so the layout does not depend on the map's ordering.
        let mut names: Vec<&'a [u8]> = common_sizes.keys().copied().collect();
        names.sort_unstable();
        let mut at = sections[gi].virtual_len();
        for name in names {
            at = align_to(at as u64, 8) as usize;
            commons.insert(
                name,
                Definition { section: gi, offset: at as u32, file: usize::MAX, public_type: None },
            );
            at += common_sizes[name] as usize;
        }
        sections[gi].virtual_extra += (at - sections[gi].virtual_len()) as u32;
    }

    // The header counts the room the image leaves zero in the section the loader
    // treats as uninitialized, which is the one named `.bss`. `lld-link` folds an
    // input `.bss` into `.data`, leaves the `CNT_UNINITIALIZED_DATA` bit on that
    // section, and still reports `SizeOfUninitializedData: 0` for it: measured on
    // a four-byte `.bss`, lld says 0 while counting by the bit said 4, and the
    // `bss` fixture shows the bit set on lld's `.data` too (段階2-BSSSEC).
    let uninitialized_data =
        sections.iter().filter(|s| s.name == b".bss").map(|s| s.virtual_len() as u32).sum();

    timer.stop();
    Link {
        sym_table: Arc::new(sym_table),
        comdats,
        inputs,
        sections,
        placed,
        piece_pad,
        section_pieces,
        uninitialized_data,
        commons,
        misc_chunk: misc_at,
        folded,
        folded_sections,
        fold_rows,
    }
}

/// The output section with this name, added when the image does not have one
/// yet.
pub(crate) fn find_or_add(link: &mut Link<'_>, name: &[u8], characteristics: u32) -> usize {
    if let Some(gi) = link.sections.iter().position(|s| s.name == name) {
        return gi;
    }
    link.sections.push(writer::OutputSection::new(name.to_vec(), characteristics));
    link.sections.len() - 1
}

/// Aligns a synthetic append and returns its section-relative offset.
/// Materializes any trailing uninitialized BSS extent (`virtual_extra`) as
/// explicit zero bytes first so the appended data never aliases BSS symbols.
pub(crate) fn append_tail(sec: &mut writer::OutputSection, align: usize, pad_byte: u8) -> usize {
    if sec.virtual_extra > 0 {
        sec.contents.resize(sec.contents.len() + sec.virtual_extra as usize, 0);
        sec.virtual_extra = 0;
    }
    let base = align_to(sec.raw_len() as u64, align as u64) as usize;
    sec.contents.resize(base - sec.deferred_len, pad_byte);
    base
}

fn read_section_u32(
    link: &Link<'_>,
    sections: &[writer::OutputSection],
    misc_bytes: &[u8],
    section: usize,
    offset: usize,
) -> Option<u32> {
    let sec = sections.get(section)?;
    let end = offset.checked_add(4)?;
    let bytes = if offset >= sec.deferred_len {
        sec.contents.get(offset - sec.deferred_len..end - sec.deferred_len)?
    } else if let Some((gi, at)) = link.misc_chunk
        && gi == section
        && offset >= at
        && end - at <= misc_bytes.len()
    {
        &misc_bytes[offset - at..end - at]
    } else {
        let pieces = link.section_pieces.get(section)?;
        let index = pieces.partition_point(|&(start, _, _)| start <= offset);
        let (start, oi, si) = *pieces.get(index.checked_sub(1)?)?;
        link.inputs[oi].object.sections[si].contents.get(offset - start..end - start)?
    };
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

/// The data directories the header should name, in index order so the list
/// does not depend on a map's ordering. An entry whose subject the image does
/// not contain is left out: the format reads a zeroed entry as "there is none
/// of these", which is true and is what `lld-link` writes too.
pub(crate) fn named_directories(
    link: &Link<'_>,
    misc_bytes: &[u8],
    definitions: &Definitions<'_>,
    provided: &HashMap<Vec<u8>, Definition>,
    plan: Option<&ImportPlan>,
) -> Vec<(u32, writer::DirectoryRef)> {
    use crate::coff::{
        IMAGE_DIRECTORY_ENTRY_EXCEPTION, IMAGE_DIRECTORY_ENTRY_IAT,
        IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG, IMAGE_DIRECTORY_ENTRY_TLS,
    };
    let sections = &link.sections;
    let mut out: Vec<(u32, writer::DirectoryRef)> = Vec::new();

    // [12]: the address tables the loader overwrites. `import::plan` puts the
    // tables of every DLL next to each other so this can be one range.
    if let Some(plan) = plan {
        out.push((
            IMAGE_DIRECTORY_ENTRY_IAT,
            writer::DirectoryRef {
                section: plan.section,
                offset: (plan.base + plan.iat.0) as u32,
                size: plan.iat.1 as u32,
            },
        ));
    }

    // [3]: `.pdata` is the runtime function table, whole. A link of plain C
    // with no unwind info has no such section, and the entry stays out.
    if let Some((index, section)) =
        sections.iter().enumerate().find(|(_, section)| section.name == b".pdata")
        && section.raw_len() != 0
    {
        out.push((
            IMAGE_DIRECTORY_ENTRY_EXCEPTION,
            writer::DirectoryRef { section: index, offset: 0, size: section.raw_len() as u32 },
        ));
    }

    // [10] and [9] name structures the CRT provides, found by their well-known
    // names. The name COFF carries is `_load_config_used` -- one underscore,
    // as measured in `libcmt.lib(loadcfg.obj)`, where it sits in a `.rdata`
    // COMDAT whose auxiliary record says 0x140 bytes -- while C source writes
    // the double-underscore form, so both are asked. The configuration says
    // how long it is in its own first field, which is what lets a linker
    // follow the version the object was built for rather than guess one. The
    // TLS directory has no length of its own: it is four address fields plus
    // two four-byte ones, which is 40 bytes in PE32+ as well -- measured
    // against the CRT, where `_tls_used` sits at 0x180 of a `.rdata` that
    // holds exactly 40 bytes from there to its end.
    for (index, names, fallback) in [
        (
            IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG,
            [b"_load_config_used".as_slice(), b"__load_config_used".as_slice()].as_slice(),
            0u32,
        ),
        (IMAGE_DIRECTORY_ENTRY_TLS, [b"_tls_used".as_slice()].as_slice(), 40),
    ] {
        let found = names
            .iter()
            .filter_map(|name| provided.get(*name).or_else(|| definitions.get(name)))
            .next();
        let Some(definition) = found else { continue };
        let Some(section) = sections.get(definition.section) else { continue };
        let start = definition.offset as usize;
        if start + 4 > section.raw_len() {
            continue;
        }
        let size = if index == IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG {
            let Some(declared) =
                read_section_u32(link, sections, misc_bytes, definition.section, start)
            else {
                continue;
            };
            declared
        } else {
            fallback
        };
        if size == 0 || start + size as usize > section.raw_len() {
            fatal!(
                "mold-link: a load configuration or TLS directory at offset {:#x} of {} declares \
                 {} bytes, which the section's {} bytes do not hold",
                definition.offset,
                String::from_utf8_lossy(&section.name),
                size,
                section.raw_len()
            );
        }
        out.push((
            index,
            writer::DirectoryRef { section: definition.section, offset: definition.offset, size },
        ));
    }

    out.sort_unstable_by_key(|(index, _)| *index);
    out
}
