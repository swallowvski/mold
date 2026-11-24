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
/// passed in by a caller that might read it before the placement.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    pub section: usize,
    pub offset: u32,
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
fn relative_bias(kind: u16) -> Option<i64> {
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

/// Patches every site with the distance to its target.
pub fn apply(
    sections: &mut [OutputSection],
    sites: &[(Site, Target)],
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
            None => {
                return Err(relocate_error!(
                    "the relocation type {:#x} is not applied yet: the section-relative types \
                     for unwind and debug info come in stage 2",
                    site.kind
                ));
            }
        };

        let (Some(section), Some(target_section)) =
            (sections.get(site.section), sections.get(target.section))
        else {
            return Err(relocate_error!(
                "a relocation names section {} or {}, which the image does not have",
                site.section,
                target.section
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
        let target_rva = target_section.rva as i64 + target.offset as i64;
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
    let (Some(section), Some(target_section)) =
        (sections.get(site.section), sections.get(target.section))
    else {
        return Err(relocate_error!(
            "a relocation names section {} or {}, which the image does not have",
            site.section,
            target.section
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
    let value = target_section.rva.wrapping_add(target.offset).wrapping_add(addend);
    sections[site.section].contents[from..from + size_of::<u32>()]
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(bytes: Vec<u8>) -> OutputSection {
        OutputSection {
            name: b".text".to_vec(),
            characteristics: IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ,
            contents: bytes,
            rva: 0x1000,
            file_offset: 0x200,
        }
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
        apply(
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
        apply(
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
    fn addr32nb_holds_the_targets_rva() {
        // A pointer field that names something elsewhere in the image: the
        // field gets the target's RVA, plus whatever the assembler left in
        // it as an addend.
        let mut sections = vec![
            code(vec![0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3]),
            OutputSection {
                name: b".rdata".to_vec(),
                characteristics: IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ,
                contents: vec![0x00, 0x00, 0x00, 0x00],
                rva: 0x2000,
                file_offset: 0x400,
            },
        ];
        sections[0].rva = 0x1000;
        let sites = vec![(
            Site { section: 1, offset: 0, kind: IMAGE_REL_AMD64_ADDR32NB },
            Target { section: 0, offset: 1 },
        )];
        apply(&mut sections, &sites).unwrap();
        assert_eq!(sections[1].contents, 0x1001u32.to_le_bytes());

        // The field's own contents are the addend, so a non-zero start adds.
        sections[1].contents.copy_from_slice(&4u32.to_le_bytes());
        apply(&mut sections, &sites).unwrap();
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
        apply(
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
        apply(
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
        apply(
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
        let mut sections = vec![code(vec![0x00, 0x00, 0x00, 0x00, 0x00])];
        let err = apply(
            &mut sections,
            &[(
                Site { section: 0, offset: 1, kind: IMAGE_REL_AMD64_SECREL },
                Target { section: 0, offset: 0 },
            )],
        )
        .expect_err("a section-relative relocation was applied");
        assert!(err.to_string().contains("not applied yet"), "{err}");

        // A field that runs off the end of its section is a bad object, not
        // a wild write.
        let mut sections = vec![code(vec![0xe9, 0x00, 0x00])];
        let err = apply(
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
        let err = apply(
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
