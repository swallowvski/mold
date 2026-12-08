//! Import resolution and regular and delay-load import tables.

use std::collections::HashMap;

use crate::coff::*;
use crate::context::Link;
use crate::directives::DefaultLibraries;
use crate::hash::{FastMap, FastSet};
use crate::layout::{append_tail, find_or_add, section_bytes_mut};
use crate::parallel::parallel_map;
use crate::symbols::{Definition, Definitions};
use crate::{import, reader, relocate, writer};

/// The plain name an import spelling refers to: a program may ask for
/// `Sleep` or for `__imp_Sleep`, and both name the import of `Sleep`.
pub(crate) fn import_name(name: &[u8]) -> &[u8] {
    name.strip_prefix(b"__imp_").unwrap_or(name)
}

/// An import library's offer: a name, the DLL it comes from, and the hint
/// that DLL's export table gives it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ImportOffer<'a> {
    pub(crate) dll: &'a [u8],
    pub(crate) name: &'a [u8],
    pub(crate) hint: u16,
}

/// An import the link took. `thunk` says the plain spelling was asked for by
/// a relative reference, so a jump through the table has to be written.
#[derive(Debug, Clone)]
pub(crate) struct Imported {
    pub(crate) dll: Vec<u8>,
    pub(crate) name: Vec<u8>,
    pub(crate) hint: u16,
    pub(crate) thunk: bool,
    pub(crate) delay: bool,
}

/// Keep imports requested by roots or by relocations that survived /OPT:REF.
pub(crate) fn prune_unreferenced_imports(
    mut imports: Vec<Imported>,
    link: &Link<'_>,
    definitions: &Definitions<'_>,
    defaults: &DefaultLibraries,
    roots: &[Vec<u8>],
) -> Vec<Imported> {
    let mut interested: FastSet<&[u8]> = imports.iter().map(|i| i.name.as_slice()).collect();
    if !defaults.aliases.is_empty() {
        for _ in 0..16 {
            let before = interested.len();
            let mut add = Vec::new();
            for (src, dst) in &defaults.aliases {
                if interested.contains(import_name(dst)) {
                    add.push(import_name(src));
                }
            }
            interested.extend(add);
            if interested.len() == before {
                break;
            }
        }
    }

    let mut referenced_plain: FastSet<Vec<u8>> = FastSet::default();
    let mut referenced_imp: FastSet<Vec<u8>> = FastSet::default();
    let mut mark = |name: &[u8], needs_thunk: bool| {
        for target in std::iter::once(name).chain(defaults.aliases_for(name).into_iter().take(16)) {
            let plain = import_name(target);
            if !referenced_imp.contains(plain) {
                referenced_imp.insert(plain.to_vec());
            }
            if needs_thunk && !target.starts_with(b"__imp_") && !referenced_plain.contains(target) {
                referenced_plain.insert(target.to_vec());
            }
        }
    };

    // Layout roots include the entry point, exports, and forced symbols.
    for name in roots.iter().filter(|name| !name.is_empty()) {
        mark(name, true);
    }

    let objects: Vec<usize> = (0..link.inputs.len()).collect();
    let per_obj = parallel_map(&objects, |&oi| {
        let object = &link.inputs[oi].object;
        let weak_defaults: FastMap<&[u8], &[u8]> = object.weak_externals().into_iter().collect();
        let mut interesting_syms: FastMap<usize, (&[u8], Option<&[u8]>)> = FastMap::default();
        for sym in &object.symbols {
            if reader::is_defined(sym) {
                continue;
            }
            let weak = weak_defaults.get(sym.name).copied();
            let sym_match = interested.contains(import_name(sym.name));
            let weak_match = weak.is_some_and(|w| interested.contains(import_name(w)));
            if (sym_match || weak_match) && !definitions.contains_key(sym.name) {
                interesting_syms.insert(sym.index, (sym.name, weak));
            }
        }
        if interesting_syms.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<(&[u8], bool)> = Vec::new();
        for (si, section) in object.sections.iter().enumerate() {
            if link.placed[oi].get(si).copied().flatten().is_none() {
                continue;
            }
            for reloc in section.relocations {
                let idx = reloc.symbol_table_index.get() as usize;
                let Some(&(name, weak)) = interesting_syms.get(&idx) else {
                    continue;
                };
                let needs_thunk = relocate::is_thunkable(reloc.symbol_type.get());
                hits.push((name, needs_thunk));
                if let Some(default) = weak {
                    hits.push((default, needs_thunk));
                }
            }
        }
        hits
    });
    for hits in per_obj {
        for (name, needs_thunk) in hits {
            mark(name, needs_thunk);
        }
    }
    imports.retain_mut(|import| {
        import.thunk &= referenced_plain.contains(&import.name);
        referenced_imp.contains(&import.name)
    });
    imports
}

/// Where the import structures came to rest, and what still needs an address
/// written into it.
#[derive(Debug)]
pub(crate) struct ImportPlan {
    /// The output section holding the tables, and the offset the block was
    /// appended at.
    pub(crate) section: usize,
    pub(crate) base: usize,
    /// Fields inside the block that hold the RVA of elsewhere in the block.
    fixups: Vec<import::Fixup>,
    pub(crate) directory: writer::DirectoryRef,
    /// The import address tables inside the block, as one range: what the
    /// image's `IMAGE_DIRECTORY_ENTRY_IMPORT` names.
    pub(crate) iat: (usize, usize),
    /// A thunk: the section and offset of a `jmp` through a slot, and the
    /// section and offset of that slot.
    thunks: Vec<(usize, usize, usize, usize)>,
    /// What the PDB's `Import:<dll>` modules need: the dll, the imported name,
    /// and where its six-byte jump sits in the image (段階4-IMPORT7).
    pub(crate) compilands: Vec<(Vec<u8>, Vec<u8>, usize, u32)>,
    /// The symbols the tables answer: `__imp_Sleep` at its slot in the
    /// import address table, and `Sleep` at the thunk that jumps through it.
    /// A synthesized name, so the key is owned rather than a borrow from an
    /// object's string table.
    pub(crate) definitions: HashMap<Vec<u8>, Definition>,
}

/// Appends the import tables, and a thunk for every plain name a relative
/// reference asked for, to the image's sections.
pub(crate) fn place_imports(link: &mut Link<'_>, imports: &[Imported]) -> Option<ImportPlan> {
    if imports.is_empty() {
        return None;
    }

    // One entry per DLL. select_members hands the names over in a stable
    // order, so the tables are byte-identical from run to run.
    let mut dlls: Vec<import::Dll> = Vec::new();
    for imported in imports {
        let entry = import::Entry { name: imported.name.clone(), hint: imported.hint };
        match dlls.iter_mut().find(|d| d.name.eq_ignore_ascii_case(&imported.dll)) {
            Some(dll) => dll.entries.push(entry),
            None => dlls.push(import::Dll { name: imported.dll.clone(), entries: vec![entry] }),
        }
    }
    let plan = import::plan(&dlls);

    let rdata = find_or_add(link, b".rdata", IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ);
    let base = append_tail(&mut link.sections[rdata], 8, 0);
    link.sections[rdata].contents.extend_from_slice(&plan.bytes);

    let mut definitions = HashMap::new();
    let mut thunks = Vec::new();
    let mut compilands = Vec::new();
    for imported in imports {
        let Some((_, slot)) = plan.slots.iter().find(|(name, _)| *name == imported.name) else {
            continue;
        };
        // `__imp_Sleep` is the slot itself: a program reading the pointer
        // gets the address of the eight bytes the loader fills in.
        let mut pointer = b"__imp_".to_vec();
        pointer.extend_from_slice(&imported.name);
        definitions.insert(
            pointer,
            Definition {
                section: rdata,
                offset: (base + slot) as u32,
                file: usize::MAX,
                public_type: None,
            },
        );

        // The plain spelling has to be something a `call` can reach, so it
        // becomes a jump through the slot. Its displacement is written once
        // the sections have addresses.
        if imported.thunk {
            let text = find_or_add(
                link,
                b".text",
                IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ,
            );
            // Padding inside code is `int3`, so running into it traps.
            let at = append_tail(&mut link.sections[text], 16, 0xcc);
            link.sections[text].contents.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
            definitions.insert(
                imported.name.clone(),
                Definition {
                    section: text,
                    offset: at as u32,
                    file: usize::MAX,
                    public_type: None,
                },
            );
            thunks.push((text, at, rdata, base + slot));
            compilands.push((imported.dll.clone(), imported.name.clone(), text, at as u32));
        } else {
            // Every import the link took gets a PDB compiland, not only the ones
            // the plain spelling needed a jump for: `lld-link` writes one per
            // import of the dll, and this corpus reaches kernel32 through
            // `__imp_` slots with no jump ✓ where the record cites the slot
            // itself (段階4-IMPORT7).
            compilands.push((
                imported.dll.clone(),
                imported.name.clone(),
                rdata,
                (base + slot) as u32,
            ));
        }
    }

    Some(ImportPlan {
        section: rdata,
        base,
        fixups: plan.fixups,
        directory: writer::DirectoryRef {
            section: rdata,
            offset: base as u32,
            size: plan.directory_size as u32,
        },
        iat: plan.iat,
        thunks,
        compilands,
        definitions,
    })
}

/// Writes the addresses the import tables and thunks could not name before
/// the sections had them.
pub(crate) fn patch_imports(
    image: &mut [u8],
    sections: &[writer::OutputSection],
    plan: &ImportPlan,
) -> Result<(), String> {
    let bytes = section_bytes_mut(image, &sections[plan.section]);
    let base_rva = sections[plan.section].rva + plan.base as u32;
    for fixup in &plan.fixups {
        let at = plan.base + fixup.at;
        let value = base_rva + fixup.target as u32;
        if at + fixup.width > bytes.len() {
            return Err(format!(
                "mold-link: an import fixup at offset {at:#x} runs past the {} bytes of .rdata",
                bytes.len()
            ));
        }
        if fixup.width == 8 {
            // A PE32+ lookup or address table entry: the RVA in a 64-bit
            // word, with the ordinal flag clear because this is a name.
            bytes[at..at + 8].copy_from_slice(&u64::from(value).to_le_bytes());
        } else if fixup.width == 4 {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        } else {
            return Err(format!("mold-link: an import fixup is {} bytes wide", fixup.width));
        }
    }

    for (text, at, rdata, slot) in &plan.thunks {
        // `jmp qword ptr [rip + disp]`: measured from the byte after the
        // six-byte instruction, not from its start.
        let target = sections[*rdata].rva + *slot as u32;
        let next = sections[*text].rva + *at as u32 + 6;
        let displacement = target.wrapping_sub(next) as i32;
        section_bytes_mut(image, &sections[*text])[at + 2..at + 6]
            .copy_from_slice(&displacement.to_le_bytes());
    }
    Ok(())
}

pub(crate) fn is_delay_loaded(dll: &[u8], flags: &[String]) -> bool {
    flags.iter().any(|flag| {
        dll.eq_ignore_ascii_case(flag.as_bytes())
            || (!flag.contains('.')
                && dll.len() >= 4
                && dll[dll.len() - 4..].eq_ignore_ascii_case(b".dll")
                && dll[..dll.len() - 4].eq_ignore_ascii_case(flag.as_bytes()))
    })
}

type DelayLocation = (usize, u32);
pub(crate) struct DelayDll {
    descriptor: DelayLocation,
    name: DelayLocation,
    hmod: DelayLocation,
    iat: DelayLocation,
    int: DelayLocation,
    tail: DelayLocation,
    pub(crate) entries: Vec<DelayEntry>,
}
pub(crate) struct DelayEntry {
    name: DelayLocation,
    pub(crate) slot: DelayLocation,
    lookup: DelayLocation,
    thunk: DelayLocation,
    plain: Option<DelayLocation>,
}
pub(crate) struct DelayImportPlan {
    pub(crate) directory: writer::DirectoryRef,
    pub(crate) definitions: HashMap<Vec<u8>, Definition>,
    pub(crate) dlls: Vec<DelayDll>,
    pub(crate) fids: Vec<DelayLocation>,
}

const TAIL_MERGE_X64: [u8; 85] = [
    0x51, 0x52, 0x41, 0x50, 0x41, 0x51, 0x48, 0x83, 0xec, 0x68, 0x66, 0x0f, 0x7f, 0x44, 0x24, 0x20,
    0x66, 0x0f, 0x7f, 0x4c, 0x24, 0x30, 0x66, 0x0f, 0x7f, 0x54, 0x24, 0x40, 0x66, 0x0f, 0x7f, 0x5c,
    0x24, 0x50, 0x48, 0x89, 0xc2, 0x48, 0x8d, 0x0d, 0, 0, 0, 0, 0xe8, 0, 0, 0, 0, 0x66, 0x0f, 0x6f,
    0x44, 0x24, 0x20, 0x66, 0x0f, 0x6f, 0x4c, 0x24, 0x30, 0x66, 0x0f, 0x6f, 0x54, 0x24, 0x40, 0x66,
    0x0f, 0x6f, 0x5c, 0x24, 0x50, 0x48, 0x83, 0xc4, 0x68, 0x41, 0x59, 0x41, 0x58, 0x5a, 0x59, 0xff,
    0xe0,
];

fn delay_append(
    link: &mut Link<'_>,
    section: usize,
    bytes: &[u8],
    alignment: usize,
    fill: u8,
) -> DelayLocation {
    let sec = &mut link.sections[section];
    let at = append_tail(sec, alignment, fill);
    sec.contents.extend_from_slice(bytes);
    (section, at as u32)
}

pub(crate) fn place_delay_imports(
    link: &mut Link<'_>,
    imports: &[Imported],
) -> Option<DelayImportPlan> {
    if imports.is_empty() {
        return None;
    }
    let rdata = find_or_add(link, b".rdata", IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ);
    // Keep writable delay-import slots (`hmod` and delay IAT) in `.didat`
    // rather than appending to `.data`: `.data` already has `.bss` symbols
    // placed right after `contents.len()` in `virtual_extra`, so appending
    // initialized bytes to `.data` after `layout` would overlap live `.bss`.
    let data = find_or_add(
        link,
        b".didat",
        IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
    );
    let text = find_or_add(
        link,
        b".text",
        IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_EXECUTE,
    );
    let mut groups: Vec<Vec<&Imported>> = Vec::new();
    for import in imports {
        if let Some(group) = groups.iter_mut().find(|g| g[0].dll.eq_ignore_ascii_case(&import.dll))
        {
            group.push(import);
        } else {
            groups.push(vec![import]);
        }
    }
    let size = ((groups.len() + 1) * 32) as u32;
    let (_, base) = delay_append(link, rdata, &vec![0; size as usize], 8, 0);
    let mut plan = DelayImportPlan {
        directory: writer::DirectoryRef { section: rdata, offset: base, size },
        definitions: HashMap::new(),
        dlls: Vec::new(),
        fids: Vec::new(),
    };
    for (index, group) in groups.iter().enumerate() {
        let mut name = group[0].dll.clone();
        name.push(0);
        let name = delay_append(link, rdata, &name, 2, 0);
        let hmod = delay_append(link, data, &[0; 8], 8, 0);
        let iat = delay_append(link, data, &vec![0; (group.len() + 1) * 8], 8, 0);
        let int = delay_append(link, rdata, &vec![0; (group.len() + 1) * 8], 8, 0);
        let tail = delay_append(link, text, &TAIL_MERGE_X64, 16, 0xcc);
        let mut dll = DelayDll {
            descriptor: (rdata, base + index as u32 * 32),
            name,
            hmod,
            iat,
            int,
            tail,
            entries: Vec::new(),
        };
        for (i, import) in group.iter().enumerate() {
            let mut bytes = import.hint.to_le_bytes().to_vec();
            bytes.extend_from_slice(&import.name);
            bytes.push(0);
            let name = delay_append(link, rdata, &bytes, 2, 0);
            let slot = (data, iat.1 + i as u32 * 8);
            let lookup = (rdata, int.1 + i as u32 * 8);
            let thunk = delay_append(
                link,
                text,
                &[0x48, 0x8d, 0x05, 0, 0, 0, 0, 0xe9, 0, 0, 0, 0],
                16,
                0xcc,
            );
            plan.fids.push(thunk);
            let mut imp = b"__imp_".to_vec();
            imp.extend_from_slice(&import.name);
            plan.definitions.insert(
                imp,
                Definition { section: data, offset: slot.1, file: usize::MAX, public_type: None },
            );
            let plain = import.thunk.then(|| {
                let loc = delay_append(link, text, &[0xff, 0x25, 0, 0, 0, 0], 16, 0xcc);
                plan.definitions.insert(
                    import.name.clone(),
                    Definition {
                        section: text,
                        offset: loc.1,
                        file: usize::MAX,
                        public_type: None,
                    },
                );
                plan.fids.push(loc);
                loc
            });
            dll.entries.push(DelayEntry { name, slot, lookup, thunk, plain });
        }
        plan.dlls.push(dll);
    }
    Some(plan)
}

pub(crate) fn patch_delay_imports(
    image: &mut [u8],
    sections: &[writer::OutputSection],
    plan: &DelayImportPlan,
    helper: u32,
    image_base: u64,
) -> Result<(), String> {
    fn rva(sections: &[writer::OutputSection], loc: DelayLocation) -> u32 {
        sections[loc.0].rva + loc.1
    }
    fn put(image: &mut [u8], sections: &[writer::OutputSection], loc: DelayLocation, bytes: &[u8]) {
        let at = loc.1 as usize;
        section_bytes_mut(image, &sections[loc.0])[at..at + bytes.len()].copy_from_slice(bytes);
    }
    fn rel(
        image: &mut [u8],
        sections: &[writer::OutputSection],
        loc: DelayLocation,
        field: u32,
        next: u32,
        target: u32,
    ) -> Result<(), String> {
        let disp = i32::try_from(i64::from(target) - i64::from(rva(sections, loc) + next))
            .map_err(|_| "mold-link: delay import displacement exceeds rel32 range".to_owned())?;
        put(image, sections, (loc.0, loc.1 + field), &disp.to_le_bytes());
        Ok(())
    }
    for dll in &plan.dlls {
        for (field, target) in [
            (0, 1),
            (4, rva(sections, dll.name)),
            (8, rva(sections, dll.hmod)),
            (12, rva(sections, dll.iat)),
            (16, rva(sections, dll.int)),
        ] {
            put(
                image,
                sections,
                (dll.descriptor.0, dll.descriptor.1 + field),
                &target.to_le_bytes(),
            );
        }
        rel(image, sections, dll.tail, 40, 44, rva(sections, dll.descriptor))?;
        rel(image, sections, dll.tail, 45, 49, helper)?;
        for entry in &dll.entries {
            put(image, sections, entry.lookup, &u64::from(rva(sections, entry.name)).to_le_bytes());
            put(
                image,
                sections,
                entry.slot,
                &(image_base + u64::from(rva(sections, entry.thunk))).to_le_bytes(),
            );
            rel(image, sections, entry.thunk, 3, 7, rva(sections, entry.slot))?;
            rel(image, sections, entry.thunk, 8, 12, rva(sections, dll.tail))?;
            if let Some(plain) = entry.plain {
                rel(image, sections, plain, 2, 6, rva(sections, entry.slot))?;
            }
        }
    }
    Ok(())
}
