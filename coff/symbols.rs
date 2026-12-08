//! Symbol interning, definitions, aliases, and entry-point lookup.

use std::collections::HashMap;
use std::sync::Arc;

use mold_common::fatal;

use crate::cmdline::warn_print;
use crate::coff::*;
use crate::context::Link;
use crate::directives::DefaultLibraries;
use crate::hash::{IdentityMap, PreHashed, SHARDS, fast_hash_bytes, shard_of};
use crate::layout::name_base;
use crate::parallel::{parallel_bucket_shards, parallel_map};
use crate::{reader, relocate, writer};

pub(crate) type SymId = u32;
pub(crate) const NO_SYM: SymId = u32::MAX;

/// Interned by input order within each hash shard. Rows use compact symbol
/// positions and section indices, respectively.
pub(crate) struct SymbolTable<'a> {
    pub(crate) names: Vec<&'a [u8]>,
    pub(crate) has_defined_ext: Vec<u8>,
    pub(crate) shards: [IdentityMap<PreHashed<'a>, SymId>; SHARDS],
    pub(crate) obj_sym_ids: Vec<Vec<SymId>>,
    pub(crate) comdat_key_ids: Vec<Vec<SymId>>,
}

impl<'a> SymbolTable<'a> {
    pub(crate) fn len(&self) -> usize {
        self.names.len()
    }

    pub(crate) fn name(&self, id: SymId) -> &'a [u8] {
        self.names[id as usize]
    }

    pub(crate) fn lookup(&self, name: &[u8]) -> Option<SymId> {
        let h = fast_hash_bytes(name);
        self.shards[shard_of(h)].get(&PreHashed(h, name)).copied()
    }

    pub(crate) fn has_defined_ext(&self, id: SymId) -> bool {
        self.has_defined_ext[id as usize] != 0
    }
}

pub(crate) struct Definitions<'a> {
    pub(crate) sym_table: Arc<SymbolTable<'a>>,
    pub(crate) by_id: Vec<Option<Definition>>,
}

impl<'a> Definitions<'a> {
    #[inline]
    pub(crate) fn get(&self, name: &[u8]) -> Option<&Definition> {
        self.by_id[self.sym_table.lookup(name)? as usize].as_ref()
    }

    #[inline]
    pub(crate) fn contains_key(&self, name: &[u8]) -> bool {
        self.get(name).is_some()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&'a [u8], &Definition)> {
        self.sym_table
            .names
            .iter()
            .copied()
            .zip(&self.by_id)
            .filter_map(|(name, def)| def.as_ref().map(|def| (name, def)))
    }
}

/// Where a symbol referenced by a relocation lives: in its own object, or
/// in whichever object defines the name.
pub(crate) fn definition_of_result<'a>(
    link: &Link<'a>,
    definitions: &Definitions<'a>,
    provided: &HashMap<Vec<u8>, Definition>,
    object: usize,
    sym: &reader::Symbol<'_>,
) -> Result<Option<relocate::Target>, String> {
    if reader::is_defined(sym) {
        let sec = sym.record.section_number.get();
        if sec == IMAGE_SYM_ABSOLUTE {
            return Ok(Some(relocate::Target {
                section: relocate::CONSTANT,
                offset: sym.record.value.get(),
            }));
        }
        if sec < 1 {
            return Ok(None);
        }
        match link.placed[object].get(sec as usize - 1).copied().flatten() {
            Some((gi, offset)) => {
                return Ok(Some(relocate::Target {
                    section: gi,
                    offset: offset as u32 + sym.record.value.get(),
                }));
            }
            None => {
                // The section it was defined in is not in the image: a COMDAT
                // copy that lost the choice, or a section holding no bytes.
                // The other case of a COMDAT is answered by the copy that was
                // kept, which has the same name and the same value.
                let si = sec as usize - 1;
                let Some(loser_sec) = link.inputs[object].object.sections.get(si) else {
                    return Err(format!(
                        "mold-link: a relocation refers to {}, which names section {} outside {}",
                        display(sym.name),
                        sec,
                        link.inputs[object].name,
                    ));
                };
                let group = link.comdats[object].get(si).and_then(Option::as_ref);
                let mut head_si = si;
                for _ in 0..8 {
                    let Some(parent) = link.comdats[object]
                        .get(head_si)
                        .and_then(Option::as_ref)
                        .and_then(|g| g.parent)
                    else {
                        break;
                    };
                    head_si = parent;
                }
                // `/OPT:ICF` may have folded this copy onto an identical one
                // that came first: the survivor's matching section, by the
                // name the group gives it, answers at the same distance into
                // the very bytes this one held (段階4-ICF1).
                let folded_survivor =
                    link.folded_sections.get(&(object, head_si)).copied().or_else(|| {
                        group
                            .filter(|g| g.is_external)
                            .and_then(|g| link.folded.get(g.key).copied())
                    });
                if let Some((soi, ssi)) = folded_survivor {
                    let loser_name = loser_sec.name;
                    let loser_base = name_base(loser_name);
                    let matches_member = |s: usize| {
                        link.placed[soi][s].is_some()
                            && (s == ssi
                                || link.comdats[soi]
                                    .get(s)
                                    .and_then(Option::as_ref)
                                    .is_some_and(|g| g.parent == Some(ssi)))
                    };
                    let matched = (0..link.placed[soi].len())
                        .find(|&s| {
                            matches_member(s) && link.inputs[soi].object.sections[s].name == loser_name
                        })
                        .or_else(|| {
                            (0..link.placed[soi].len()).find(|&s| {
                                matches_member(s)
                                    && name_base(link.inputs[soi].object.sections[s].name)
                                        == loser_base
                            })
                        });
                    if let Some(s) = matched
                        && let Some((gi, offset)) = link.placed[soi][s]
                    {
                        return Ok(Some(relocate::Target {
                            section: gi,
                            offset: offset as u32 + sym.record.value.get(),
                        }));
                    }
                }
                if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                    && let Some(d) = definitions.get(sym.name).or_else(|| provided.get(sym.name))
                {
                    return Ok(Some(relocate::Target { section: d.section, offset: d.offset }));
                }
                // A relocation referencing a static/section symbol (such as `.text`)
                // inside a losing external COMDAT copy resolves to the winning copy
                // of that COMDAT group (or its matching associative section).
                if let Some(group) = group
                    && group.is_external
                    && let Some(d) = definitions.get(group.key).or_else(|| provided.get(group.key))
                {
                    if group.parent.is_none() {
                        if d.file < link.placed.len()
                            && let Some((gi, offset)) = (0..link.placed[d.file].len()).find_map(|s| {
                                let placed = link.placed[d.file][s]?;
                                let g = link.comdats[d.file].get(s)?.as_ref()?;
                                (g.is_external && g.parent.is_none() && g.key == group.key)
                                    .then_some(placed)
                            })
                        {
                            return Ok(Some(relocate::Target {
                                section: gi,
                                offset: offset as u32 + sym.record.value.get(),
                            }));
                        }
                        if d.section < link.sections.len()
                            && let Some(base) = d.offset.checked_sub(group.value)
                        {
                            return Ok(Some(relocate::Target {
                                section: d.section,
                                offset: base + sym.record.value.get(),
                            }));
                        }
                    } else if d.file < link.placed.len() {
                        let soi = d.file;
                        let loser_name = loser_sec.name;
                        let loser_base = name_base(loser_name);
                        let find_assoc = |exact: bool| {
                            (0..link.placed[soi].len()).find_map(|s| {
                                let placed = link.placed[soi][s]?;
                                let g = link.comdats[soi].get(s)?.as_ref()?;
                                let name_ok = if exact {
                                    link.inputs[soi].object.sections[s].name == loser_name
                                } else {
                                    name_base(link.inputs[soi].object.sections[s].name) == loser_base
                                };
                                (g.is_external && g.key == group.key && g.parent.is_some() && name_ok)
                                    .then_some(placed)
                            })
                        };
                        if let Some((gi, offset)) = find_assoc(true).or_else(|| find_assoc(false)) {
                            return Ok(Some(relocate::Target {
                                section: gi,
                                offset: offset as u32 + sym.record.value.get(),
                            }));
                        }
                    }
                }
                // Say which group swallowed the section, so a wrong group
                // identity can be seen in the message itself: the name asked
                // for, and the key the losing section was filed under.
                return Err(format!(
                    "mold-link: a relocation refers to {}, which is defined in {}({}) that holds \
                     no bytes{}",
                    display(sym.name),
                    link.inputs[object].name,
                    display(loser_sec.name),
                    match group {
                        Some(group) => format!(", filed under the group {}", display(group.key)),
                        None => " (no group)".to_string(),
                    }
                ));
            }
        }
    }
    if let Some(d) = definitions.get(sym.name) {
        return Ok(Some(relocate::Target { section: d.section, offset: d.offset }));
    }
    // Or a name the import tables answer: the slot in the import address
    // table, or the thunk that jumps through it.
    Ok(provided.get(sym.name).map(|d| relocate::Target { section: d.section, offset: d.offset }))
}

/// Gives an aliased name the answer its target has. The program asks for
/// `wanted`, the code is placed under `real`, and the difference is a name
/// only the directive knows about -- so after the placement, wherever `real`
/// answers, `wanted` answers the same place.
pub(crate) fn add_alias_definitions(
    provided: &mut HashMap<Vec<u8>, Definition>,
    definitions: &Definitions<'_>,
    defaults: &DefaultLibraries,
) {
    for name in defaults.alias_names() {
        if provided.contains_key(name) || definitions.get(name).is_some() {
            continue;
        }
        // The end of the chain, not the next step: a chain of aliases is
        // written by different files and need not be walked twice.
        let Some(target) = defaults.aliases_for(name).pop() else { continue };
        let found = provided.get(target).copied().or_else(|| definitions.get(target).copied());
        if let Some(definition) = found {
            provided.insert(name.to_vec(), definition);
        }
    }
}

/// A name another object can be pointed at: where it came to rest, and who
/// defined it, so a clash can name both files.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Definition {
    pub(crate) section: usize,
    pub(crate) offset: u32,
    pub(crate) file: usize,
    /// COFF type for an external input definition. Synthetic and private
    /// COMDAT keys are available for resolution but do not name COFF publics.
    pub(crate) public_type: Option<u16>,
}

/// The external symbols the inputs define. Only names count: the section
/// definitions an assembler emits (`.text`, `.data`, `.bss`) are static and
/// are not in the namespace objects link against.
pub(crate) fn collect_definitions<'a>(
    link: &Link<'a>,
    force_duplicates: bool,
    wx: bool,
) -> Definitions<'a> {
    #[derive(Default)]
    struct DefinitionBucket {
        symbols: Vec<(SymId, usize, Definition)>,
        groups: Vec<(SymId, Definition)>,
    }

    let sym_table = &link.sym_table;
    let range_len = sym_table.len().div_ceil(SHARDS).max(1);
    let bucket_of = |id: SymId| id as usize / range_len;
    let chunks =
        parallel_bucket_shards::<DefinitionBucket>(link.inputs.len(), |lo, hi, buckets| {
            let mut section_defs = Vec::new();
            for oi in lo..hi {
                let input = &link.inputs[oi];
                for (pos, sym) in input.object.symbols.iter().enumerate() {
                    if sym.record.storage_class != IMAGE_SYM_CLASS_EXTERNAL {
                        continue;
                    }
                    let sec = sym.record.section_number.get();
                    let id = sym_table.obj_sym_ids[oi][pos];
                    if sec == IMAGE_SYM_ABSOLUTE {
                        buckets[bucket_of(id)].symbols.push((
                            id,
                            pos,
                            Definition {
                                section: relocate::CONSTANT,
                                offset: sym.record.value.get(),
                                file: oi,
                                public_type: None,
                            },
                        ));
                    } else if sec > 0
                        && let Some(Some((gi, offset))) =
                            link.placed[oi].get(sec as usize - 1).copied()
                    {
                        section_defs.push((
                            id,
                            pos,
                            Definition {
                                section: gi,
                                offset: offset as u32 + sym.record.value.get(),
                                file: oi,
                                public_type: Some(sym.record.symbol_type.get()),
                            },
                        ));
                    }
                }
                // Within each object absolute definitions precede section
                // definitions, even when their records appear later.
                for entry in section_defs.drain(..) {
                    buckets[bucket_of(entry.0)].symbols.push(entry);
                }
                for (si, placed_at) in link.placed[oi].iter().enumerate() {
                    let Some((gi, offset)) = placed_at else { continue };
                    let id = sym_table.comdat_key_ids[oi][si];
                    if id != NO_SYM {
                        let group = link.comdats[oi][si].as_ref().unwrap();
                        buckets[bucket_of(id)].groups.push((
                            id,
                            Definition {
                                section: *gi,
                                offset: *offset as u32 + group.value,
                                file: oi,
                                public_type: None,
                            },
                        ));
                    }
                }
            }
        });
    let mut commons: [Vec<_>; SHARDS] = std::array::from_fn(|_| Vec::new());
    for (&name, &def) in &link.commons {
        let id = sym_table.lookup(name).unwrap();
        commons[bucket_of(id)].push((id, def));
    }

    let shard_ids: [usize; SHARDS] = std::array::from_fn(|i| i);
    let shard_results = parallel_map(&shard_ids, |&s| {
        let lo = (s * range_len).min(sym_table.len());
        let hi = (lo + range_len).min(sym_table.len());
        let mut defs: Vec<Option<Definition>> = vec![None; hi - lo];
        let mut dups = Vec::new();
        'chunks: for chunk in &chunks {
            for &(id, pos, definition) in &chunk[s].symbols {
                let slot = &mut defs[id as usize - lo];
                if definition.section == relocate::CONSTANT {
                    slot.get_or_insert(definition);
                } else if let Some(previous) = slot {
                    let oi = definition.file;
                    let input = &link.inputs[oi];
                    let name = display(sym_table.name(id));
                    let msg = if force_duplicates {
                        format!(
                            "mold-link: warning: {name} is defined by both {} and {}; the first definition is kept",
                            link.inputs[previous.file].name, input.name
                        )
                    } else {
                        format!(
                            "mold-link: {}: {name} is defined by both {} and {}",
                            input.name, link.inputs[previous.file].name, input.name
                        )
                    };
                    dups.push(((oi, pos), msg));
                    if !force_duplicates {
                        break 'chunks;
                    }
                } else {
                    *slot = Some(definition);
                }
            }
        }
        for &(id, def) in &commons[s] {
            defs[id as usize - lo].get_or_insert(def);
        }
        for chunk in &chunks {
            for &(id, def) in &chunk[s].groups {
                defs[id as usize - lo].get_or_insert(def);
            }
        }
        (defs, dups)
    });

    let mut by_id = Vec::with_capacity(sym_table.len());
    let mut all_dups = Vec::new();
    for (defs, dups) in shard_results {
        by_id.extend(defs);
        all_dups.extend(dups);
    }
    if !all_dups.is_empty() {
        all_dups.sort_by_key(|(pos, _)| *pos);
        if !force_duplicates {
            fatal!("{}", all_dups[0].1);
        }
        for (_, msg) in all_dups {
            warn_print(wx, &msg);
        }
    }
    Definitions { sym_table: Arc::clone(sym_table), by_id }
}

/// The entry symbol, in the form the writer needs: which output section it
/// is in and how far into it. The section's RVA is the writer's to assign.
pub(crate) fn entry_ref(
    link: &Link<'_>,
    definitions: &Definitions<'_>,
    provided: &HashMap<Vec<u8>, Definition>,
    entry: &str,
) -> writer::EntryRef {
    find_entry(link, definitions, provided, entry).unwrap_or_else(|| {
        fatal!("mold-link: /ENTRY:{entry}: no input object or import defines it")
    })
}

/// The entry symbol when the link may or may not hold one: a `/DLL` whose
/// startup nobody defines is a whole kind of library, so absence is a
/// finding rather than a fault (段階 FIELD-1A).
pub(crate) fn find_entry(
    link: &Link<'_>,
    definitions: &Definitions<'_>,
    provided: &HashMap<Vec<u8>, Definition>,
    entry: &str,
) -> Option<writer::EntryRef> {
    if let Some(definition) = definitions.get(entry.as_bytes())
        && definition.section < link.sections.len()
    {
        return Some(writer::EntryRef { section: definition.section, offset: definition.offset });
    }
    for (oi, input) in link.inputs.iter().enumerate() {
        for sym in &input.object.symbols {
            if sym.name != entry.as_bytes() || !reader::is_defined(sym) {
                continue;
            }
            let sec = sym.record.section_number.get();
            if sec < 1 {
                continue;
            }
            let Some(Some((gi, offset))) = link.placed[oi].get(sec as usize - 1).copied() else {
                fatal!(
                    "mold-link: /ENTRY:{entry}: {} defines it in a section that holds no bytes",
                    input.name
                );
            };
            return Some(writer::EntryRef {
                section: gi,
                offset: offset as u32 + sym.record.value.get(),
            });
        }
    }
    // An entry point can be an import too: a program whose start is a
    // library's function reaches it through the thunk.
    if let Some(definition) = provided.get(entry.as_bytes()) {
        return Some(writer::EntryRef { section: definition.section, offset: definition.offset });
    }
    None
}

pub(crate) fn display(name: &[u8]) -> std::borrow::Cow<'_, str> {
    mold_common::bytes::display(name)
}
