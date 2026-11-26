//! COMDAT groups: the part of a COFF object that says "this section is one
//! copy of a set, and here is how the copies are chosen".
//!
//! An object file marks such a section with `IMAGE_SCN_LNK_COMDAT` in its
//! section header and puts the rest in the auxiliary record of the static
//! symbol that names the section. The field at offset 12 is the section
//! number, except in an associative section, where it is the number of the
//! section the group's head is in; the field at offset 16 is the selection
//! kind, and zero when the bit was set without a group being described.
//!
//! The selection numbers are one above the format's table: what the table
//! calls `IMAGE_COMDAT_SELECT_ANY` (1) is written as 2, and `ASSOCIATIVE` (4)
//! as 5. That is what the objects assembled for these tests carry, and what
//! `dumpbin /SYMBOLS` prints -- "selection 2 (pick any)", "selection 5 (pick
//! associative Section 0x5)".

use crate::coff::*;
use crate::reader;

/// How a section takes part in a COMDAT group.
#[derive(Debug)]
pub struct Comdat<'a> {
    /// The name the copies are chosen by: the symbol the group is built
    /// around. Two sections in different objects with the same key are
    /// copies of one thing, and one of them is enough.
    pub key: &'a [u8],
    /// What the object asks for, one of the `IMAGE_COMDAT_SELECT_*` numbers.
    pub selection: u16,
    /// An associative section names the section, in this same object, that
    /// its group's head is in: the two halves go together or not at all.
    pub parent: Option<usize>,
}

/// The group a section belongs to, or None when it is an ordinary section.
///
/// The depth limit stops an object that points an associative section at
/// itself, or at one that points back, from being followed forever.
pub fn of<'a>(object: &reader::Object<'a>, section: usize, depth: u8) -> Option<Comdat<'a>> {
    let sec = object.sections.get(section)?;
    if sec.record.characteristics.get() & IMAGE_SCN_LNK_COMDAT == 0 {
        return None;
    }
    // The numbers are in the auxiliary record of the symbol that defines the
    // section: the static one whose SectionNumber is the section itself.
    let def = object.symbols.iter().find(|s| {
        s.record.storage_class == IMAGE_SYM_CLASS_STATIC
            && s.record.section_number.get() as usize == section + 1
            && s.aux.len() >= 16
    })?;
    let selection = u16::from_le_bytes([def.aux[14], def.aux[15]]);
    if selection == 0 {
        return None;
    }
    let linked = u16::from_le_bytes([def.aux[12], def.aux[13]]) as usize;

    if selection == u16::from(IMAGE_COMDAT_SELECT_ASSOCIATIVE) {
        let parent = parent(linked, section)?;
        if depth == 0 {
            return None;
        }
        let head = of(object, parent, depth - 1)?;
        return Some(Comdat { key: head.key, selection, parent: Some(parent) });
    }

    // The head of a group is named by the symbol defined in it. A section
    // flagged as COMDAT with no such symbol -- a `SYMBOL_ONLY` group, which
    // carries a name and no bytes -- has nothing here to choose by.
    //
    let self_name = object.sections[section].name;
    // The record that describes the group is the section-definition symbol: it
    // is the one carrying the auxiliary record, and its own name is the
    // section's. The identity is a plain symbol record in that section whose
    // name says what the group is -- external for both toolchains when there is
    // one, and a static when `cl.exe` wrote the section as `.text$mn`.
    let named_here = |s: &reader::Symbol| {
        s.aux.is_empty()
            && s.record.section_number.get() as usize == section + 1
            && s.name != self_name
    };
    let key = object
        .symbols
        .iter()
        .find(|s| s.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL && named_here(s))
        .or_else(|| {
            object
                .symbols
                .iter()
                .find(|s| s.record.storage_class == IMAGE_SYM_CLASS_STATIC && named_here(s))
        })
        .map(|s| s.name)?;
    Some(Comdat { key, selection, parent: None })
}

/// The section an associative section belongs to, given the number the
/// object wrote for it. Zero or its own number means nothing was written:
/// an associative section with no head cannot be placed with one.
fn parent(linked: usize, section: usize) -> Option<usize> {
    match linked.checked_sub(1) {
        Some(p) if p != section => Some(p),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_group_named_by_a_static_symbol_that_is_not_the_section() {
        // `cl.exe` gives every function the same section name -- five sections
        // all called `.text$mn` in `libcmt.lib(exe_main.obj)` -- and keeps the
        // identity in a static symbol next to the section's own record. Such a
        // section is still a group, so an unreferenced copy of it can go; and a
        // COMDAT-flagged section with nothing but its own record stays an
        // ordinary section, which is what the second half of this test pins.
        let mut bytes = vec![0; 20 + 40];
        bytes[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bytes[2..4].copy_from_slice(&1u16.to_le_bytes());
        let table = bytes.len();
        bytes[8..12].copy_from_slice(&(table as u32).to_le_bytes());
        bytes[20..28].copy_from_slice(b".text$mn");
        // `movl $42, %eax; ret`
        bytes[20 + 16..20 + 20].copy_from_slice(&6u32.to_le_bytes());
        bytes[20 + 20..20 + 24].copy_from_slice(&60u32.to_le_bytes());
        bytes[20 + 36..20 + 40].copy_from_slice(&0x6030_1020u32.to_le_bytes());

        let mut records = vec![symbol(b".text$mn", 1, IMAGE_SYM_CLASS_STATIC, &[aux(1, 2)]), {
            let mut identity = b"?fn\0\0\0\0\0".to_vec();
            identity.extend_from_slice(&0u32.to_le_bytes());
            identity.extend_from_slice(&1i16.to_le_bytes());
            identity.extend_from_slice(&0u16.to_le_bytes());
            identity.push(IMAGE_SYM_CLASS_STATIC);
            identity.push(0);
            identity
        }];
        let count: usize = records.iter().map(|r| r.len()).sum();
        bytes[12..16].copy_from_slice(&((count / 18) as u32).to_le_bytes());
        for record in &records {
            bytes.extend_from_slice(record);
        }
        bytes.extend_from_slice(&4u32.to_le_bytes());

        let object = crate::reader::parse("msvc.obj", &bytes).expect("an msvc-shaped object");
        let group = of(&object, 0, 8).expect("a group described by a static symbol");
        assert_eq!(group.key, b"?fn");
        assert_eq!(group.parent, None);

        // Without that identity record, nothing names a group here: the section
        // stays an ordinary one, and a discard pass must leave it alone.
        records.pop();
        let mut bare = vec![0; 20 + 40];
        bare[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bare[2..4].copy_from_slice(&1u16.to_le_bytes());
        let table = bare.len();
        bare[8..12].copy_from_slice(&(table as u32).to_le_bytes());
        bare[20..28].copy_from_slice(b".text$mn");
        bare[36..40].copy_from_slice(&6u32.to_le_bytes());
        bare[40..44].copy_from_slice(&60u32.to_le_bytes());
        bare[56..60].copy_from_slice(&0x6030_1020u32.to_le_bytes());
        let only = symbol(b".text$mn", 1, IMAGE_SYM_CLASS_STATIC, &[aux(1, 2)]);
        bare[12..16].copy_from_slice(&((only.len() / 18) as u32).to_le_bytes());
        bare.extend_from_slice(&only);
        bare.extend_from_slice(&4u32.to_le_bytes());
        let object = crate::reader::parse("bare.obj", &bare).expect("an object with one record");
        assert!(of(&object, 0, 8).is_none(), "the section's own record names no group");
    }

    /// A one-symbol aux record: the first 18 bytes of the auxiliary data the
    /// section-definition symbol carries.
    fn aux(section: u16, selection: u16) -> [u8; 18] {
        let mut bytes = [0; 18];
        bytes[12..14].copy_from_slice(&section.to_le_bytes());
        bytes[14..16].copy_from_slice(&selection.to_le_bytes());
        bytes
    }

    fn symbol(name: &[u8; 8], section: i16, storage: u8, aux_records: &[[u8; 18]]) -> Vec<u8> {
        let mut out = name.to_vec();
        out.extend_from_slice(&0u32.to_le_bytes()); // Value
        out.extend_from_slice(&section.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // Type
        out.push(storage);
        out.push(aux_records.len() as u8);
        for a in aux_records {
            out.extend_from_slice(a);
        }
        out
    }

    /// An object with two sections: `.text$one` holding a function, and the
    /// `.xdata$one` that goes with it. The layout is what an assembler
    /// writes; the numbers are what this module reads.
    fn group_object(
        first_chars: u32,
        second_chars: u32,
        head_selection: u16,
        associative: (u16, u16),
    ) -> Vec<u8> {
        let mut bytes = vec![0; 20 + 40 * 2];
        bytes[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bytes[2..4].copy_from_slice(&2u16.to_le_bytes());
        let table = bytes.len();
        bytes[8..12].copy_from_slice(&(table as u32).to_le_bytes());

        for (i, (name, chars)) in
            [(".text", first_chars), (".xdata", second_chars)].into_iter().enumerate()
        {
            let at = 20 + i * 40;
            bytes[at..at + name.len()].copy_from_slice(name.as_bytes());
            bytes[at + 16..at + 20].copy_from_slice(&4u32.to_le_bytes());
            bytes[at + 20..at + 24].copy_from_slice(&60u32.to_le_bytes());
            bytes[at + 36..at + 40].copy_from_slice(&chars.to_le_bytes());
        }

        let records = [
            symbol(b".text\0\0\0", 1, IMAGE_SYM_CLASS_STATIC, &[aux(1, head_selection)]),
            symbol(b"key\0\0\0\0\0", 1, IMAGE_SYM_CLASS_EXTERNAL, &[]),
            symbol(b".xdata\0\0", 2, IMAGE_SYM_CLASS_STATIC, &[aux(associative.0, associative.1)]),
        ];
        let count: usize = records.iter().map(|r| r.len()).sum();
        bytes[12..16].copy_from_slice(&((count / 18) as u32).to_le_bytes());
        for record in records {
            bytes.extend_from_slice(&record);
        }
        // An object with a symbol table ends with one, even an empty one:
        // four bytes counting themselves.
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes
    }

    fn comdats(bytes: &[u8]) -> Vec<Option<Comdat<'_>>> {
        let object = reader::parse("group.obj", bytes).unwrap();
        (0..object.sections.len()).map(|i| of(&object, i, 4)).collect::<Vec<Option<Comdat>>>()
    }

    #[test]
    fn a_group_names_its_head_and_the_section_that_goes_with_it() {
        let bytes = group_object(
            IMAGE_SCN_CNT_CODE | IMAGE_SCN_LNK_COMDAT,
            IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_LNK_COMDAT,
            IMAGE_COMDAT_SELECT_ANY as u16,
            (1, IMAGE_COMDAT_SELECT_ASSOCIATIVE as u16),
        );
        let groups = comdats(&bytes);
        let head = groups[0].as_ref().expect("the code section is a group head");
        assert_eq!(head.key, b"key");
        assert_eq!(head.selection, IMAGE_COMDAT_SELECT_ANY as u16);
        assert_eq!(head.parent, None);

        let tail = groups[1].as_ref().expect("the unwind section is part of the group");
        assert_eq!(tail.parent, Some(0));
        assert_eq!(tail.key, head.key, "the associative half is chosen with its head");
    }

    #[test]
    fn an_ordinary_section_has_no_group() {
        let bytes = group_object(
            IMAGE_SCN_CNT_CODE,
            IMAGE_SCN_CNT_INITIALIZED_DATA,
            IMAGE_COMDAT_SELECT_ANY as u16,
            (1, IMAGE_COMDAT_SELECT_ASSOCIATIVE as u16),
        );
        let groups = comdats(&bytes);
        assert!(groups[0].is_none(), "a section without the COMDAT bit is not a group");
        assert!(groups[1].is_none());

        // The bit set but no selection written: nothing to choose by.
        let bytes = group_object(
            IMAGE_SCN_CNT_CODE | IMAGE_SCN_LNK_COMDAT,
            IMAGE_SCN_CNT_INITIALIZED_DATA,
            0,
            (1, 0),
        );
        assert!(comdats(&bytes)[0].is_none());
    }

    #[test]
    fn an_associative_section_naming_nothing_is_not_a_group() {
        // A selection of ASSOCIATIVE whose linked section is itself, or zero,
        // has no head to join: inventing a key would let it collide with an
        // unrelated group of the same name.
        let bytes = group_object(
            IMAGE_SCN_CNT_CODE | IMAGE_SCN_LNK_COMDAT,
            IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_LNK_COMDAT,
            IMAGE_COMDAT_SELECT_ANY as u16,
            (2, IMAGE_COMDAT_SELECT_ASSOCIATIVE as u16),
        );
        let groups = comdats(&bytes);
        assert!(groups[0].is_some());
        assert!(groups[1].is_none(), "an associative section with no head was still grouped");

        // A head that names no symbol in its section has no key either.
        let mut bytes = group_object(
            IMAGE_SCN_CNT_CODE | IMAGE_SCN_LNK_COMDAT,
            IMAGE_SCN_CNT_INITIALIZED_DATA,
            IMAGE_COMDAT_SELECT_ANY as u16,
            (1, IMAGE_COMDAT_SELECT_ASSOCIATIVE as u16),
        );
        let table = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        // The external symbol is the one that names the group; the record
        // before it carries an auxiliary record, so find it by its name.
        let at = bytes[table..]
            .windows(8)
            .position(|w| w == b"key\0\0\0\0\0")
            .expect("the symbol record")
            + table
            + 12;
        bytes[at..at + 2].copy_from_slice(&0i16.to_le_bytes());
        let groups = comdats(&bytes);
        assert!(groups[0].is_none(), "a group whose symbol left the section still had a key");
    }

    #[test]
    fn a_group_asking_to_join_itself_is_not_a_group() {
        // A head whose selection says ASSOCIATIVE and whose linked section is
        // itself would otherwise be walked around forever. It names no symbol
        // for the group either, so it is simply not a group.
        let bytes = group_object(
            IMAGE_SCN_CNT_CODE | IMAGE_SCN_LNK_COMDAT,
            IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_LNK_COMDAT,
            IMAGE_COMDAT_SELECT_ASSOCIATIVE as u16,
            (1, IMAGE_COMDAT_SELECT_ASSOCIATIVE as u16),
        );
        let groups = comdats(&bytes);
        assert!(groups[0].is_none(), "a section associative to itself was grouped");
    }
}
