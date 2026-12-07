//! Linker map file output.

use std::path::PathBuf;

use crate::cmdline::Args;
use crate::coff::*;
use crate::context::Link;
use crate::layout::section_row;
use crate::symbols::{Definitions, display};
use crate::{relocate, writer};

/// The map `/MAP` asks for: which input put which bytes where. The finished
/// image cannot answer that question from outside -- its contents carry the
/// relocated addresses, so searching for an object's bytes misses every piece
/// that has a relocation (measured in 4-A-xix) -- and `lld-link`'s map is what
/// a user compares against, so the two blocks that matter here are the pieces
/// making up each output section and the public symbols naming the input each
/// came from. The columns that would make the file differ from run to run (the
/// timestamp) or need the loader's view (`Rva+Base`) are left out; the order is
/// the placement's, not a hash's.
pub(crate) fn write_map(
    args: &Args,
    link: &Link<'_>,
    sections: &[writer::OutputSection],
    definitions: &Definitions<'_>,
) -> Result<(), String> {
    let path = match args.map.as_deref() {
        Some(name) if !name.is_empty() => PathBuf::from(name),
        _ => {
            let mut name = args.output.clone();
            name.set_extension("map");
            name
        }
    };
    let mut text = format!("{}\n\n", args.output.display());
    text.push_str(" Start         Length     Name                   Class   Object\n");
    let mut pieces: Vec<(usize, usize, String, String, usize, u32)> = Vec::new();
    for (oi, input) in link.inputs.iter().enumerate() {
        for (si, sec) in input.object.sections.iter().enumerate() {
            let Some((gi, offset)) = link.placed[oi][si] else { continue };
            if sec.contents.is_empty() {
                continue;
            }
            pieces.push((
                gi,
                offset,
                display(sec.name).into_owned(),
                input.name.clone(),
                sec.contents.len(),
                sections[gi].characteristics,
            ));
        }
    }
    pieces.sort_by_key(|piece| (piece.0, piece.1, piece.2.clone(), piece.3.clone()));
    for (gi, offset, name, input, len, ch) in &pieces {
        // Segment numbers count from one, as `lld-link`'s map does.
        let segment = section_row(sections, *gi);
        // The object is named in quotes: a path holds spaces, and 4-A-xxv
        // measured how a padded column makes a reader guess where one field
        // ends. The column itself is a divergence from `lld-link`, which does
        // not say which input a piece came from.
        text.push_str(&format!(
            " {segment:04x}:{offset:08x} {len:08x}H {name:<24} {:<6} \"{input}\"\n",
            section_class(*ch),
            input = input.replace('"', "'")
        ));
    }
    text.push_str("\n Address         Publics by Value              Lib:Object\n");
    // The rank word keeps `lld-link`'s order at one address: the survivor's
    // own name first, the names that folded onto it after (段階MAP-FOLD).
    let mut pubs: Vec<(usize, u32, u8, String, String)> = Vec::new();
    for (symbol, def) in definitions.iter() {
        if def.file == usize::MAX
            || (def.section == relocate::ABSOLUTE || def.section == relocate::CONSTANT)
        {
            continue;
        }
        pubs.push((
            def.section,
            def.offset,
            0,
            String::from_utf8_lossy(symbol).into_owned(),
            link.inputs[def.file].name.clone(),
        ));
    }
    for (soi, ssi, symbol, origin) in &link.fold_rows {
        let Some((gi, offset)) = link.placed[*soi][*ssi] else { continue };
        pubs.push((gi, offset as u32, 1, symbol.clone(), origin.clone()));
    }
    pubs.sort_by_key(|p| (p.0, p.1, p.2, p.3.clone(), p.4.clone()));
    for (gi, offset, _, symbol, origin) in &pubs {
        let segment = section_row(sections, *gi);
        // Quoted for the same reason as the pieces above: the name holds
        // spaces, and reading it back out should not depend on column widths.
        text.push_str(&format!(
            " {segment:04x}:{offset:08x}       {symbol:<30} \"{origin}\"\n",
            origin = origin.replace('"', "'")
        ));
    }
    std::fs::write(&path, text).map_err(|err| {
        format!("mold-link: {}: the map could not be written: {err}", path.display())
    })
}

/// The class word `lld-link`'s map puts next to a section.
fn section_class(characteristics: u32) -> &'static str {
    if characteristics & IMAGE_SCN_CNT_CODE != 0 {
        "CODE"
    } else if characteristics & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
        "BSS"
    } else if characteristics & IMAGE_SCN_CNT_INITIALIZED_DATA != 0 {
        "DATA"
    } else {
        "OTHER"
    }
}
