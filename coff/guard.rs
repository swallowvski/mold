//! Control Flow Guard and EH continuation tables.

use std::collections::HashMap;

use crate::cmdline::GuardConfig;
use crate::coff::*;
use crate::context::Link;
use crate::exports::ExportSpec;
use crate::import_tables::DelayImportPlan;
use crate::layout::{append_tail, section_bytes_mut};
use crate::parallel::parallel_map;
use crate::symbols::{Definition, Definitions, definition_of_result};
use crate::{relocate, writer};

pub(crate) fn is_guard_metadata_section(name: &[u8]) -> bool {
    name.starts_with(b".gfids$")
        || name.starts_with(b".giats$")
        || name.starts_with(b".gljmp$")
        || name.starts_with(b".gehcont$")
}

type GuardTable = (usize, usize, Vec<(usize, u32)>);

#[derive(Clone, Copy, Eq, PartialEq)]
enum GuardKind {
    Gfids,
    Giats,
    Gljmp,
    Gehcont,
}

pub(crate) struct GuardTables {
    tables: Vec<GuardTable>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_guard_tables<'a>(
    link: &mut Link<'a>,
    definitions: &Definitions<'a>,
    provided: &mut HashMap<Vec<u8>, Definition>,
    entry: Option<writer::EntryRef>,
    exports: &[ExportSpec],
    guard: GuardConfig,
    delay: Option<&DelayImportPlan>,
) -> GuardTables {
    let guard_cf = guard.cf_enabled();
    let guard_longjmp = guard.longjmp_enabled();
    let mut lists: [Vec<(usize, u32)>; 4] = Default::default();
    if guard_cf || guard.ehcont {
        let objects: Vec<usize> = (0..link.inputs.len()).collect();
        let per_obj = parallel_map(&objects, |&oi| {
            let input = &link.inputs[oi];
            let mut local: [Vec<(usize, u32)>; 4] = Default::default();
            for sec in &input.object.sections {
                let kind = match sec.name {
                    b".gfids$y" if guard_cf => GuardKind::Gfids,
                    b".giats$y" if guard_cf => GuardKind::Giats,
                    b".gljmp$y" if guard_longjmp => GuardKind::Gljmp,
                    b".gehcont$y" if guard.ehcont => GuardKind::Gehcont,
                    _ => continue,
                };
                for &bytes in sec.contents.as_chunks::<4>().0 {
                    let index = u32::from_le_bytes(bytes) as usize;
                    let Some(sym) = input.object.symbol_at(index) else { continue };
                    let Ok(Some(target)) =
                        definition_of_result(link, definitions, provided, oi, sym)
                    else {
                        continue;
                    };
                    if target.section < link.sections.len()
                        && (kind == GuardKind::Giats
                            || link.sections[target.section].characteristics
                                & IMAGE_SCN_MEM_EXECUTE
                                != 0)
                    {
                        local[kind as usize].push((target.section, target.offset));
                    }
                }
            }
            local
        });
        for local in per_obj {
            for (dst, src) in lists.iter_mut().zip(local) {
                dst.extend(src);
            }
        }
    }
    if guard_cf {
        if let Some(plan) = delay {
            lists[GuardKind::Gfids as usize].extend_from_slice(&plan.fids);
        }
        if let Some(e) = entry
            && link
                .sections
                .get(e.section)
                .is_some_and(|s| s.characteristics & IMAGE_SCN_MEM_EXECUTE != 0)
        {
            lists[GuardKind::Gfids as usize].push((e.section, e.offset));
        }
        for export in exports {
            let name = if export.internal.is_empty() { &export.external } else { &export.internal };
            if let Some(def) =
                definitions.get(name.as_slice()).or_else(|| provided.get(name.as_slice()))
                && link
                    .sections
                    .get(def.section)
                    .is_some_and(|s| s.characteristics & IMAGE_SCN_MEM_EXECUTE != 0)
            {
                lists[GuardKind::Gfids as usize].push((def.section, def.offset));
            }
        }
    }
    for entries in &mut lists {
        entries.sort_unstable();
        entries.dedup();
    }
    let mut flags =
        if guard_cf { 0x100 | 0x400 | if guard_longjmp { 0x10000 } else { 0 } } else { 0 };
    if guard.ehcont && !lists[GuardKind::Gehcont as usize].is_empty() {
        flags |= 0x400000;
    }
    let mut result = GuardTables { tables: Vec::new() };
    for (entries, (table, count)) in lists.into_iter().zip([
        ("__guard_fids_table", "__guard_fids_count"),
        ("__guard_iat_table", "__guard_iat_count"),
        ("__guard_longjmp_table", "__guard_longjmp_count"),
        ("__guard_eh_cont_table", "__guard_eh_cont_count"),
    ]) {
        let count_value = entries.len() as u32;
        let (section, offset) = if entries.is_empty() {
            (relocate::CONSTANT, 0)
        } else {
            let gi = if let Some(gi) = link.sections.iter().position(|s| s.name == b".rdata") {
                gi
            } else {
                link.sections.push(writer::OutputSection::new(
                    b".rdata".to_vec(),
                    IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ,
                ));
                link.sections.len() - 1
            };
            let sec = &mut link.sections[gi];
            let at = append_tail(sec, 4, 0);
            sec.contents.resize(at - sec.deferred_len + entries.len() * 4, 0);
            result.tables.push((gi, at, entries));
            (gi, at as u32)
        };
        provided.entry(table.as_bytes().to_vec()).or_insert(Definition {
            section,
            offset,
            file: usize::MAX,
            public_type: None,
        });
        provided.entry(count.as_bytes().to_vec()).or_insert(Definition {
            section: relocate::CONSTANT,
            offset: count_value,
            file: usize::MAX,
            public_type: None,
        });
    }
    provided.entry(b"__guard_flags".to_vec()).or_insert(Definition {
        section: relocate::CONSTANT,
        offset: flags,
        file: usize::MAX,
        public_type: None,
    });
    result
}

pub(crate) fn patch_guard_tables(
    image: &mut [u8],
    sections: &[writer::OutputSection],
    tables: &GuardTables,
) {
    for (gi, at, entries) in &tables.tables {
        let mut rvas: Vec<u32> = entries.iter().map(|&(gi, off)| sections[gi].rva + off).collect();
        rvas.sort_unstable();
        let bytes = section_bytes_mut(image, &sections[*gi]);
        for (i, rva) in rvas.iter().enumerate() {
            bytes[at + i * 4..at + i * 4 + 4].copy_from_slice(&rva.to_le_bytes());
        }
    }
}
