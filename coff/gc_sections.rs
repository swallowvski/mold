//! COMDAT reachability for /OPT:REF.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use portable_atomic::AtomicU64;

use crate::coff::*;
use crate::comdat;
use crate::guard::is_guard_metadata_section;
use crate::hash::FastMap;
use crate::input_files::Input;
use crate::parallel::{global_pool, parallel_for_range, parallel_map};
use crate::symbols::{NO_SYM, SymId, SymbolTable};

/// `/OPT:REF`: drop the COMDAT groups no live code or data can reach.
///
/// The walk starts from the names the link was told to need -- the entry point
/// and every forced reference -- and follows the relocations of those sections,
/// and of the sections those reach. Only sections that head a COMDAT group are
/// candidates: measured against `lld-link`, a section that belongs to no group
/// is kept whether anything reaches it or not. A group's associative half (a
/// function's unwind data, say) goes with its head.
///
/// Nothing here depends on hash order: the roots are taken in the order they
/// were named, a name resolves to the first input that defines it, and the
/// candidates are visited in input order.
pub(crate) fn drop_unreachable<'a>(
    inputs: &[Input<'a>],
    sym_table: &SymbolTable<'a>,
    comdats: &[Vec<Option<comdat::Comdat<'a>>>],
    dropped: &mut [Vec<bool>],
    children: &[Vec<Vec<usize>>],
    roots: &[Vec<u8>],
    aliases: &HashMap<Vec<u8>, Vec<u8>>,
) {
    const COMDAT_BIT: u32 = 1 << 31;
    let def_sec: Vec<AtomicU64> = (0..sym_table.len()).map(|_| AtomicU64::new(u64::MAX)).collect();
    let input_chunk = (inputs.len() / 64).clamp(1, 16);
    parallel_for_range(inputs.len(), input_chunk, |lo, hi| {
        for oi in lo..hi {
            let input = &inputs[oi];
            let object_rank = (oi as u64) << 32;
            let record = |id: SymId, section_rank: u32| {
                let slot = &def_sec[id as usize];
                // This worker visits an object's symbol records before its
                // COMDAT heads. Keep its first offer, even if a later record
                // names a lower-numbered section.
                if slot.load(Ordering::Relaxed) >> 32 > oi as u64 {
                    slot.fetch_min(object_rank | u64::from(section_rank), Ordering::Relaxed);
                }
            };
            for (pos, sym) in input.object.symbols.iter().enumerate() {
                let section = sym.record.section_number.get();
                if section > 0
                    && dropped[oi].get((section - 1) as usize) == Some(&false)
                    && sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                    && !sym.name.is_empty()
                {
                    record(sym_table.obj_sym_ids[oi][pos], (section - 1) as u32);
                }
            }
            for (si, group) in comdats[oi].iter().enumerate() {
                if !dropped[oi][si]
                    && group.as_ref().is_some_and(|g| g.parent.is_none() && g.is_external)
                {
                    record(sym_table.comdat_key_ids[oi][si], COMDAT_BIT | si as u32);
                }
            }
        }
    });

    let direct = |id: SymId| {
        let packed = def_sec[id as usize].load(Ordering::Relaxed);
        (packed != u64::MAX).then_some(((packed >> 32) as u32, packed as u32 & !COMDAT_BIT))
    };
    // Directive names need not have a symbol record of their own, notably
    // /INCLUDE roots and intermediate names in an alias chain.
    let lookup_exact = |name: &[u8]| {
        if let Some(section) = sym_table.lookup(name).and_then(direct) {
            return Some(section);
        }
        let mut cur = aliases.get(name)?.as_slice();
        for _ in 0..7 {
            if let Some(section) = sym_table.lookup(cur).and_then(direct) {
                return Some(section);
            }
            cur = aliases.get(cur)?.as_slice();
        }
        None
    };
    let lookup_section = |name: &[u8]| {
        lookup_exact(name).or_else(|| name.strip_prefix(b"__imp_").and_then(lookup_exact))
    };
    let alias_def: FastMap<SymId, (u32, u32)> = aliases
        .keys()
        .filter_map(|name| {
            let id = sym_table.lookup(name)?;
            lookup_section(name.as_slice()).map(|at| (id, at))
        })
        .collect();

    let resolve_obj = |oi: usize| {
        inputs[oi]
            .object
            .symbols
            .iter()
            .enumerate()
            .map(|(pos, sym)| {
                const UNRESOLVED: (u32, u32) = (u32::MAX, u32::MAX);
                if sym.name.is_empty() {
                    return UNRESOLVED;
                }
                let section = sym.record.section_number.get();
                if section > 0 && dropped[oi].get((section - 1) as usize) == Some(&false) {
                    return (oi as u32, (section - 1) as u32);
                }
                let id = sym_table.obj_sym_ids[oi][pos];
                let is_dropped_external_comdat = section > 0
                    && comdats[oi]
                        .get((section - 1) as usize)
                        .and_then(Option::as_ref)
                        .is_some_and(|g| g.is_external);
                let target = if sym.record.storage_class == IMAGE_SYM_CLASS_STATIC
                    && is_dropped_external_comdat
                {
                    None
                } else if id == NO_SYM {
                    // A local definition in a discarded section could previously
                    // reach a kept definition of the same name.
                    lookup_section(sym.name)
                } else {
                    direct(id)
                        .or_else(|| alias_def.get(&id).copied())
                        .or_else(|| sym.name.strip_prefix(b"__imp_").and_then(lookup_exact))
                };
                if let Some(hit) = target {
                    return hit;
                }
                if section > 0 {
                    let mut head_si = (section - 1) as usize;
                    for _ in 0..8 {
                        let Some(parent) = comdats[oi]
                            .get(head_si)
                            .and_then(Option::as_ref)
                            .and_then(|g| g.parent)
                        else {
                            break;
                        };
                        head_si = parent;
                    }
                    let key_id =
                        sym_table.comdat_key_ids[oi].get(head_si).copied().unwrap_or(NO_SYM);
                    if key_id != NO_SYM
                        && let Some(winner) =
                            direct(key_id).or_else(|| alias_def.get(&key_id).copied())
                    {
                        return winner;
                    }
                }
                UNRESOLVED
            })
            .collect::<Vec<_>>()
    };
    let resolved_syms: Vec<Vec<(u32, u32)>> = if inputs.len() < 16 {
        (0..inputs.len()).map(resolve_obj).collect()
    } else {
        let objects: Vec<usize> = (0..inputs.len()).collect();
        parallel_map(&objects, |&oi| resolve_obj(oi))
    };

    // Reaching any section keeps its entire associative component. Run a
    // parallel wavefront BFS using an atomic byte array so all 2.8M+
    // relocation edges are traversed across all worker cores.
    let mut sec_base: Vec<usize> = Vec::with_capacity(inputs.len() + 1);
    let mut total_secs = 0usize;
    for input in inputs {
        sec_base.push(total_secs);
        total_secs += input.object.sections.len();
    }
    sec_base.push(total_secs);
    let kept: Vec<std::sync::atomic::AtomicU8> =
        (0..total_secs).map(|_| std::sync::atomic::AtomicU8::new(0)).collect();

    #[allow(clippy::too_many_arguments)]
    fn mark_component(
        stack: &mut Vec<usize>,
        start: (usize, usize),
        comdats: &[Vec<Option<comdat::Comdat<'_>>>],
        sec_base: &[usize],
        kept: &[std::sync::atomic::AtomicU8],
        dropped: &[Vec<bool>],
        children: &[Vec<Vec<usize>>],
        out: &mut Vec<(u32, u32)>,
    ) {
        let (oi, mut root) = start;
        let base = sec_base[oi];
        if !dropped[oi][start.1] && kept[base + start.1].load(Ordering::Relaxed) != 0 {
            return;
        }
        while let Some(parent) = comdats[oi][root].as_ref().and_then(|g| g.parent) {
            if dropped[oi][parent] {
                break;
            }
            root = parent;
        }
        stack.clear();
        stack.push(root);
        if root != start.1 {
            stack.push(start.1);
        }
        while let Some(si) = stack.pop() {
            if dropped[oi][si] {
                continue;
            }
            let slot = &kept[base + si];
            if slot.load(Ordering::Relaxed) != 0 || slot.swap(1, Ordering::Relaxed) != 0 {
                continue;
            }
            out.push((oi as u32, si as u32));
            for &half in &children[oi][si] {
                if !dropped[oi][half] && kept[base + half].load(Ordering::Relaxed) == 0 {
                    stack.push(half);
                }
            }
        }
    }

    let mut stack = Vec::new();
    let mut frontier: Vec<(u32, u32)> = if inputs.len() >= 128 {
        let num_chunks = (global_pool().num_workers + 1).min(inputs.len());
        let chunk_ids: Vec<usize> = (0..num_chunks).collect();
        let parts = parallel_map(&chunk_ids, |&c| {
            let lo = c * inputs.len() / num_chunks;
            let hi = (c + 1) * inputs.len() / num_chunks;
            let mut local_stack = Vec::new();
            let mut local_frontier = Vec::new();
            for (oi, input) in inputs.iter().enumerate().take(hi).skip(lo) {
                for (si, sec) in input.object.sections.iter().enumerate() {
                    if dropped[oi][si] || comdats[oi][si].is_some() {
                        continue;
                    }
                    let ch = sec.record.characteristics.get();
                    if sec.name.starts_with(b".drectve")
                        || sec.name.starts_with(b".debug$")
                        || is_guard_metadata_section(sec.name)
                        || ch & IMAGE_SCN_LNK_REMOVE != 0
                    {
                        continue;
                    }
                    mark_component(
                        &mut local_stack,
                        (oi, si),
                        comdats,
                        &sec_base,
                        &kept,
                        dropped,
                        children,
                        &mut local_frontier,
                    );
                }
            }
            local_frontier
        });
        let total: usize = parts.iter().map(Vec::len).sum();
        let mut merged = Vec::with_capacity(total);
        for part in parts {
            merged.extend(part);
        }
        merged
    } else {
        let mut f = Vec::new();
        for (oi, input) in inputs.iter().enumerate() {
            for (si, sec) in input.object.sections.iter().enumerate() {
                if dropped[oi][si] || comdats[oi][si].is_some() {
                    continue;
                }
                let ch = sec.record.characteristics.get();
                if sec.name.starts_with(b".drectve")
                    || sec.name.starts_with(b".debug$")
                    || is_guard_metadata_section(sec.name)
                    || ch & IMAGE_SCN_LNK_REMOVE != 0
                {
                    continue;
                }
                mark_component(
                    &mut stack,
                    (oi, si),
                    comdats,
                    &sec_base,
                    &kept,
                    dropped,
                    children,
                    &mut f,
                );
            }
        }
        f
    };
    for name in roots {
        if let Some((oi2, si2)) = lookup_section(name) {
            mark_component(
                &mut stack,
                (oi2 as usize, si2 as usize),
                comdats,
                &sec_base,
                &kept,
                dropped,
                children,
                &mut frontier,
            );
        }
    }
    drop(def_sec);
    drop(alias_def);
    while !frontier.is_empty() {
        if frontier.len() >= 256 {
            let chunk_size = (frontier.len() / 32).clamp(32, 512);
            let chunks: Vec<&[(u32, u32)]> = frontier.chunks(chunk_size).collect();
            let next_parts = parallel_map(&chunks, |chunk| {
                let mut local_stack = Vec::new();
                let mut local_next = Vec::new();
                for &(oi, si) in *chunk {
                    let oi = oi as usize;
                    let si = si as usize;
                    let syms = &resolved_syms[oi];
                    for reloc in inputs[oi].object.sections[si].relocations {
                        let record = reloc.symbol_table_index.get() as usize;
                        let Some(pos) = inputs[oi]
                            .object
                            .sym_index_to_pos
                            .get(record)
                            .copied()
                            .filter(|&pos| pos != u32::MAX)
                        else {
                            continue;
                        };
                        let (oi2, si2) = syms[pos as usize];
                        if oi2 == u32::MAX {
                            continue;
                        }
                        let (oi2, si2) = (oi2 as usize, si2 as usize);
                        if kept[sec_base[oi2] + si2].load(Ordering::Relaxed) == 0 {
                            mark_component(
                                &mut local_stack,
                                (oi2, si2),
                                comdats,
                                &sec_base,
                                &kept,
                                dropped,
                                children,
                                &mut local_next,
                            );
                        }
                    }
                }
                local_next
            });
            frontier.clear();
            for part in next_parts {
                frontier.extend(part);
            }
        } else {
            let cur = std::mem::take(&mut frontier);
            for (oi, si) in cur {
                let oi = oi as usize;
                let si = si as usize;
                let syms = &resolved_syms[oi];
                for reloc in inputs[oi].object.sections[si].relocations {
                    let record = reloc.symbol_table_index.get() as usize;
                    let Some(pos) = inputs[oi]
                        .object
                        .sym_index_to_pos
                        .get(record)
                        .copied()
                        .filter(|&pos| pos != u32::MAX)
                    else {
                        continue;
                    };
                    let (oi2, si2) = syms[pos as usize];
                    if oi2 == u32::MAX {
                        continue;
                    }
                    let (oi2, si2) = (oi2 as usize, si2 as usize);
                    if kept[sec_base[oi2] + si2].load(Ordering::Relaxed) == 0 {
                        mark_component(
                            &mut stack,
                            (oi2, si2),
                            comdats,
                            &sec_base,
                            &kept,
                            dropped,
                            children,
                            &mut frontier,
                        );
                    }
                }
            }
        }
    }

    let dropped_ptr = dropped.as_mut_ptr() as usize;
    let sec_base_ref = &sec_base;
    let kept_ref = &kept;
    parallel_for_range(inputs.len(), input_chunk, |lo, hi| {
        for oi in lo..hi {
            // SAFETY: Each `oi` in `0..inputs.len()` is owned by one worker.
            let d = unsafe { &mut *(dropped_ptr as *mut Vec<bool>).add(oi) };
            let groups_of_input = &comdats[oi];
            let base = sec_base_ref[oi];
            for (si, group) in groups_of_input.iter().enumerate() {
                if d[si] {
                    continue;
                }
                if group.is_some() && kept_ref[base + si].load(Ordering::Relaxed) == 0 {
                    d[si] = true;
                }
            }
            loop {
                let mut changed = false;
                for (si, group) in groups_of_input.iter().enumerate() {
                    let Some(parent) = group.as_ref().and_then(|g| g.parent) else { continue };
                    if d[parent] && !d[si] {
                        d[si] = true;
                        changed = true;
                    }
                }
                if !changed {
                    break;
                }
            }
        }
    });
}
