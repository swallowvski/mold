//! Resolution and application of PE relocations.

use std::collections::HashMap;

use crate::cmdline::warn_result;
use crate::context::Link;
use crate::parallel::parallel_map;
use crate::symbols::{Definition, Definitions, NO_SYM, SymbolTable, definition_of_result, display};
use crate::{reader, relocate, writer};

pub(crate) fn resolve_targets(
    sym_table: &SymbolTable<'_>,
    definitions: &Definitions<'_>,
    provided: &HashMap<Vec<u8>, Definition>,
) -> Vec<Option<relocate::Target>> {
    let target = |def: &Definition| relocate::Target { section: def.section, offset: def.offset };
    let mut resolved_by_id = vec![None; sym_table.len()];
    for (slot, def) in resolved_by_id.iter_mut().zip(&definitions.by_id) {
        *slot = def.as_ref().map(target);
    }
    for (name, def) in provided {
        if let Some(id) = sym_table.lookup(name) {
            resolved_by_id[id as usize].get_or_insert_with(|| target(def));
        }
    }
    resolved_by_id
}

/// Counts the fixups that the loader must repeat after rebasing the image.
/// The copy pass handles diagnostics from unresolved or invalid relocations.
pub(crate) fn collect_base_relocs<'a>(
    link: &Link<'a>,
    definitions: &Definitions<'a>,
    provided: &HashMap<Vec<u8>, Definition>,
    resolved_by_id: &[Option<relocate::Target>],
    sec_rvas: &[u32],
) -> Vec<(u32, u16)> {
    let object_indices: Vec<_> = (0..link.inputs.len()).collect();
    let per_object = parallel_map(&object_indices, |&oi| {
        let mut moved = Vec::new();
        let object = &link.inputs[oi].object;
        for (sec, place) in object.sections.iter().zip(&link.placed[oi]) {
            let Some((gi, base)) = *place else { continue };
            for reloc in sec.relocations {
                let Some(kind) = relocate::base_reloc_type(reloc.symbol_type.get()) else {
                    continue;
                };
                let Some(pos) = object
                    .sym_index_to_pos
                    .get(reloc.symbol_table_index.get() as usize)
                    .copied()
                    .filter(|&pos| pos != u32::MAX)
                else {
                    continue;
                };
                let pos = pos as usize;
                let sym = &object.symbols[pos];
                let id = link.sym_table.obj_sym_ids[oi][pos];
                let target = if !reader::is_defined(sym) && id != NO_SYM {
                    Ok(resolved_by_id[id as usize])
                } else {
                    definition_of_result(link, definitions, provided, oi, sym)
                };
                if let Ok(Some(target)) = target
                    && target.section != relocate::CONSTANT
                    && let Ok(rva) = u32::try_from(
                        u64::from(sec_rvas[gi])
                            + base as u64
                            + u64::from(reloc.virtual_address.get()),
                    )
                {
                    moved.push((rva, kind));
                }
            }
        }
        moved
    });
    let mut moved = Vec::with_capacity(per_object.iter().map(Vec::len).sum());
    for object in per_object {
        moved.extend(object);
    }
    moved
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn copy_and_relocate_into<'a>(
    link: &Link<'a>,
    definitions: &Definitions<'a>,
    provided: &HashMap<Vec<u8>, Definition>,
    resolved_by_id: &[Option<relocate::Target>],
    sections: &[writer::OutputSection],
    out_buf: &mut [u8],
    image_base: u64,
    force_unresolved: bool,
    wx: bool,
) -> Result<(), String> {
    #[derive(Clone, Copy)]
    enum SymTarget {
        Unresolved,
        Found(relocate::Target),
        Missing,
    }
    let sym_table = &link.sym_table;
    let object_indices: Vec<usize> = (0..link.inputs.len()).collect();
    let sec_rvas: Vec<_> = sections.iter().map(|s| s.rva).collect();
    let sec_names: Vec<_> = sections.iter().map(|s| s.name.as_slice()).collect();
    let sec_file_offs: Vec<_> = sections.iter().map(|s| s.file_offset as usize).collect();
    let sec_deferred_lens: Vec<_> = sections.iter().map(|s| s.deferred_len).collect();
    let sec_raw_lens: Vec<_> = sections.iter().map(|s| s.raw_len()).collect();
    let out_base = out_buf.as_mut_ptr() as usize;

    // Resolve and patch within each input piece in parallel. Warnings and
    // errors are reported in input order once the workers return.
    let results = parallel_map(&object_indices, |&oi| {
        let mut zero_sites = Vec::new();
        let mut deferred: Vec<(relocate::Site, relocate::Target)> = Vec::new();
        let mut patch_err: Option<String> = None;
        let result: Result<(), String> = (|| {
            if !link.placed[oi].iter().any(Option::is_some) {
                return Ok(());
            }
            let input = &link.inputs[oi];
            let sym_pos = &input.object.sym_index_to_pos;
            let mut cache = vec![SymTarget::Unresolved; input.object.symbols.len()];
            for (si, sec) in input.object.sections.iter().enumerate() {
                let Some(Some((gi, base))) = link.placed[oi].get(si).copied() else { continue };
                let sec_len = sec.contents.len();
                let (pad_len, pad_byte) = link.piece_pad[oi][si];
                let mut slice_opt =
                    if base + sec_len <= sec_deferred_lens[gi] && (sec_len > 0 || pad_len > 0) {
                        let start = sec_file_offs[gi] + base;
                        // SAFETY: layout assigns each initialized piece a disjoint range,
                        // including its leading padding. The output is placed and mapped
                        // for their full extent and is otherwise unused until workers join.
                        unsafe {
                            let dst = (out_base as *mut u8).add(start);
                            if pad_len > 0 {
                                std::ptr::write_bytes(
                                    dst.sub(pad_len as usize),
                                    pad_byte,
                                    pad_len as usize,
                                );
                            }
                            std::ptr::copy_nonoverlapping(sec.contents.as_ptr(), dst, sec_len);
                            Some(std::slice::from_raw_parts_mut(dst, sec_len))
                        }
                    } else {
                        None
                    };
                for reloc in sec.relocations {
                    // The record index counts auxiliary records, which the
                    // reader folded into their symbol.
                    let Some(pos) = sym_pos
                        .get(reloc.symbol_table_index.get() as usize)
                        .copied()
                        .filter(|&p| p != u32::MAX)
                    else {
                        return Err(format!(
                            "{}({}): the relocation at {:#x} names auxiliary record {}",
                            input.name,
                            display(sec.name),
                            reloc.virtual_address.get(),
                            reloc.symbol_table_index.get()
                        ));
                    };
                    let pos = pos as usize;
                    let sym = &input.object.symbols[pos];
                    let kind = reloc.symbol_type.get();
                    if !relocate::is_supported(kind) {
                        // Two different failures meet here. A number the AMD64
                        // table does not hold at all (`COFF-TEST abs-error.sh`:
                        // 0x14, 0xFFFF) is a broken object -- no later stage will
                        // ever apply a type the specification does not carry, so
                        // the message says the table has no such type and
                        // promises nothing, the way `lld-link` says
                        // `unsupported relocation type 0x14`. A type the table
                        // does name (ABSOLUTE, SECREL, SECTION, ...) is genuinely
                        // still to come and keeps the sentence about stage 2.
                        return Err(match relocate::type_name(kind) {
                            Some(name) => format!(
                                "{}({}): the relocation type {name} ({kind:#x}) at {:#x}, for {}, is not \
                             applied yet: the absolute and section-relative types for unwind, CFG \
                             and debug info come in stage 2",
                                input.name,
                                display(sec.name),
                                reloc.virtual_address.get(),
                                display(sym.name)
                            ),
                            None => format!(
                                "{}({}): unsupported relocation type {kind:#x} at {:#x}, for {}: the \
                             AMD64 relocation table holds no type of that number",
                                input.name,
                                display(sec.name),
                                reloc.virtual_address.get(),
                                display(sym.name)
                            ),
                        });
                    }
                    let local_off = reloc.virtual_address.get() as usize;
                    let offset = base as u64 + local_off as u64;
                    let Ok(offset) = u32::try_from(offset) else {
                        return Err(format!(
                            "mold-link: the relocation field at {offset:#x} of section {} runs past its {} bytes",
                            display(sec_names[gi]),
                            sec_raw_lens[gi]
                        ));
                    };
                    let site = relocate::Site { section: gi, offset, kind };
                    if matches!(cache[pos], SymTarget::Unresolved) {
                        let id = sym_table.obj_sym_ids[oi][pos];
                        let resolved = if !reader::is_defined(sym) && id != NO_SYM {
                            resolved_by_id[id as usize]
                        } else {
                            definition_of_result(link, definitions, provided, oi, sym)?
                        };
                        cache[pos] = match resolved {
                            Some(target) => SymTarget::Found(target),
                            None => SymTarget::Missing,
                        };
                    }
                    match cache[pos] {
                        SymTarget::Found(target) => {
                            if patch_err.is_none() {
                                let width = relocate::field_width(kind).unwrap_or(0);
                                if let Some(slice) = slice_opt.as_deref_mut()
                                    && width > 0
                                    && local_off
                                        .checked_add(width)
                                        .is_some_and(|end| end <= slice.len())
                                {
                                    if let Err(err) = relocate::apply_one_in_slice(
                                        slice,
                                        local_off,
                                        &site,
                                        &target,
                                        &sec_rvas,
                                        sec_names[gi],
                                        image_base,
                                    ) {
                                        patch_err = Some(err.to_string());
                                    }
                                } else {
                                    deferred.push((site, target));
                                }
                            }
                        }
                        SymTarget::Missing if force_unresolved => zero_sites.push((
                            format!(
                                "mold-link: warning: {}({}): undefined symbol: {}",
                                input.name,
                                display(sec.name),
                                display(sym.name)
                            ),
                            site,
                        )),
                        SymTarget::Missing => {
                            return Err(format!(
                                "{}({}): undefined symbol: {}",
                                input.name,
                                display(sec.name),
                                display(sym.name)
                            ));
                        }
                        SymTarget::Unresolved => unreachable!(),
                    }
                }
            }
            Ok(())
        })();
        (zero_sites, result, deferred, patch_err)
    });
    let section_range = |gi: usize| sec_file_offs[gi]..sec_file_offs[gi] + sec_raw_lens[gi];
    for (zero_sites, result, deferred, patch_err) in results {
        for (msg, site) in zero_sites {
            warn_result(wx, &msg)?;
            relocate::zero_field_in_slice(
                &mut out_buf[section_range(site.section)],
                sec_names[site.section],
                &site,
            )
            .map_err(|err| format!("mold-link: {err}"))?;
        }
        result?;
        if let Some(err) = patch_err {
            return Err(format!("mold-link: {err}"));
        }
        for (site, target) in deferred {
            relocate::apply_in_section_slice(
                &mut out_buf[section_range(site.section)],
                sec_names[site.section],
                &sec_rvas,
                &site,
                &target,
                image_base,
            )
            .map_err(|err| format!("mold-link: {err}"))?;
        }
    }
    Ok(())
}
