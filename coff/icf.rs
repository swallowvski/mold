//! Identical COMDAT folding for /OPT:ICF.

use mold_common::parallel::SyncUnsafeCell;
use xxhash_rust::xxh3;

use crate::coff::*;
use crate::comdat;
use crate::guard::is_guard_metadata_section;
use crate::hash::{FastHasher, IdentityBuildHasher, IdentityMap, SHARDS, shard_of};
use crate::input_files::Input;
use crate::layout::name_base;
use crate::parallel::{parallel_bucket_shards, parallel_for_range, parallel_map, parallel_sort_by};
use crate::symbols::{NO_SYM, SymId, SymbolTable};

/// The sections whose identity the program may notice, input by input, the
/// way `lld-link`'s `findKeepUniqueSections` decides it.
///
/// Each `.llvm_addrsig` entry is a ULEB128 naming one symbol of the object --
/// counted the way the symbol *iterator* counts, skipping auxiliary records:
/// measured on an object whose table holds `?twin@@YAHXZ` at raw record 10
/// and `use_a` at the tenth non-aux entry, `lld-link` folded the twin, so the
/// number can only mean `use_a`. `lld-link` stops the link on an index past
/// the table; here such an entry is ignored and the read carries on, and the
/// survivor of a malformed byte ends the list.
///
/// An object without the table is taken as address-significant throughout, as
/// it is by `lld-link`: "conservatively mark all of its symbols". That is
/// what kept the MSVC CRT objects -- they carry no table at all -- out of the
/// folds that corrupted the first version of this pass.
pub(crate) fn address_significant(input: &Input<'_>) -> Vec<bool> {
    let mut marks = vec![true; input.object.sections.len()];
    let Some(section) =
        input.object.sections.iter().find(|s| name_base(s.name) == b".llvm_addrsig")
    else {
        return marks;
    };
    for slot in marks.iter_mut() {
        *slot = false;
    }
    let bytes = section.contents;
    let mut at = 0;
    while at < bytes.len() {
        let mut value: usize = 0;
        let mut shift = 0;
        loop {
            let Some(&byte) = bytes.get(at) else { return marks };
            at += 1;
            let Some(bits) = usize::from(byte & 0x7f).checked_shl(shift) else {
                return marks;
            };
            value |= bits;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 28 {
                return marks; // an index past any real table
            }
        }
        if let Some(sym) = input.object.symbols.get(value) {
            let sec = sym.record.section_number.get();
            if sec > 0
                && let Some(slot) = marks.get_mut(sec as usize - 1)
            {
                *slot = true;
            }
        }
    }
    marks
}

/// `/OPT:ICF`: the copies of a COMDAT group that are exact twins of a group
/// that came earlier, in the order the groups were seen.
///
/// Measured against `lld-link` on inline functions shared by two objects
/// (段階4-ICF1): `?twin@@YAHXZ` and `?mirror@@YAHXZ`, each six bytes of
/// `mov eax,42; ret`, fold onto the earlier address and both names answer it
/// -- the reference linker's own map lists the folded name at the survivor's
/// address, and the program still returns the sum of both calls. Two bodies
/// that call *different* definitions (one through `?g@@`, one through `?k@@`)
/// do not fold; the same two bodies calling the *same* `?g@@` do; and three
/// identical bytes of a plain, non-group function are never folded, however
/// equal they are.
///
/// Who may fold follows `lld-link`'s `ICF::isEligible`: only a COMDAT of the
/// `ANY` kind, and never a writable one -- the CRT's zero-filled variables
/// (`_OptionsStorage` and friends) are `ANY` groups of identical bytes, and
/// folding them made one variable answer where another was stored, crashing
/// the static-CRT image (measured the hard way, exit 0xC0000005). A group
/// that names a member an address-significance table lists keeps its
/// identity too, and the comparison ignores what `lld-link` ignores: debug
/// bytes and the control-flow-guard metadata, which name their own function.
///
/// A group's identity is its sections together -- the head and its halves,
/// each called by what stands before the `$` -- and two groups are twins when
/// every section matches another in name, characteristics, bytes, and
/// relocations one for one: same kind, same place, and the same answer where
/// the relocation points. "The same answer" is a role inside the group (the
/// unwind half of this very function), the same name as the link resolves it
/// -- after the folds found so far, which is how two groups become twins when
/// the separate definitions their bodies call have themselves folded
/// together, the walk `lld-link` does through representatives
/// (`replaceWithRepresentative`) -- the same section of the same input for
/// anything file-local, or the same name no object defines. The split runs
/// until it stops finding twins; eight rounds bound it for good measure.
pub(crate) fn fold_comdat_twins<'a>(
    inputs: &[Input<'a>],
    sym_table: &SymbolTable<'a>,
    comdats: &[Vec<Option<comdat::Comdat<'a>>>],
    children: &[Vec<Vec<usize>>],
    dropped: &[Vec<bool>],
    keep_unique: &[Vec<bool>],
) -> Vec<((usize, usize), (usize, usize))> {
    use std::hash::{Hash, Hasher};

    // Debug and guard metadata follow the group when it folds. Their bytes
    // and relocations are excluded from the comparison.
    fn icf_sections(
        inputs: &[Input<'_>],
        children: &[Vec<Vec<usize>>],
        dropped: &[Vec<bool>],
        oi: usize,
        head: usize,
        sections: &mut Vec<usize>,
    ) {
        sections.clear();
        sections.push(head);
        sections.extend(children[oi][head].iter().copied().filter(|&si| {
            let name = inputs[oi].object.sections[si].name;
            !dropped[oi][si] && !name.starts_with(b".debug") && !is_guard_metadata_section(name)
        }));
    }

    fn static_tag(comdats: &[Option<comdat::Comdat<'_>>], at: i32, sections: &[usize]) -> u8 {
        if at <= 0 {
            6
        } else if sections.contains(&(at as usize - 1)) {
            3
        } else if comdats.get(at as usize - 1).and_then(Option::as_ref).is_some_and(|g| g.is_external) {
            4
        } else {
            5
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn static_eq(
        inputs: &[Input<'_>],
        comdats: &[Vec<Option<comdat::Comdat<'_>>>],
        children: &[Vec<Vec<usize>>],
        dropped: &[Vec<bool>],
        a: (usize, usize),
        b: (usize, usize),
        secs_a: &mut Vec<usize>,
        secs_b: &mut Vec<usize>,
    ) -> bool {
        icf_sections(inputs, children, dropped, a.0, a.1, secs_a);
        icf_sections(inputs, children, dropped, b.0, b.1, secs_b);
        if secs_a.len() != secs_b.len() {
            return false;
        }
        let (oi_a, oi_b) = (a.0, b.0);
        let pos_a = &inputs[oi_a].object.sym_index_to_pos;
        let pos_b = &inputs[oi_b].object.sym_index_to_pos;
        for (&si_a, &si_b) in secs_a.iter().zip(secs_b.iter()) {
            let sec_a = &inputs[oi_a].object.sections[si_a];
            let sec_b = &inputs[oi_b].object.sections[si_b];
            if sec_a.record.characteristics.get() != sec_b.record.characteristics.get()
                || name_base(sec_a.name) != name_base(sec_b.name)
                || sec_a.contents != sec_b.contents
                || sec_a.relocations.len() != sec_b.relocations.len()
            {
                return false;
            }
            for (ra, rb) in sec_a.relocations.iter().zip(sec_b.relocations) {
                if ra.symbol_type.get() != rb.symbol_type.get()
                    || ra.virtual_address.get() != rb.virtual_address.get()
                {
                    return false;
                }
                let sym_a = pos_a
                    .get(ra.symbol_table_index.get() as usize)
                    .filter(|&&p| p != u32::MAX)
                    .map(|&p| &inputs[oi_a].object.symbols[p as usize]);
                let sym_b = pos_b
                    .get(rb.symbol_table_index.get() as usize)
                    .filter(|&&p| p != u32::MAX)
                    .map(|&p| &inputs[oi_b].object.symbols[p as usize]);
                match (sym_a, sym_b) {
                    (None, None) => {
                        if ra.symbol_table_index.get() != rb.symbol_table_index.get() {
                            return false;
                        }
                    }
                    (Some(sa), Some(sb)) => {
                        let at_a = sa.record.section_number.get();
                        let at_b = sb.record.section_number.get();
                        let val_a = sa.record.value.get();
                        let val_b = sb.record.value.get();
                        let ca = static_tag(&comdats[oi_a], at_a, secs_a);
                        let cb = static_tag(&comdats[oi_b], at_b, secs_b);
                        if ca != cb {
                            return false;
                        }
                        match ca {
                            3 | 4 => {
                                if val_a != val_b
                                    || name_base(
                                        inputs[oi_a].object.sections[at_a as usize - 1].name,
                                    ) != name_base(
                                        inputs[oi_b].object.sections[at_b as usize - 1].name,
                                    )
                                {
                                    return false;
                                }
                            }
                            5 if oi_a != oi_b || at_a != at_b || val_a != val_b => return false,
                            _ => {}
                        }
                    }
                    _ => return false,
                }
            }
        }
        true
    }
    // Match `lld-link` (`lld/COFF/ICF.cpp::isEligible`) and MSVC `link.exe`:
    // arbitrary read-only data COMDATs (e.g. `static constexpr int kTypeId = 0`
    // address-as-identity tokens such as Chromium's `GraphRegisteredImpl`) must
    // keep distinct addresses under `/OPT:ICF`. Only executable code sections
    // and C++ vtables (`??_7` / `_ZTV`) are eligible ICF heads.
    fn is_icf_eligible_head(characteristics: u32, key: &[u8]) -> bool {
        (characteristics & IMAGE_SCN_MEM_EXECUTE) != 0
            || key.starts_with(b"??_7")
            || key.starts_with(b"_ZTV")
    }
    let objects: Vec<usize> = (0..inputs.len()).collect();
    let hashed = parallel_map(&objects, |&oi| {
        let obj = &inputs[oi].object;
        let mut heads = Vec::new();
        let mut sections = Vec::new();
        let mut meta_buf = Vec::new();
        for (head, group) in comdats[oi].iter().enumerate() {
            let Some(group) = group else { continue };
            if group.parent.is_some()
                || group.selection != u16::from(IMAGE_COMDAT_SELECT_ANY)
                || dropped[oi][head]
                || !is_icf_eligible_head(obj.sections[head].record.characteristics.get(), group.key)
            {
                continue;
            }
            if std::iter::once(head).chain(children[oi][head].iter().copied()).any(|si| {
                obj.sections[si].record.characteristics.get()
                    & (IMAGE_SCN_MEM_WRITE | IMAGE_SCN_CNT_UNINITIALIZED_DATA)
                    != 0
                    || keep_unique[oi][si]
            }) {
                continue;
            }

            meta_buf.clear();
            icf_sections(inputs, children, dropped, oi, head, &mut sections);
            for &si in &sections {
                let sec = &obj.sections[si];
                meta_buf.extend_from_slice(name_base(sec.name));
                meta_buf.push(0);
                meta_buf.extend_from_slice(&sec.record.characteristics.get().to_le_bytes());
                meta_buf.extend_from_slice(&(sec.contents.len() as u32).to_le_bytes());
                meta_buf.extend_from_slice(&xxh3::xxh3_128(sec.contents).to_le_bytes());
                meta_buf.extend_from_slice(&(sec.relocations.len() as u32).to_le_bytes());
                for reloc in sec.relocations {
                    meta_buf.extend_from_slice(&reloc.symbol_type.get().to_le_bytes());
                    meta_buf.extend_from_slice(&reloc.virtual_address.get().to_le_bytes());
                    let symbol_index = reloc.symbol_table_index.get();
                    let Some(sym) = obj.symbol_at(symbol_index as usize) else {
                        meta_buf.push(9);
                        meta_buf.extend_from_slice(&symbol_index.to_le_bytes());
                        continue;
                    };
                    let at = sym.record.section_number.get();
                    let tag = static_tag(&comdats[oi], at, &sections);
                    meta_buf.push(tag);
                    match tag {
                        3 | 4 => {
                            meta_buf
                                .extend_from_slice(name_base(obj.sections[at as usize - 1].name));
                            meta_buf.push(0);
                            meta_buf.extend_from_slice(&sym.record.value.get().to_le_bytes());
                        }
                        5 => {
                            meta_buf.extend_from_slice(&(oi as u32).to_le_bytes());
                            meta_buf.extend_from_slice(&at.to_le_bytes());
                            meta_buf.extend_from_slice(&sym.record.value.get().to_le_bytes());
                        }
                        _ => {}
                    }
                }
                meta_buf.push(2);
            }
            heads.push((oi as u32, head as u32, xxh3::xxh3_128(&meta_buf)));
        }
        heads
    });
    let hashed_chunks = parallel_bucket_shards::<Vec<_>>(hashed.len(), |lo, hi, buckets| {
        for obj_heads in &hashed[lo..hi] {
            for &candidate in obj_heads {
                buckets[shard_of(candidate.2 as u64)].push(candidate);
            }
        }
    });
    drop(hashed);

    #[derive(Clone, Copy, PartialEq, Eq)]
    struct StaticHash(u128);
    impl Hash for StaticHash {
        fn hash<H: Hasher>(&self, state: &mut H) {
            state.write_u64(self.0 as u64);
        }
    }

    type Fold = ((usize, usize), (usize, usize));
    #[derive(Default)]
    struct ShardBuckets {
        flat_dyn_ids: Vec<SymId>,
        members: Vec<(u32, u32, SymId, u32, u32)>,
        buckets: Vec<(u32, u32)>,
        cached_folds: Vec<Vec<Fold>>,
        bucket_touched_cand: Vec<bool>,
        local_reps: Vec<(SymId, SymId)>,
    }

    let shard_ids: [usize; SHARDS] = std::array::from_fn(|i| i);
    let mut sharded_buckets = parallel_map(&shard_ids, |&s| {
        let total = hashed_chunks.iter().map(|chunk| chunk[s].len()).sum();
        let mut by_hash: IdentityMap<StaticHash, u32> =
            IdentityMap::with_capacity_and_hasher(total, IdentityBuildHasher::default());
        let mut groups: Vec<(u32, u32)> = Vec::new();
        let mut nodes: Vec<(u32, u32, u32)> = Vec::with_capacity(total);
        for &(oi, head, hash) in hashed_chunks.iter().flat_map(|chunk| &chunk[s]) {
            let ni = nodes.len() as u32;
            nodes.push((oi, head, u32::MAX));
            let group = by_hash.entry(StaticHash(hash)).or_insert(groups.len() as u32);
            if *group as usize == groups.len() {
                groups.push((ni, ni));
            } else {
                let (_, tail) = &mut groups[*group as usize];
                nodes[*tail as usize].2 = ni;
                *tail = ni;
            }
        }

        let mut shard = ShardBuckets::default();
        let mut secs_a = Vec::new();
        let mut secs_b = Vec::new();
        let mut subgroups: Vec<Vec<(usize, usize)>> = Vec::new();
        for (first, tail) in groups {
            if first == tail {
                continue;
            }
            subgroups.clear();
            let mut cur = first;
            while cur != u32::MAX {
                let (oi, head, next) = nodes[cur as usize];
                let candidate = (oi as usize, head as usize);
                if let Some(group) = subgroups.iter_mut().find(|group| {
                    static_eq(
                        inputs,
                        comdats,
                        children,
                        dropped,
                        group[0],
                        candidate,
                        &mut secs_a,
                        &mut secs_b,
                    )
                }) {
                    group.push(candidate);
                } else {
                    subgroups.push(vec![candidate]);
                }
                cur = next;
            }
            for subgroup in subgroups.iter().filter(|group| group.len() >= 2) {
                let member_start = shard.members.len();
                let bucket_dyn_start = shard.flat_dyn_ids.len();
                'member: for &(oi, head) in subgroup {
                    let obj = &inputs[oi].object;
                    let dyn_start = shard.flat_dyn_ids.len();
                    icf_sections(inputs, children, dropped, oi, head, &mut secs_a);
                    for &si in &secs_a {
                        for reloc in obj.sections[si].relocations {
                            let Some(&pos) = obj
                                .sym_index_to_pos
                                .get(reloc.symbol_table_index.get() as usize)
                                .filter(|&&pos| pos != u32::MAX)
                            else {
                                continue;
                            };
                            let at = obj.symbols[pos as usize].record.section_number.get();
                            let id = match static_tag(&comdats[oi], at, &secs_a) {
                                4 => {
                                    let target = at as usize - 1;
                                    let owner = comdats[oi][target].as_ref().unwrap();
                                    sym_table.comdat_key_ids[oi][owner.parent.unwrap_or(target)]
                                }
                                6 => sym_table.obj_sym_ids[oi][pos as usize],
                                _ => continue,
                            };
                            if id == NO_SYM {
                                shard.flat_dyn_ids.truncate(dyn_start);
                                continue 'member;
                            }
                            shard.flat_dyn_ids.push(id);
                        }
                    }
                    let key_id = if comdats[oi][head].as_ref().unwrap().is_external {
                        sym_table.comdat_key_ids[oi][head]
                    } else {
                        NO_SYM
                    };
                    shard.members.push((
                        oi as u32,
                        head as u32,
                        key_id,
                        dyn_start as u32,
                        shard.flat_dyn_ids.len() as u32,
                    ));
                }
                let member_end = shard.members.len();
                if member_end - member_start >= 2 {
                    shard.buckets.push((member_start as u32, member_end as u32));
                } else {
                    shard.members.truncate(member_start);
                    shard.flat_dyn_ids.truncate(bucket_dyn_start);
                }
            }
        }
        shard
    });
    drop(hashed_chunks);
    if sharded_buckets.iter().all(|shard| shard.buckets.is_empty()) {
        return Vec::new();
    }

    let mut cand_keys = Vec::new();
    let mut is_cand_key = vec![0u8; sym_table.len()];
    for shard in &sharded_buckets {
        for &(_, _, key, _, _) in &shard.members {
            if key != NO_SYM && is_cand_key[key as usize] == 0 {
                is_cand_key[key as usize] = 1;
                cand_keys.push(key);
            }
        }
    }
    let mut rep = vec![NO_SYM; sym_table.len()];
    let mut dirty_epoch = vec![0u32; sym_table.len()];
    let mut previous_reps = Vec::with_capacity(cand_keys.len());

    struct Class {
        start: usize,
        end: usize,
        survivor: (usize, usize),
        canon_key: SymId,
        next: u32,
    }

    for round in 1..=8 {
        let shards = SyncUnsafeCell::from_mut(&mut sharded_buckets);
        parallel_for_range(SHARDS, 1, |lo, hi| {
            for shard in &shards[lo..hi] {
                // SAFETY: Each task owns its shard exclusively until the round joins.
                let shard = unsafe { &mut *shard.get() };
                shard.local_reps.clear();
                if round == 1 {
                    shard.cached_folds.resize_with(shard.buckets.len(), Vec::new);
                    shard.bucket_touched_cand.extend(shard.buckets.iter().map(|&(bs, be)| {
                        let start = shard.members[bs as usize].3 as usize;
                        let end = shard.members[be as usize - 1].4 as usize;
                        shard.flat_dyn_ids[start..end]
                            .iter()
                            .any(|&id| is_cand_key[id as usize] != 0)
                    }));
                }
                let mut resolved_ids = Vec::new();
                let mut classes: Vec<Class> = Vec::new();
                let mut by_hash: IdentityMap<u64, u32> = IdentityMap::default();
                for (bi, &(bs, be)) in shard.buckets.iter().enumerate() {
                    let members = &shard.members[bs as usize..be as usize];
                    let start = members[0].3 as usize;
                    let end = members[members.len() - 1].4 as usize;
                    if round > 1
                        && (!shard.bucket_touched_cand[bi]
                            || !shard.flat_dyn_ids[start..end]
                                .iter()
                                .any(|&id| dirty_epoch[id as usize] == round - 1))
                    {
                        continue;
                    }

                    let folds = &mut shard.cached_folds[bi];
                    folds.clear();
                    resolved_ids.clear();
                    classes.clear();
                    by_hash.clear();
                    for &(oi, head, key_id, ds, de) in members {
                        let head = (oi as usize, head as usize);
                        let start = resolved_ids.len();
                        let mut hash = FastHasher::default();
                        for &id in &shard.flat_dyn_ids[ds as usize..de as usize] {
                            let index = id as usize;
                            let resolved = if is_cand_key[index] != 0 && rep[index] != NO_SYM {
                                rep[index]
                            } else {
                                id
                            };
                            resolved_ids.push(resolved);
                            hash.write_u32(resolved);
                        }
                        let end = resolved_ids.len();
                        let hash = hash.finish();
                        let mut chain = by_hash.get(&hash).copied().unwrap_or(u32::MAX);
                        while chain != u32::MAX {
                            let class = &classes[chain as usize];
                            if resolved_ids[class.start..class.end] == resolved_ids[start..end] {
                                break;
                            }
                            chain = class.next;
                        }
                        if chain == u32::MAX {
                            let next =
                                by_hash.insert(hash, classes.len() as u32).unwrap_or(u32::MAX);
                            classes.push(Class {
                                start,
                                end,
                                survivor: head,
                                canon_key: key_id,
                                next,
                            });
                        } else {
                            resolved_ids.truncate(start);
                            let class = &mut classes[chain as usize];
                            folds.push((head, class.survivor));
                            if class.canon_key == NO_SYM {
                                class.canon_key = key_id;
                            } else if key_id != NO_SYM && key_id != class.canon_key {
                                shard.local_reps.push((key_id, class.canon_key));
                            }
                        }
                    }
                }
            }
        });

        // Each class can only grow as its references become equivalent. Keep
        // the mappings from untouched buckets, and compare the resolved roots
        // to the preceding round so indirect changes also wake dependents.
        previous_reps.clear();
        previous_reps.extend(cand_keys.iter().map(|&key| rep[key as usize]));
        for shard in &sharded_buckets {
            for &(key, target) in &shard.local_reps {
                rep[key as usize] = target;
            }
        }
        let mut changed = 0;
        for (&key, &previous) in cand_keys.iter().zip(&previous_reps) {
            let index = key as usize;
            let mut root = rep[index];
            if root != NO_SYM {
                for _ in 0..16 {
                    let next = rep[root as usize];
                    if next == NO_SYM || next == root {
                        break;
                    }
                    root = next;
                }
                rep[index] = root;
            }
            if root != previous {
                dirty_epoch[index] = round;
                changed += 1;
            }
        }
        if changed == 0 {
            break;
        }
    }

    // Each class points straight to its survivor within one static bucket.
    let mut twins: Vec<Fold> = sharded_buckets
        .into_iter()
        .flat_map(|shard| shard.cached_folds.into_iter().flatten())
        .collect();
    parallel_sort_by(&mut twins, 1024, |a, b| a.0.cmp(&b.0));
    twins
}
