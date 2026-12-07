//! Applies the relocations of AMD64 COFF objects to the placed image.
//!
//! COFF states a relocation as a position in a section, a symbol, and a
//! type. It has no addend field for x64's relative types, so the number the
//! assembler already left in the bytes is the addend, and the base a
//! `REL32` is measured from is the byte *after* the four-byte field, not
//! the position the record names. Both are easy to get wrong, and both are
//! wrong silently: the image links and runs somewhere else.
//!
//! Only the relative types and `ADDR32NB` are applied here. The
//! section-relative types (`SECTION`, `SECREL`) wait for the unwind and
//! debug info that reads them, and `ADDR64` waits for a consumer: writing
//! numbers before anything consults them only puts addresses in the image
//! that no one reads.

use std::fmt;

use crate::coff::*;
pub use crate::consts::{
    IMAGE_REL_AMD64_ADDR32, IMAGE_REL_AMD64_ADDR32NB, IMAGE_REL_AMD64_ADDR64,
    IMAGE_REL_AMD64_SECREL, IMAGE_REL_AMD64_SECTION,
};
use crate::writer::OutputSection;

/// A place to patch: an output section, an offset inside it, and the type
/// the object file asked for.
#[derive(Debug, Clone, Copy)]
pub struct Site {
    pub section: usize,
    pub offset: u32,
    pub kind: u16,
}

/// Where the symbol came to rest: an output section and an offset inside it.
/// The address itself is the placement's, so it is read here rather than
/// The address a relocation points at: a place in a placed section, or an
/// address that belongs to no section.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub section: usize,
    pub offset: u32,
}

/// A `Target` whose `offset` is already an RVA. The image header is what this
/// is for: `__ImageBase` names the first byte of the image, which lies before
/// the first section, so no section contains it.
pub const ABSOLUTE: usize = usize::MAX;

/// A raw constant that does not move with the image.
pub const CONSTANT: usize = usize::MAX - 1;

/// The RVA a target names.
fn target_rva(sections: &[OutputSection], target: &Target) -> Option<u32> {
    if target.section == ABSOLUTE || target.section == CONSTANT {
        return Some(target.offset);
    }
    sections.get(target.section).map(|section| section.rva.wrapping_add(target.offset))
}

/// Why a relocation cannot be applied: a type the backend does not do yet,
/// a field outside its section, or a distance too far for the field.
#[derive(Debug)]
pub struct RelocateError(String);

impl fmt::Display for RelocateError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for RelocateError {}

macro_rules! relocate_error {
    ($($arg:tt)*) => {
        RelocateError(format!($($arg)*))
    };
}

/// How far past the end of the field a `REL32` of this kind measures from.
/// `REL32` measures from the next byte; `REL32_n` measures from the byte
/// `n` further on, which is how an instruction whose operand sits inside it
/// refers to its target.
pub fn relative_bias(kind: u16) -> Option<i64> {
    match kind {
        IMAGE_REL_AMD64_REL32 => Some(0),
        IMAGE_REL_AMD64_REL32_1 => Some(1),
        IMAGE_REL_AMD64_REL32_2 => Some(2),
        IMAGE_REL_AMD64_REL32_3 => Some(3),
        IMAGE_REL_AMD64_REL32_4 => Some(4),
        IMAGE_REL_AMD64_REL32_5 => Some(5),
        _ => None,
    }
}

/// True when a relocation type measures a distance from the field itself,
/// which is what decides whether an imported function needs a thunk in front
/// of its slot in the import address table.
pub fn is_relative(kind: u16) -> bool {
    relative_bias(kind).is_some()
}

/// The base-relocation types a PE32+ image uses. The loader adds the distance
/// the image moved to the field each entry names, so the type says how wide
/// the field is. The numbers are the ones the format gives: `HIGHLOW` fixes a
/// four-byte field and is 3, `DIR64` an eight-byte one and is 10. Getting them
/// the other way round is not caught by a structural check -- the entry still
/// parses -- it only makes the loaded value wrong.
pub const IMAGE_REL_BASED_ABSOLUTE: u16 = 0;
pub const IMAGE_REL_BASED_HIGHLOW: u16 = 3;
pub const IMAGE_REL_BASED_DIR64: u16 = 10;

/// The base-relocation type a field of this relocation type needs, or None
/// when the field does not hold an address that moves with the image.
///
/// A field written as `ADDR64` or `ADDR32` holds the address itself, so the
/// loader has to add the distance the image moved: `DIR64` and `HIGHLOW`.
/// A field written as `ADDR32NB` holds a **relative** virtual address, which
/// says the same thing wherever the image lands, and a relative field says it
/// twice over -- neither needs an entry, and giving one would make the loader
/// add the distance to a number that was already right.
pub fn base_reloc_type(kind: u16) -> Option<u16> {
    match kind {
        IMAGE_REL_AMD64_ADDR32 => Some(IMAGE_REL_BASED_HIGHLOW),
        IMAGE_REL_AMD64_ADDR64 => Some(IMAGE_REL_BASED_DIR64),
        _ => None,
    }
}

/// Builds the body of a `.reloc` section from the fields that have to be
/// fixed: each is the RVA of the field and the type of fix it needs. The
/// format groups entries by the 4 KiB page the field lies in, each block
/// opening with the page's RVA and the block's own length, and pads a block
/// with `ABSOLUTE` entries so its length stays a multiple of four.
///
/// The pairs are sorted before anything is written, so the bytes do not depend
/// on the order the sites were gathered in -- which for a parallel linker is
/// not an order at all.
pub fn base_relocations(sites: &[(u32, u16)]) -> Vec<u8> {
    let mut sorted: Vec<(u32, u16)> = sites.to_vec();
    sorted.sort_unstable();
    base_relocations_from_sorted(&sorted)
}

/// Builds the body of a `.reloc` section from `(rva, kind)` pairs that are
/// already sorted in ascending order. Avoids copying/re-sorting the input and
/// writes blocks directly into a single output buffer without per-page
/// intermediate allocations.
pub fn base_relocations_from_sorted(sorted: &[(u32, u16)]) -> Vec<u8> {
    if sorted.is_empty() {
        return Vec::new();
    }
    // Estimate: 2 bytes per entry plus an 8-byte header per page (roughly
    // 1 header per 8 entries on typical images).
    let mut out = Vec::with_capacity(sorted.len() * 2 + (sorted.len() / 4).max(16));
    let mut index = 0;
    while index < sorted.len() {
        let page = sorted[index].0 & !0xfff;
        let header_pos = out.len();
        out.extend_from_slice(&page.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        let mut count = 0u32;
        while index < sorted.len() && (sorted[index].0 & !0xfff) == page {
            let offset = sorted[index].0 & 0xfff;
            let entry = ((u32::from(sorted[index].1) << 12) | offset) as u16;
            out.extend_from_slice(&entry.to_le_bytes());
            count += 2;
            index += 1;
        }
        // Pad the block so its length, header included, stays a multiple of
        // four bytes: the loader reads the entries as pairs of bytes and the
        // `ABSOLUTE` type means "skip this one".
        if !count.is_multiple_of(4) {
            out.extend_from_slice(&IMAGE_REL_BASED_ABSOLUTE.to_le_bytes());
            count += 2;
        }
        let block_len = count + 8;
        out[header_pos + 4..header_pos + 8].copy_from_slice(&block_len.to_le_bytes());
    }
    out
}

/// True when a reference of this type can be answered by a jump through the
/// import address table. Relative branches, RVAs (including unwind handlers),
/// and absolute function pointers all name the thunk. Absolute pointers also
/// need a base relocation when the output can be rebased.
pub fn is_thunkable(kind: u16) -> bool {
    is_relative(kind)
        || matches!(
            kind,
            IMAGE_REL_AMD64_ADDR32NB | IMAGE_REL_AMD64_ADDR64 | IMAGE_REL_AMD64_ADDR32
        )
}

/// True for the types this backend applies. A caller that knows the file and
/// section of a site can use this to report an unsupported type by name
/// before the patching starts, which is more use than a message about an
/// anonymous field.
pub fn is_supported(kind: u16) -> bool {
    is_relative(kind)
        || matches!(
            kind,
            IMAGE_REL_AMD64_ADDR32NB | IMAGE_REL_AMD64_ADDR64 | IMAGE_REL_AMD64_ADDR32
        )
        || matches!(kind, IMAGE_REL_AMD64_SECREL | IMAGE_REL_AMD64_SECTION)
}

/// Clears an unresolved reference, including any addend in its field.
pub fn zero_field(sections: &mut [OutputSection], site: &Site) -> Result<(), RelocateError> {
    let width = match site.kind {
        IMAGE_REL_AMD64_ADDR64 => 8,
        IMAGE_REL_AMD64_SECTION => 2,
        IMAGE_REL_AMD64_ADDR32NB | IMAGE_REL_AMD64_ADDR32 | IMAGE_REL_AMD64_SECREL => 4,
        kind if is_relative(kind) => 4,
        kind => return Err(relocate_error!("unsupported relocation type {kind:#x}")),
    };
    let from = field_at(sections, site, width)?;
    sections[site.section].contents[from..from + width].fill(0);
    Ok(())
}

/// The name the format gives a relocation type, so a message can say what is
/// missing in the words a reader of the specification would use. An unknown
/// number has no name to offer.
pub fn type_name(kind: u16) -> Option<&'static str> {
    Some(match kind {
        IMAGE_REL_AMD64_ABSOLUTE => "ABSOLUTE",
        IMAGE_REL_AMD64_ADDR64 => "ADDR64",
        IMAGE_REL_AMD64_ADDR32 => "ADDR32",
        IMAGE_REL_AMD64_ADDR32NB => "ADDR32NB",
        IMAGE_REL_AMD64_REL32 => "REL32",
        IMAGE_REL_AMD64_REL32_1 => "REL32_1",
        IMAGE_REL_AMD64_REL32_2 => "REL32_2",
        IMAGE_REL_AMD64_REL32_3 => "REL32_3",
        IMAGE_REL_AMD64_REL32_4 => "REL32_4",
        IMAGE_REL_AMD64_REL32_5 => "REL32_5",
        IMAGE_REL_AMD64_SECTION => "SECTION",
        IMAGE_REL_AMD64_SECREL => "SECREL",
        IMAGE_REL_AMD64_SECREL7 => "SECREL7",
        IMAGE_REL_AMD64_TOKEN => "TOKEN",
        IMAGE_REL_AMD64_SREL32 => "SREL32",
        IMAGE_REL_AMD64_PAIR => "PAIR",
        IMAGE_REL_AMD64_SSPAN32 => "SSPAN32",
        _ => return None,
    })
}

/// Width in bytes of the field written by a supported relocation kind, or `None`
/// for an unsupported kind.
pub fn field_width(kind: u16) -> Option<usize> {
    if relative_bias(kind).is_some() {
        return Some(size_of::<u32>());
    }
    match kind {
        IMAGE_REL_AMD64_ADDR32NB | IMAGE_REL_AMD64_SECREL | IMAGE_REL_AMD64_ADDR32 => {
            Some(size_of::<u32>())
        }
        IMAGE_REL_AMD64_SECTION => Some(size_of::<u16>()),
        IMAGE_REL_AMD64_ADDR64 => Some(size_of::<u64>()),
        _ => None,
    }
}

/// Applies a relocation using a slice of the output section's raw bytes.
pub fn apply_in_section_slice(
    sec_buf: &mut [u8],
    sec_name: &[u8],
    section_rvas: &[u32],
    site: &Site,
    target: &Target,
    image_base: u64,
) -> Result<(), RelocateError> {
    let (from, _) = slice_field(sec_buf, sec_name, site)?;
    apply_one_in_slice(sec_buf, from, site, target, section_rvas, sec_name, image_base)
}

/// Clears an unresolved relocation in an output section's raw bytes.
pub fn zero_field_in_slice(
    sec_buf: &mut [u8],
    sec_name: &[u8],
    site: &Site,
) -> Result<(), RelocateError> {
    let (from, width) = slice_field(sec_buf, sec_name, site)?;
    sec_buf[from..from + width].fill(0);
    Ok(())
}

fn slice_field(
    sec_buf: &[u8],
    sec_name: &[u8],
    site: &Site,
) -> Result<(usize, usize), RelocateError> {
    let kind = site.kind;
    let width = field_width(kind)
        .ok_or_else(|| relocate_error!("unsupported relocation type {kind:#x}"))?;
    let from = site.offset as usize;
    if from.checked_add(width).is_none_or(|end| end > sec_buf.len()) {
        return Err(relocate_error!(
            "the relocation field at {:#x} of section {} runs past its {} bytes",
            site.offset,
            String::from_utf8_lossy(sec_name),
            sec_buf.len()
        ));
    }
    Ok((from, width))
}

/// Applies one relocation directly into a disjoint byte slice representing
/// `sections[site.section].contents[base .. base + slice.len()]`.
///
/// The caller must guarantee `site.section < section_rvas.len()` and
/// `local_offset + field_width(site.kind) <= slice.len()`. All reads of section
/// metadata use the immutable `section_rvas` table so callers can patch
/// disjoint input-section slices concurrently without aliasing `OutputSection`.
pub fn apply_one_in_slice(
    slice: &mut [u8],
    local_offset: usize,
    site: &Site,
    target: &Target,
    section_rvas: &[u32],
    site_section_name: &[u8],
    image_base: u64,
) -> Result<(), RelocateError> {
    let target_rva = |t: &Target| -> Option<u32> {
        if t.section == ABSOLUTE || t.section == CONSTANT {
            return Some(t.offset);
        }
        section_rvas.get(t.section).map(|&rva| rva.wrapping_add(t.offset))
    };

    if let Some(bias) = relative_bias(site.kind) {
        let field = &mut slice[local_offset..local_offset + size_of::<u32>()];
        let addend = i32::from_le_bytes(field.try_into().unwrap()) as i64;
        let field_end =
            section_rvas[site.section] as i64 + site.offset as i64 + size_of::<u32>() as i64;
        let Some(trva) = target_rva(target).map(i64::from) else {
            return Err(relocate_error!(
                "a relocation names section {}, which the image does not have",
                target.section
            ));
        };
        let displacement = trva - (field_end + bias) + addend;
        let Ok(displacement) = i32::try_from(displacement) else {
            return Err(relocate_error!(
                "the distance from {field_end:#x} to {trva:#x} does not fit a 32-bit \
                 relative reference ({displacement}); a call that far needs a thunk"
            ));
        };
        field.copy_from_slice(&displacement.to_le_bytes());
        return Ok(());
    }

    match site.kind {
        IMAGE_REL_AMD64_ADDR32NB => {
            let field = &mut slice[local_offset..local_offset + size_of::<u32>()];
            let addend = u32::from_le_bytes(field.try_into().unwrap());
            let Some(address) = target_rva(target) else {
                return Err(relocate_error!(
                    "a relocation names section {}, which the image does not have",
                    target.section
                ));
            };
            field.copy_from_slice(&address.wrapping_add(addend).to_le_bytes());
            Ok(())
        }
        IMAGE_REL_AMD64_SECREL => {
            if target.section == ABSOLUTE || target.section == CONSTANT {
                return Err(relocate_error!(
                    "a SECREL field at {:#x} of section {} names a target that is in no section, \
                     so it has no offset within one",
                    site.offset,
                    String::from_utf8_lossy(site_section_name)
                ));
            }
            let field = &mut slice[local_offset..local_offset + size_of::<u32>()];
            let addend = i32::from_le_bytes(field.try_into().unwrap()) as i64;
            let value = (target.offset as i64 + addend) as u32;
            field.copy_from_slice(&value.to_le_bytes());
            Ok(())
        }
        IMAGE_REL_AMD64_SECTION => {
            if target.section == ABSOLUTE || target.section == CONSTANT {
                return Err(relocate_error!(
                    "a SECTION field at {:#x} of section {} names a target that is in no section, \
                     so there is no number to write",
                    site.offset,
                    String::from_utf8_lossy(site_section_name)
                ));
            }
            let Some(index) = target.section.checked_add(1) else {
                return Err(relocate_error!(
                    "a SECTION field at {:#x} of section {} names a section that cannot be numbered",
                    site.offset,
                    String::from_utf8_lossy(site_section_name)
                ));
            };
            let Ok(number) = u16::try_from(index) else {
                return Err(relocate_error!(
                    "the image has {} sections, past what a 16-bit section number can name",
                    section_rvas.len()
                ));
            };
            let field = &mut slice[local_offset..local_offset + size_of::<u16>()];
            let addend = i16::from_le_bytes(field.try_into().unwrap()) as i64;
            let value = (i64::from(number) + addend) as u16;
            field.copy_from_slice(&value.to_le_bytes());
            Ok(())
        }
        IMAGE_REL_AMD64_ADDR64 | IMAGE_REL_AMD64_ADDR32 => {
            let width = if site.kind == IMAGE_REL_AMD64_ADDR64 { 8 } else { 4 };
            let Some(rva) = target_rva(target) else {
                return Err(relocate_error!(
                    "a relocation names section {}, which the image does not have",
                    target.section
                ));
            };
            let field = &mut slice[local_offset..local_offset + width];
            let addend = if width == 8 {
                i64::from_le_bytes(field.try_into().unwrap())
            } else {
                i32::from_le_bytes(field.try_into().unwrap()) as i64
            };
            let address = if target.section == CONSTANT {
                u64::from(target.offset).wrapping_add(addend as u64)
            } else {
                image_base.wrapping_add(rva as u64).wrapping_add(addend as u64)
            };
            if width == 8 {
                field.copy_from_slice(&address.to_le_bytes());
            } else {
                let Ok(fits) = u32::try_from(address) else {
                    return Err(relocate_error!(
                        "the address {address:#x} does not fit a 32-bit absolute field: an \
                         IMAGE_REL_AMD64_ADDR32 needs an image base below 4 GiB"
                    ));
                };
                field.copy_from_slice(&fits.to_le_bytes());
            }
            Ok(())
        }
        other => Err(relocate_error!(
            "the relocation type {other:#x} is not applied yet: the section-relative types \
             for unwind and debug info come in stage 2"
        )),
    }
}

/// Patches every site with the distance to its target, or with the address it
/// names. `image_base` is needed for the absolute types: a field that holds a
/// whole address says where the image will be loaded, not how far away
/// something is, so it cannot be written from the section table alone.
pub fn apply(
    sections: &mut [OutputSection],
    sites: &[(Site, Target)],
    image_base: u64,
) -> Result<(), RelocateError> {
    for (site, target) in sites {
        let bias = match relative_bias(site.kind) {
            Some(bias) => bias,
            None if site.kind == IMAGE_REL_AMD64_ADDR32NB => {
                // An absolute RVA field: applied in place, and the loop
                // carries on to the relocations after it.
                apply_addr32nb(sections, site, target)?;
                continue;
            }
            None if site.kind == IMAGE_REL_AMD64_SECREL => {
                apply_secrel(sections, site, target)?;
                continue;
            }
            None if site.kind == IMAGE_REL_AMD64_SECTION => {
                apply_secidx(sections, site, target)?;
                continue;
            }
            None if matches!(site.kind, IMAGE_REL_AMD64_ADDR64 | IMAGE_REL_AMD64_ADDR32) => {
                apply_absolute(sections, site, target, image_base)?;
                continue;
            }
            None => {
                return Err(relocate_error!(
                    "the relocation type {:#x} is not applied yet: the section-relative types \
                     for unwind and debug info come in stage 2",
                    site.kind
                ));
            }
        };

        let Some(section) = sections.get(site.section) else {
            return Err(relocate_error!(
                "a relocation names section {}, which the image does not have",
                site.section
            ));
        };

        let from = site.offset as usize;
        if from + size_of::<u32>() > section.contents.len() {
            return Err(relocate_error!(
                "the relocation field at {:#x} of section {} runs past its {} bytes",
                site.offset,
                String::from_utf8_lossy(&section.name),
                section.contents.len()
            ));
        }

        // The addend is the number the assembler left in the field, and the
        // base is the byte after the field, moved on by the type's bias.
        let addend = i32::from_le_bytes([
            section.contents[from],
            section.contents[from + 1],
            section.contents[from + 2],
            section.contents[from + 3],
        ]) as i64;
        let field_end = section.rva as i64 + site.offset as i64 + size_of::<u32>() as i64;
        let Some(target_rva) = target_rva(sections, target).map(i64::from) else {
            return Err(relocate_error!(
                "a relocation names section {}, which the image does not have",
                target.section
            ));
        };
        let displacement = target_rva - (field_end + bias) + addend;

        let Ok(displacement) = i32::try_from(displacement) else {
            return Err(relocate_error!(
                "the distance from {field_end:#x} to {target_rva:#x} does not fit a 32-bit \
                 relative reference ({displacement}); a call that far needs a thunk"
            ));
        };

        sections[site.section].contents[from..from + size_of::<u32>()]
            .copy_from_slice(&displacement.to_le_bytes());
    }
    Ok(())
}

/// Writes an `ADDR32NB` field: the target's RVA, with what the assembler
/// left in the field as the addend. Such a field is absolute in RVA terms,
/// so it stays right however the sections are arranged. An image that may
/// be moved from its preferred base (`/FIXED:NO`) needs a base relocation
/// record for it too, which comes with that option.
fn apply_addr32nb(
    sections: &mut [OutputSection],
    site: &Site,
    target: &Target,
) -> Result<(), RelocateError> {
    let Some(section) = sections.get(site.section) else {
        return Err(relocate_error!(
            "a relocation names section {}, which the image does not have",
            site.section
        ));
    };
    let from = site.offset as usize;
    if from + size_of::<u32>() > section.contents.len() {
        return Err(relocate_error!(
            "the relocation field at {:#x} of section {} runs past its {} bytes",
            site.offset,
            String::from_utf8_lossy(&section.name),
            section.contents.len()
        ));
    }
    let addend = u32::from_le_bytes([
        section.contents[from],
        section.contents[from + 1],
        section.contents[from + 2],
        section.contents[from + 3],
    ]);
    let Some(address) = target_rva(sections, target) else {
        return Err(relocate_error!(
            "a relocation names section {}, which the image does not have",
            target.section
        ));
    };
    let value = address.wrapping_add(addend);
    sections[site.section].contents[from..from + size_of::<u32>()]
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Writes a field that holds an offset **within the section the target lives
/// in**: not an address, and not an offset in this section. Unwind info names
/// its language-specific data this way, and so do the CRT's TLS records; the
/// pair is completed by `apply_secidx`, which names the section.
fn apply_secrel(
    sections: &mut [OutputSection],
    site: &Site,
    target: &Target,
) -> Result<(), RelocateError> {
    if target.section == ABSOLUTE || target.section == CONSTANT {
        return Err(relocate_error!(
            "a SECREL field at {:#x} of section {} names a target that is in no section, \
             so it has no offset within one",
            site.offset,
            section_name(sections, site.section)
        ));
    }
    let from = field_at(sections, site, size_of::<u32>())?;
    let addend = i32::from_le_bytes([
        sections[site.section].contents[from],
        sections[site.section].contents[from + 1],
        sections[site.section].contents[from + 2],
        sections[site.section].contents[from + 3],
    ]) as i64;
    let value = (target.offset as i64 + addend) as u32;
    sections[site.section].contents[from..from + size_of::<u32>()]
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// Writes the section number a SECREL belongs to: the position of the target's
/// section in the image's section table, counted from one. The order of
/// `sections` here is the order the writer puts in the table, which is what
/// makes the number mean anything; a test fixes that agreement.
fn apply_secidx(
    sections: &mut [OutputSection],
    site: &Site,
    target: &Target,
) -> Result<(), RelocateError> {
    if target.section == ABSOLUTE || target.section == CONSTANT {
        return Err(relocate_error!(
            "a SECTION field at {:#x} of section {} names a target that is in no section, \
             so there is no number to write",
            site.offset,
            section_name(sections, site.section)
        ));
    }
    let Some(index) = target.section.checked_add(1) else {
        return Err(relocate_error!(
            "a SECTION field at {:#x} of section {} names a section that cannot be numbered",
            site.offset,
            section_name(sections, site.section)
        ));
    };
    let Ok(number) = u16::try_from(index) else {
        return Err(relocate_error!(
            "the image has {} sections, past what a 16-bit section number can name",
            sections.len()
        ));
    };
    let from = field_at(sections, site, size_of::<u16>())?;
    let addend = i16::from_le_bytes([
        sections[site.section].contents[from],
        sections[site.section].contents[from + 1],
    ]) as i64;
    let value = (i64::from(number) + addend) as u16;
    sections[site.section].contents[from..from + size_of::<u16>()]
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

/// The bytes of a relocation field, checked against the section's contents.
fn field_at(sections: &[OutputSection], site: &Site, width: usize) -> Result<usize, RelocateError> {
    let Some(section) = sections.get(site.section) else {
        return Err(relocate_error!(
            "a relocation names section {}, which the image does not have",
            site.section
        ));
    };
    let from = site.offset as usize;
    if from + width > section.contents.len() {
        return Err(relocate_error!(
            "the relocation field at {:#x} of section {} runs past its {} bytes",
            site.offset,
            String::from_utf8_lossy(&section.name),
            section.contents.len()
        ));
    }
    Ok(from)
}

/// The name of a section for a message, or its number when there is none.
fn section_name(sections: &[OutputSection], index: usize) -> String {
    match sections.get(index) {
        Some(section) => String::from_utf8_lossy(&section.name).into_owned(),
        None => format!("#{index}"),
    }
}

/// Writes a field that holds a whole address: `ADDR64` (8 bytes) or `ADDR32`
/// (4 bytes). The number is where the image sits in memory plus how far into
/// it the target lies, and the assembler may have left an addend in the field
/// already. An `ADDR32` whose address does not fit four bytes is refused
/// rather than silently truncated: the CRT's initializer arrays and vtables
/// use `ADDR64` precisely because a 64-bit image base does not fit otherwise.
///
/// An image that can be moved from its preferred base needs a base relocation
/// record for each field written here, which comes with `/FIXED:NO`.
fn apply_absolute(
    sections: &mut [OutputSection],
    site: &Site,
    target: &Target,
    image_base: u64,
) -> Result<(), RelocateError> {
    let width = if site.kind == IMAGE_REL_AMD64_ADDR64 { 8 } else { 4 };
    let Some(section) = sections.get(site.section) else {
        return Err(relocate_error!(
            "a relocation names section {}, which the image does not have",
            site.section
        ));
    };
    let from = site.offset as usize;
    if from + width > section.contents.len() {
        return Err(relocate_error!(
            "the relocation field at {:#x} of section {} runs past its {} bytes",
            site.offset,
            String::from_utf8_lossy(&section.name),
            section.contents.len()
        ));
    }
    let Some(rva) = target_rva(sections, target) else {
        return Err(relocate_error!(
            "a relocation names section {}, which the image does not have",
            target.section
        ));
    };

    // The addend is what the assembler left in the field. A 32-bit field's
    // value is read as signed, which is how a negative offset written by an
    // object is carried; a 64-bit field is normally zero.
    let field = &sections[site.section].contents[from..from + width];
    let addend = if width == 8 {
        i64::from_le_bytes(field.try_into().unwrap())
    } else {
        i32::from_le_bytes(field.try_into().unwrap()) as i64
    };
    let address = if target.section == CONSTANT {
        u64::from(target.offset).wrapping_add(addend as u64)
    } else {
        image_base.wrapping_add(rva as u64).wrapping_add(addend as u64)
    };

    let out = &mut sections[site.section].contents[from..from + width];
    if width == 8 {
        out.copy_from_slice(&address.to_le_bytes());
    } else {
        let Ok(fits) = u32::try_from(address) else {
            return Err(relocate_error!(
                "the address {address:#x} does not fit a 32-bit absolute field: an \
                 IMAGE_REL_AMD64_ADDR32 needs an image base below 4 GiB"
            ));
        };
        out.copy_from_slice(&fits.to_le_bytes());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    /// The base the tests patch against: the default preferred address, so a
    /// test can write out what the format says an absolute field holds.
    #[test]
    fn absolute_constants_do_not_include_the_image_base() {
        let mut sections = [code(vec![0; 16])];
        apply_at(
            &mut sections,
            &[
                (
                    Site { section: 0, offset: 0, kind: IMAGE_REL_AMD64_ADDR64 },
                    Target { section: CONSTANT, offset: 42 },
                ),
                (
                    Site { section: 0, offset: 8, kind: IMAGE_REL_AMD64_ADDR64 },
                    Target { section: ABSOLUTE, offset: 42 },
                ),
            ],
        )
        .unwrap();
        assert_eq!(&sections[0].contents[..8], &42u64.to_le_bytes());
        assert_eq!(&sections[0].contents[8..], &(TEST_BASE + 42).to_le_bytes());
    }

    const TEST_BASE: u64 = 0x1_4000_0000;

    fn apply_at(
        sections: &mut [OutputSection],
        sites: &[(Site, Target)],
    ) -> Result<(), RelocateError> {
        apply(sections, sites, TEST_BASE)
    }

    fn code(bytes: Vec<u8>) -> OutputSection {
        OutputSection {
            deferred_len: 0,
            name: b".text".to_vec(),
            characteristics: IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ,
            contents: bytes,
            virtual_extra: 0,
            rva: 0x1000,
            file_offset: 0x200,
        }
    }

    #[test]
    fn zero_fields_clear_addends_and_check_bounds() {
        for (kind, width) in [
            (IMAGE_REL_AMD64_ADDR64, 8),
            (IMAGE_REL_AMD64_SECTION, 2),
            (IMAGE_REL_AMD64_ADDR32NB, 4),
            (IMAGE_REL_AMD64_ADDR32, 4),
            (IMAGE_REL_AMD64_SECREL, 4),
            (IMAGE_REL_AMD64_REL32, 4),
            (IMAGE_REL_AMD64_REL32_1, 4),
            (IMAGE_REL_AMD64_REL32_2, 4),
            (IMAGE_REL_AMD64_REL32_3, 4),
            (IMAGE_REL_AMD64_REL32_4, 4),
            (IMAGE_REL_AMD64_REL32_5, 4),
        ] {
            let mut sections = [code(vec![0xff; width + 2])];
            let site = Site { section: 0, offset: 1, kind };
            zero_field(&mut sections, &site).unwrap();
            assert_eq!(&sections[0].contents[1..1 + width], vec![0; width]);
            assert_eq!(sections[0].contents[0], 0xff);
            assert_eq!(sections[0].contents[width + 1], 0xff);
            assert!(zero_field(&mut sections, &Site { offset: 3, ..site }).is_err());
            assert!(zero_field(&mut sections, &Site { section: 1, ..site }).is_err());
            assert!(zero_field(&mut sections, &Site { kind: 0xffff, ..site }).is_err());
        }
    }

    #[test]
    fn a_type_outside_the_table_has_no_name() {
        // Every type the AMD64 table holds (0x00 through 0x10 in the
        // specification) has a name a message can use, and every number
        // outside it has none: that absence is the line between a type still
        // to be applied and an object that cannot be right (`COFF-TEST
        // abs-error.sh`).
        for kind in 0x00..=0x10u16 {
            assert!(type_name(kind).is_some(), "the table holds {kind:#x}");
        }
        for kind in [0x11, 0x13, 0x14, 0xFF, 0xFFFF] {
            assert!(type_name(kind).is_none(), "{kind:#x} is not in the table");
        }
    }

    #[test]
    fn base_relocations_group_by_page_and_pad_a_block() {
        // Two fields in one page: one block whose length counts its own header,
        // and no padding because two entries are already four bytes.
        let body = base_relocations(&[
            (0x1008, IMAGE_REL_BASED_HIGHLOW),
            (0x1010, IMAGE_REL_BASED_HIGHLOW),
        ]);
        assert_eq!(
            body,
            vec![
                0x00, 0x10, 0x00, 0x00, // the page: 0x1000
                12, 0x00, 0x00, 0x00, // the block's own length, header included
                0x08, 0x30, // HIGHLOW (3) at offset 0x008
                0x10, 0x30, // HIGHLOW at offset 0x010
            ]
        );

        // One entry alone leaves two bytes: an ABSOLUTE entry pads the block to
        // a multiple of four, which the loader skips.
        let body = base_relocations(&[(0x2004, IMAGE_REL_BASED_DIR64)]);
        assert_eq!(body.len(), 12);
        assert_eq!(u32::from_le_bytes([body[4], body[5], body[6], body[7]]), 12);
        let first = u16::from_le_bytes([body[8], body[9]]);
        assert_eq!(first >> 12, IMAGE_REL_BASED_DIR64);
        assert_eq!(first & 0xfff, 4);
        assert_eq!(
            u16::from_le_bytes([body[10], body[11]]),
            IMAGE_REL_BASED_ABSOLUTE,
            "the pad entry is not ABSOLUTE"
        );

        // Fields in two pages give two blocks, in page order.
        let body = base_relocations(&[
            (0x3000, IMAGE_REL_BASED_HIGHLOW),
            (0x2000, IMAGE_REL_BASED_HIGHLOW),
        ]);
        assert_eq!(u32::from_le_bytes([body[0], body[1], body[2], body[3]]), 0x2000);
        let second_block = 8 + 4; // the first block is a padded pair
        assert_eq!(
            u32::from_le_bytes([
                body[second_block],
                body[second_block + 1],
                body[second_block + 2],
                body[second_block + 3]
            ]),
            0x3000
        );
    }

    #[test]
    fn the_order_sites_are_gathered_in_does_not_move_the_bytes() {
        let sites = [
            (0x1020u32, IMAGE_REL_BASED_HIGHLOW),
            (0x1004, IMAGE_REL_BASED_DIR64),
            (0x2010, IMAGE_REL_BASED_HIGHLOW),
        ];
        let mut shuffled = sites;
        shuffled.swap(0, 2);
        shuffled.swap(1, 2);
        assert_eq!(base_relocations(&sites), base_relocations(&shuffled));
    }

    #[test]
    fn function_references_can_be_answered_by_a_thunk() {
        assert!(is_thunkable(IMAGE_REL_AMD64_REL32));
        assert!(is_thunkable(IMAGE_REL_AMD64_REL32_1));
        assert!(is_thunkable(IMAGE_REL_AMD64_ADDR32NB));
        assert!(is_thunkable(IMAGE_REL_AMD64_ADDR64));
        assert!(is_thunkable(IMAGE_REL_AMD64_ADDR32));
        assert!(!is_thunkable(IMAGE_REL_AMD64_SECREL));
        assert!(!is_thunkable(IMAGE_REL_AMD64_SECTION));
        assert!(!is_thunkable(IMAGE_REL_AMD64_ABSOLUTE));
        // Being thunkable says nothing about whether the field can be
        // written: that stays a separate question.
        assert!(is_supported(IMAGE_REL_AMD64_ADDR32NB));
        assert!(!is_supported(IMAGE_REL_AMD64_SECREL7));
    }

    #[test]
    fn rel32_measures_from_the_byte_after_the_field() {
        // The fixture's shape: `jmp answer` first, `answer` starting 16
        // bytes in (the second chunk of the same section, kept 16-aligned).
        let section = code(vec![
            0xe9, 0x00, 0x00, 0x00, 0x00, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc, 0xcc,
            0xcc, 0xcc, 0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3,
        ]);
        let mut sections = vec![section];
        apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_REL32 },
                Target { section: 0, offset: 16 },
            )],
        )
        .unwrap();
        // 0x1010 - 0x1005 = 0xb, the distance to the byte after the field.
        assert_eq!(&sections[0].contents[1..5], &[0x0b, 0x00, 0x00, 0x00][..]);
    }

    #[test]
    fn the_number_already_in_the_field_is_the_addend() {
        // An assembler that left 2 in the field expects it counted in.
        let mut sections = vec![code(vec![0xe9, 0x02, 0x00, 0x00, 0x00])];
        apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_REL32 },
                Target { section: 0, offset: 16 },
            )],
        )
        .unwrap();
        assert_eq!(&sections[0].contents[1..5], &[0x0d, 0x00, 0x00, 0x00][..]);
    }

    #[test]
    fn a_secrel_pair_holds_an_offset_and_a_section_number() {
        // `lld-link`'s answer for `.secrel32 mark` / `.secidx mark` with
        // `mark` six bytes into a `.text` that is the first section: the
        // offset within that section, and the number 1 -- not an address, and
        // not an offset in the section holding the field.
        let mut sections = vec![
            code(vec![0u8; 8]),
            writer_section(b".rdata", IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ, 8),
        ];
        sections[0].rva = 0x1000;
        sections[1].rva = 0x2000;
        apply_at(
            &mut sections,
            &[
                (
                    Site { section: 1, offset: 0, kind: IMAGE_REL_AMD64_SECREL },
                    Target { section: 0, offset: 6 },
                ),
                (
                    Site { section: 1, offset: 4, kind: IMAGE_REL_AMD64_SECTION },
                    Target { section: 0, offset: 6 },
                ),
            ],
        )
        .expect("a SECREL/SECTION pair");
        assert_eq!(&sections[1].contents[0..4], &6u32.to_le_bytes());
        assert_eq!(
            &sections[1].contents[4..6],
            &1u16.to_le_bytes(),
            "the first section is number 1"
        );

        // A field that runs past the section it sits in is refused, not
        // written.
        let err = apply_at(
            &mut sections,
            &[(
                Site { section: 1, offset: 8, kind: IMAGE_REL_AMD64_SECTION },
                Target { section: 0, offset: 0 },
            )],
        )
        .expect_err("a two-byte field past the section");
        assert!(err.to_string().contains("runs past"), "{err}");
    }

    #[test]
    fn a_secrel_pair_cannot_name_a_place_outside_every_section() {
        // `__ImageBase` is in no section, so it has no offset within one and
        // no section to number.
        let mut sections = vec![code(vec![0u8; 8])];
        for kind in [IMAGE_REL_AMD64_SECREL, IMAGE_REL_AMD64_SECTION] {
            let err = apply_at(
                &mut sections,
                &[(Site { section: 0, offset: 0, kind }, Target { section: ABSOLUTE, offset: 0 })],
            )
            .expect_err("a section-relative field with no section");
            let message = err.to_string();
            assert!(
                message.contains("no section") || message.contains("in no section"),
                "{message}"
            );
        }
    }

    /// A section that holds data rather than code, for a pair that lives in
    /// one.
    fn writer_section(name: &[u8], characteristics: u32, len: usize) -> OutputSection {
        let mut section = OutputSection::new(name.to_vec(), characteristics);
        section.contents = vec![0; len];
        section.file_offset = 0x400;
        section
    }

    #[test]
    fn an_absolute_field_holds_where_the_image_sits() {
        // `.quad answer`: the CRT's initializer arrays (`@i`/`.CRT$XIAA`) and
        // C++ vtables hold whole addresses, and a whole address needs the
        // image base, not just the section table.
        let mut sections = vec![code(vec![0u8; 8])];
        sections[0].rva = 0x1000;
        apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 0, kind: IMAGE_REL_AMD64_ADDR64 },
                Target { section: 0, offset: 0x20 },
            )],
        )
        .expect("an absolute 64-bit field");
        assert_eq!(
            &sections[0].contents[0..8],
            &(TEST_BASE + 0x1020).to_le_bytes(),
            "the 64-bit field must hold image base plus RVA"
        );
    }

    #[test]
    fn a_four_byte_absolute_field_works_below_four_gib() {
        // The 32-bit form is the same rule with a smaller box: it applies
        // when the image base leaves room, and the addend the assembler left
        // in the field is carried, a negative one read as signed.
        let mut sections = vec![code(vec![0xf0, 0xff, 0xff, 0xff, 0, 0, 0, 0])];
        sections[0].rva = 0x1000;
        apply(
            &mut sections,
            &[
                (
                    Site { section: 0, offset: 4, kind: IMAGE_REL_AMD64_ADDR32 },
                    Target { section: 0, offset: 0x20 },
                ),
                (
                    Site { section: 0, offset: 0, kind: IMAGE_REL_AMD64_ADDR32 },
                    Target { section: 0, offset: 0x1010 },
                ),
            ],
            0x40_0000,
        )
        .expect("an absolute 32-bit field");
        assert_eq!(&sections[0].contents[4..8], &0x401020u32.to_le_bytes());
        // The target's own address is section RVA plus offset, so 0x1000 +
        // 0x1010 - 16 = 0x2000 past the base.
        assert_eq!(&sections[0].contents[0..4], &0x402000u32.to_le_bytes(), "-16 must be kept");
    }

    #[test]
    fn an_absolute_field_too_wide_for_its_type_is_refused() {
        // An `ADDR32` cannot hold a 64-bit image base. Truncating it would put
        // a wrong address in a vtable, so the link says what does not fit.
        let mut sections = vec![code(vec![0u8; 4])];
        sections[0].rva = 0x1000;
        let err = apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 0, kind: IMAGE_REL_AMD64_ADDR32 },
                Target { section: ABSOLUTE, offset: 0xFFFF_FFF0 },
            )],
        )
        .expect_err("an address past 4 GiB");
        assert!(err.to_string().contains("does not fit a 32-bit absolute field"), "{err}");
    }

    #[test]
    fn a_target_outside_every_section_is_an_rva_of_its_own() {
        // `__ImageBase`: the first byte of the image comes before the first
        // section, so a reference to it cannot name a section. The target
        // carries the RVA itself, and the distance is still measured from the
        // byte after the field.
        let mut sections = vec![code(vec![
            0xe9, 0x00, 0x00, 0x00, 0x00, // a call to the image header
            0x00, 0x00, 0x00, 0x00, // and an RVA field naming it
        ])];
        sections[0].rva = 0x1000;
        apply_at(
            &mut sections,
            &[
                (
                    Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_REL32 },
                    Target { section: ABSOLUTE, offset: 0 },
                ),
                (
                    Site { section: 0, offset: 5, kind: IMAGE_REL_AMD64_ADDR32NB },
                    Target { section: ABSOLUTE, offset: 0 },
                ),
            ],
        )
        .unwrap();
        let bytes = &sections[0].contents;
        assert_eq!(&bytes[1..5], &(-0x1005i32).to_le_bytes()[..], "the call must reach RVA 0");
        assert_eq!(&bytes[5..9], &0u32.to_le_bytes()[..], "the RVA field holds zero");

        // A section number the image does not have is still refused, by name.
        let err = apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 5, kind: IMAGE_REL_AMD64_ADDR32NB },
                Target { section: 7, offset: 0 },
            )],
        )
        .expect_err("a section the image does not have");
        assert!(err.to_string().contains("names section 7"), "{err}");
    }

    #[test]
    fn addr32nb_holds_the_targets_rva() {
        // A pointer field that names something elsewhere in the image: the
        // field gets the target's RVA, plus whatever the assembler left in
        // it as an addend.
        let mut sections = vec![
            code(vec![0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3]),
            OutputSection {
                deferred_len: 0,
                name: b".rdata".to_vec(),
                characteristics: IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ,
                contents: vec![0x00, 0x00, 0x00, 0x00],
                virtual_extra: 0,
                rva: 0x2000,
                file_offset: 0x400,
            },
        ];
        sections[0].rva = 0x1000;
        let sites = vec![(
            Site { section: 1, offset: 0, kind: IMAGE_REL_AMD64_ADDR32NB },
            Target { section: 0, offset: 1 },
        )];
        apply_at(&mut sections, &sites).unwrap();
        assert_eq!(sections[1].contents, 0x1001u32.to_le_bytes());

        // The field's own contents are the addend, so a non-zero start adds.
        sections[1].contents.copy_from_slice(&4u32.to_le_bytes());
        apply_at(&mut sections, &sites).unwrap();
        assert_eq!(sections[1].contents, 0x1005u32.to_le_bytes());
    }

    #[test]
    fn an_addr32nb_does_not_stop_the_relocations_after_it() {
        // The bug this pins: applying one absolute RVA field used to end the
        // pass, leaving every later relocation -- of any type -- untouched.
        let mut sections = vec![code(vec![
            0xe9, 0x00, 0x00, 0x00, 0x00, // a call measured from after its field
            0x00, 0x00, 0x00, 0x00, // an ADDR32NB field
            0x00, 0x00, 0x00, 0x00, // and another
        ])];
        sections[0].rva = 0x1000;
        apply_at(
            &mut sections,
            &[
                (
                    Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_REL32 },
                    Target { section: 0, offset: 20 },
                ),
                (
                    Site { section: 0, offset: 5, kind: IMAGE_REL_AMD64_ADDR32NB },
                    Target { section: 0, offset: 20 },
                ),
                (
                    Site { section: 0, offset: 9, kind: IMAGE_REL_AMD64_ADDR32NB },
                    Target { section: 0, offset: 0 },
                ),
            ],
        )
        .unwrap();
        let bytes = &sections[0].contents;
        assert_eq!(&bytes[1..5], &0x0fu32.to_le_bytes()[..], "the call was not patched");
        assert_eq!(&bytes[5..9], &0x1014u32.to_le_bytes()[..], "the first RVA field");
        assert_eq!(&bytes[9..13], &0x1000u32.to_le_bytes()[..], "the second RVA field");
    }

    #[test]
    fn rel32_variants_move_the_base_further_on() {
        let mut sections = vec![code(vec![0xe9, 0x00, 0x00, 0x00, 0x00])];
        apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_REL32_3 },
                Target { section: 0, offset: 16 },
            )],
        )
        .unwrap();
        // The base is three bytes past the end of the field: 0x1010 - 0x1008.
        assert_eq!(&sections[0].contents[1..5], &[0x08, 0x00, 0x00, 0x00][..]);
    }

    #[test]
    fn a_target_in_another_section_works() {
        let mut first = code(vec![0xe9, 0x00, 0x00, 0x00, 0x00]);
        first.rva = 0x1000;
        let mut second = code(vec![0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3]);
        second.rva = 0x2000;
        second.file_offset = 0x400;
        let mut sections = vec![first, second];
        apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_REL32 },
                Target { section: 1, offset: 0 },
            )],
        )
        .unwrap();
        // 0x2000 - 0x1005 = 0xffb.
        assert_eq!(&sections[0].contents[1..5], &[0xfb, 0x0f, 0x00, 0x00][..]);
    }

    #[test]
    fn relocations_that_need_more_are_named() {
        // `SECREL` and `SECTION` are applied now; `SECREL7` and `SREL32` are
        // the ones that still have no code behind them, and the point is that
        // a patcher never quietly leaves a field at zero.
        let mut sections = vec![code(vec![0x00, 0x00, 0x00, 0x00, 0x00])];
        let err = apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_SECREL7 },
                Target { section: 0, offset: 0 },
            )],
        )
        .expect_err("a three-byte section-relative relocation was applied");
        assert!(err.to_string().contains("not applied yet"), "{err}");

        // A field that runs off the end of its section is a bad object, not
        // a wild write.
        let mut sections = vec![code(vec![0xe9, 0x00, 0x00])];
        let err = apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_REL32 },
                Target { section: 0, offset: 0 },
            )],
        )
        .expect_err("a field past the section was applied");
        assert!(err.to_string().contains("runs past"), "{err}");

        // So is a target too far away for the field to hold.
        let mut near = code(vec![0xe9, 0xff, 0xff, 0xff, 0xff]);
        near.rva = 0;
        let mut far = code(vec![0x90]);
        far.rva = 0xffff_fff0;
        let mut sections = vec![near, far];
        let err = apply_at(
            &mut sections,
            &[(
                Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_REL32 },
                Target { section: 1, offset: 0 },
            )],
        )
        .expect_err("a too-far target was applied");
        assert!(err.to_string().contains("does not fit"), "{err}");
    }
}
