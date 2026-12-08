//! Incremental updates to cached PE images.

use std::collections::HashMap;
use std::fs;
use std::hash::Hash;
use std::path::PathBuf;
use std::sync::{Arc, Weak};

use mold_common::fatal;
use xxhash_rust::xxh3;

use crate::cache::CachedObject;
use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Link;
use crate::file_io::FileStamp;
use crate::hash::{FastMap, FastSet};
use crate::input_files::Input;
use crate::parallel::par_inputs;
use crate::symbols::{Definition, Definitions};
use crate::{reader, relocate, writer};

#[derive(Clone, Copy, PartialEq, Eq)]
struct DeltaObjFingerprint {
    ext_sym_hash: u64,
    sec_layout_hash: u64,
    base_reloc_hash: u64,
    guard_pdata_hash: u64,
    reachability_hash: u64,
}

fn delta_special_section(name: &[u8]) -> bool {
    [
        b".drectve".as_slice(),
        b".pdata",
        b".xdata",
        b".gfids",
        b".giats",
        b".gljmp",
        b".gehcont",
        b".rsrc",
        b".tls",
    ]
    .iter()
    .any(|prefix| name.starts_with(prefix))
}

fn delta_symbol_key<'a>(sym: &reader::Symbol<'a>) -> (&'a [u8], i32, u32, u16, u8) {
    (
        sym.name,
        sym.record.section_number.get(),
        sym.record.value.get(),
        sym.record.symbol_type.get(),
        sym.record.storage_class,
    )
}

impl DeltaObjFingerprint {
    fn new(cached: &CachedObject, fixed: bool, gc: bool) -> Self {
        let mut ext = xxh3::Xxh3::new();
        let mut layout = xxh3::Xxh3::new();
        let mut base_reloc = xxh3::Xxh3::new();
        let mut guard_pdata = xxh3::Xxh3::new();
        let mut reachability = xxh3::Xxh3::new();
        cached.weaks.hash(&mut ext);
        for sym in &cached.object.symbols {
            if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                && (reader::is_defined(sym) || reader::is_common(sym))
            {
                delta_symbol_key(sym).hash(&mut ext);
            } else if sym.record.storage_class == IMAGE_SYM_CLASS_STATIC
                && let Some(si) = sym.record.section_number.get().checked_sub(1).and_then(|n| usize::try_from(n).ok())
                && cached.object.sections.get(si).is_some_and(|sec| sec.contents.is_empty())
            {
                // Static definitions can give an otherwise empty section a slot.
                delta_symbol_key(sym).hash(&mut layout);
            }
        }

        let object = &cached.object;
        object.sections.len().hash(&mut layout);
        for (si, sec) in object.sections.iter().enumerate() {
            let group = cached.comdats[si].as_ref();
            group.map(|g| (g.is_external, g.selection, g.value, g.key, g.parent)).hash(&mut ext);
            let characteristics = sec.record.characteristics.get();
            let uninit = characteristics & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0;
            let uninit_len = uninit
                .then(|| sec.record.virtual_size.get().max(sec.record.size_of_raw_data.get()));
            let special = delta_special_section(sec.name);
            (
                sec.name,
                characteristics,
                sec.alignment(),
                sec.contents.is_empty(),
                uninit_len,
                special,
            )
                .hash(&mut layout);
            if group.is_some_and(|g| {
                matches!(
                    g.selection as u8,
                    IMAGE_COMDAT_SELECT_SAME_SIZE | IMAGE_COMDAT_SELECT_LARGEST
                )
            }) {
                sec.contents.len().hash(&mut layout);
            }

            let exact =
                group.is_some_and(|g| g.selection == u16::from(IMAGE_COMDAT_SELECT_EXACT_MATCH));
            if special || exact {
                (si, sec.contents, sec.relocations.len()).hash(&mut guard_pdata);
                if matches!(sec.name, b".gfids$y" | b".giats$y" | b".gljmp$y" | b".gehcont$y") {
                    for word in sec.contents.as_chunks::<4>().0 {
                        object
                            .symbol_at(u32::from_le_bytes(*word) as usize)
                            .map(delta_symbol_key)
                            .hash(&mut guard_pdata);
                    }
                }
            }
            for rel in sec.relocations {
                let kind = rel.symbol_type.get();
                let offset = rel.virtual_address.get();
                let sym = object.symbol_at(rel.symbol_table_index.get() as usize);
                if !fixed && relocate::base_reloc_type(kind).is_some() {
                    // A change from an absolute constant to an image address
                    // changes the base relocation table even at the same offset.
                    (si, offset, kind, sym.map(delta_symbol_key)).hash(&mut base_reloc);
                }
                if special || exact {
                    (offset, kind, sym.map(delta_symbol_key)).hash(&mut guard_pdata);
                }
                if gc && !sec.name.starts_with(b".debug$") {
                    (
                        si,
                        relocate::is_thunkable(kind),
                        sym.map(|s| {
                            (s.name, s.record.section_number.get(), s.record.storage_class)
                        }),
                    )
                        .hash(&mut reachability);
                }
            }
        }
        Self {
            ext_sym_hash: ext.digest(),
            sec_layout_hash: layout.digest(),
            base_reloc_hash: base_reloc.digest(),
            guard_pdata_hash: guard_pdata.digest(),
            reachability_hash: reachability.digest(),
        }
    }
}

#[derive(Clone, Copy)]
struct PeSlot {
    section: usize,
    base: usize,
    len: usize,
}

struct PeSection {
    name: Vec<u8>,
    characteristics: u32,
    file_offset: u32,
}

pub(crate) struct CachedPeLayout {
    pub(crate) last_used_epoch: u64,
    output_stamp: FileStamp,
    implib_path: Option<PathBuf>,
    implib_stamp: Option<FileStamp>,
    manifest_hash: Option<u64>,
    input_weaks: Vec<Weak<CachedObject>>,
    fingerprints: Vec<DeltaObjFingerprint>,
    icf_involved: Vec<bool>,
    protected_inputs: FastSet<usize>,
    placed_slots: Vec<Vec<Option<PeSlot>>>,
    symbols: FastMap<Box<[u8]>, relocate::Target>,
    sections: Vec<PeSection>,
    section_rvas: Vec<u32>,
    image_base: u64,
}

struct PePatch {
    offset: u64,
    bytes: Vec<u8>,
}

impl CachedPeLayout {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn refresh_unchanged(
        &mut self,
        args: &Args,
        inputs: &[Input<'_>],
        image_base: u64,
        implib_path: &Option<PathBuf>,
        implib_stamp: Option<FileStamp>,
        manifest_hash: Option<u64>,
        epoch: u64,
    ) -> bool {
        if ((implib_path.is_some() || args.implib.is_some()) && implib_stamp.is_none())
            || self.image_base != image_base
            || &self.implib_path != implib_path
            || self.manifest_hash != manifest_hash
            || self.input_weaks.len() != inputs.len()
        {
            return false;
        }
        let same_inputs = self.input_weaks.iter().zip(inputs).all(|(weak, input)| {
            input.cached.as_ref().is_some_and(|cached| {
                weak.strong_count() > 0 && weak.as_ptr() == Arc::as_ptr(cached)
            })
        });
        if !same_inputs {
            return false;
        }
        let Ok(output_stamp) = FileStamp::read(&args.output) else {
            return false;
        };
        self.output_stamp = output_stamp;
        self.implib_stamp = implib_stamp;
        self.last_used_epoch = epoch;
        true
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        args: &Args,
        link: &Link<'_>,
        sections: &[writer::OutputSection],
        definitions: &Definitions<'_>,
        provided: &HashMap<Vec<u8>, Definition>,
        image_base: u64,
        implib_path: Option<PathBuf>,
        implib_stamp: Option<FileStamp>,
        manifest_hash: Option<u64>,
        gc: bool,
        epoch: u64,
    ) -> Option<Self> {
        if (implib_path.is_some() || args.implib.is_some()) && implib_stamp.is_none() {
            return None;
        }
        let output_stamp = FileStamp::read(&args.output).ok()?;
        let input_weaks = link
            .inputs
            .iter()
            .map(|input| input.cached.as_ref().map(Arc::downgrade))
            .collect::<Option<Vec<_>>>()?;
        let fingerprints = par_inputs(link.inputs.len(), |oi| {
            DeltaObjFingerprint::new(link.inputs[oi].cached.as_ref().unwrap(), args.is_fixed, gc)
        });
        let mut placed_slots: Vec<Vec<_>> = link
            .placed
            .iter()
            .map(|row| {
                row.iter()
                    .map(|place| place.map(|(section, base)| PeSlot { section, base, len: 0 }))
                    .collect()
            })
            .collect();
        for (gi, pieces) in link.section_pieces.iter().enumerate() {
            for (i, &(base, oi, si)) in pieces.iter().enumerate() {
                let end = pieces.get(i + 1).map_or(sections[gi].deferred_len, |&(at, _, _)| at);
                placed_slots[oi][si] = Some(PeSlot { section: gi, base, len: end - base });
            }
        }
        let mut icf_involved = vec![false; link.inputs.len()];
        for (&(loser, _), &(survivor, _)) in &link.folded_sections {
            icf_involved[loser] = true;
            icf_involved[survivor] = true;
        }
        for &(survivor, _) in link.folded.values() {
            icf_involved[survivor] = true;
        }
        let mut symbols = FastMap::default();
        for (name, def) in definitions.iter().chain(provided.iter().map(|(n, d)| (n.as_slice(), d)))
        {
            symbols
                .entry(Box::from(name))
                .or_insert(relocate::Target { section: def.section, offset: def.offset });
        }
        // These directory entries depend on their input contents. The
        // provided table also covers an alias naming a differently named symbol.
        let protected_inputs =
            [b"_load_config_used".as_slice(), b"__load_config_used", b"_tls_used"]
                .into_iter()
                .flat_map(|name| [provided.get(name), definitions.get(name)])
                .flatten()
                .map(|def| def.file)
                .collect();
        Some(Self {
            last_used_epoch: epoch,
            output_stamp,
            implib_path,
            implib_stamp,
            manifest_hash,
            input_weaks,
            fingerprints,
            icf_involved,
            protected_inputs,
            placed_slots,
            symbols,
            sections: sections
                .iter()
                .map(|sec| PeSection {
                    name: sec.name.clone(),
                    characteristics: sec.characteristics,
                    file_offset: sec.file_offset,
                })
                .collect(),
            section_rvas: sections.iter().map(|sec| sec.rva).collect(),
            image_base,
        })
    }

    fn target(
        &self,
        oi: usize,
        _object: &CachedObject,
        sym: &reader::Symbol<'_>,
    ) -> Option<relocate::Target> {
        if reader::is_defined(sym) {
            let section = sym.record.section_number.get();
            let offset = sym.record.value.get();
            if section == IMAGE_SYM_ABSOLUTE {
                return Some(relocate::Target { section: relocate::CONSTANT, offset });
            }
            let si = usize::try_from(section.checked_sub(1)?).ok()?;
            if let Some(slot) = self.placed_slots[oi].get(si).copied().flatten() {
                let offset = u32::try_from(slot.base).ok()?.checked_add(offset)?;
                return Some(relocate::Target { section: slot.section, offset });
            }
            if sym.record.storage_class != IMAGE_SYM_CLASS_EXTERNAL {
                // Static/section symbols inside discarded or ICF-folded COMDATs
                // need full-link COMDAT winner/associative resolution rather
                // than falling back to the global symbol map by name.
                return None;
            }
        }
        self.symbols.get(sym.name).copied()
    }

    fn prepare_patches(
        &self,
        changed: &[(usize, &Arc<CachedObject>)],
        args: &Args,
        gc: bool,
    ) -> Option<Vec<PePatch>> {
        let mut patches = Vec::new();
        for &(oi, object) in changed {
            if self.icf_involved[oi]
                || self.protected_inputs.contains(&oi)
                || (args.guard == Some(true)
                    && object.object.symbols.iter().any(|sym| {
                        reader::is_defined(sym)
                            && matches!(sym.name, b"_load_config_used" | b"__load_config_used")
                    }))
                || DeltaObjFingerprint::new(object, args.is_fixed, gc) != self.fingerprints[oi]
            {
                return None;
            }

            for (sec, slot) in object.object.sections.iter().zip(&self.placed_slots[oi]) {
                let Some(slot) = slot else { continue };
                if delta_special_section(sec.name) {
                    continue;
                }
                if sec.contents.len() > slot.len {
                    return None;
                }
                if sec.contents.is_empty() && sec.relocations.is_empty() {
                    continue;
                }
                let output = &self.sections[slot.section];
                let pad = if output.characteristics & IMAGE_SCN_CNT_CODE != 0 { 0xcc } else { 0 };
                let mut bytes = Vec::with_capacity(slot.len);
                bytes.extend_from_slice(sec.contents);
                bytes.resize(slot.len, pad);
                for rel in sec.relocations {
                    let kind = rel.symbol_type.get();
                    let at = rel.virtual_address.get() as usize;
                    let width = relocate::field_width(kind)?;
                    if !relocate::is_supported(kind) || at.checked_add(width)? > sec.contents.len()
                    {
                        return None;
                    }
                    let sym = object.object.symbol_at(rel.symbol_table_index.get() as usize)?;
                    let target = self.target(oi, object, sym)?;
                    let site = relocate::Site {
                        section: slot.section,
                        offset: u32::try_from(slot.base.checked_add(at)?).ok()?,
                        kind,
                    };
                    relocate::apply_one_in_slice(
                        &mut bytes,
                        at,
                        &site,
                        &target,
                        &self.section_rvas,
                        &output.name,
                        self.image_base,
                    )
                    .ok()?;
                }
                let offset = u64::from(output.file_offset) + slot.base as u64;
                if output.file_offset == 0 || offset + bytes.len() as u64 > self.output_stamp.len {
                    return None;
                }
                patches.push(PePatch { offset, bytes });
            }
        }
        (!patches.is_empty()).then_some(patches)
    }

    pub(crate) fn patch(
        &mut self,
        args: &Args,
        inputs: &[Input<'_>],
        manifest_hash: Option<u64>,
        gc: bool,
    ) -> bool {
        use std::io::{Seek, SeekFrom, Write};

        if inputs.len() != self.input_weaks.len()
            || manifest_hash != self.manifest_hash
            || FileStamp::read(&args.output).ok() != Some(self.output_stamp)
        {
            return false;
        }
        if let Some(path) = &self.implib_path
            && (self.implib_stamp.is_none() || FileStamp::read(path).ok() != self.implib_stamp)
        {
            return false;
        }
        let mut changed = Vec::new();
        for (oi, (input, old)) in inputs.iter().zip(&self.input_weaks).enumerate() {
            let Some(object) = input.cached.as_ref() else { return false };
            if old.strong_count() == 0 || old.as_ptr() != Arc::as_ptr(object) {
                if changed.len() == 16 {
                    return false;
                }
                changed.push((oi, object));
            }
        }
        if changed.is_empty() {
            return false;
        }
        let Some(patches) = self.prepare_patches(&changed, args, gc) else { return false };

        let mut options = fs::OpenOptions::new();
        options.read(true).write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.share_mode(1); // FILE_SHARE_READ
        }
        let Ok(mut file) = options.open(&args.output) else { return false };
        let opened_stamp = file.metadata().and_then(|meta| FileStamp::from_metadata(&meta));
        if opened_stamp.ok() != Some(self.output_stamp) {
            return false;
        }
        for patch in patches {
            if let Err(err) =
                file.seek(SeekFrom::Start(patch.offset)).and_then(|_| file.write_all(&patch.bytes))
            {
                fatal!("mold-link: cannot patch {}: {err}", args.output.display());
            }
        }
        drop(file);
        let Ok(stamp) = FileStamp::read(&args.output) else { return false };
        self.output_stamp = stamp;
        for (oi, object) in changed {
            self.input_weaks[oi] = Arc::downgrade(object);
        }
        true
    }
}
