//! COMDAT groups: the part of a COFF object that says "this section is one
//! copy of a set, and here is how the copies are chosen".
//!
//! An object file marks such a section with `IMAGE_SCN_LNK_COMDAT` in its
//! section header and puts the rest in the auxiliary record of the static
//! symbol that names the section. Bytes 12..14 hold the low 16 bits of the
//! associated section number (and for COFF BigObj, bytes 16..18 hold the high
//! 16 bits); byte 14 holds the selection kind, and zero when the bit was set
//! without a group being described.
//!
//! The selection numbers are one above the format's table: what the table
//! calls `IMAGE_COMDAT_SELECT_ANY` (1) is written as 2, and `ASSOCIATIVE` (4)
//! as 5. That is what the objects assembled for these tests carry, and what
//! `dumpbin /SYMBOLS` prints -- "selection 2 (pick any)", "selection 5 (pick
//! associative Section 0x5)".

use crate::coff::*;
use crate::reader;

/// How a section takes part in a COMDAT group.
#[derive(Clone, Debug)]
pub struct Comdat<'a> {
    /// The name the copies are chosen by: the symbol the group is built
    /// around. External leaders identify copies across objects; static
    /// leaders identify sections only within their own object.
    pub key: &'a [u8],
    /// Only external leaders identify copies across object files.
    pub is_external: bool,
    /// What the object asks for, one of the `IMAGE_COMDAT_SELECT_*` numbers.
    pub selection: u16,
    /// An associative section names the section, in this same object, that
    /// its group's head is in: the two halves go together or not at all.
    pub parent: Option<usize>,
    /// Value of the first record of the head key in this section, regardless
    /// of storage class or auxiliary records. Zero for associative sections.
    pub value: u32,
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
    let selection = u16::from(def.aux[14]);
    if selection == 0 {
        return None;
    }
    let linked_lo = u16::from_le_bytes([def.aux[12], def.aux[13]]);
    let linked_hi = if object.is_bigobj && def.aux.len() >= 18 {
        u16::from_le_bytes([def.aux[16], def.aux[17]])
    } else {
        0
    };
    let linked = ((u32::from(linked_hi) << 16) | u32::from(linked_lo)) as usize;

    if selection == u16::from(IMAGE_COMDAT_SELECT_ASSOCIATIVE) {
        let parent = parent(linked, section)?;
        if depth == 0 {
            return None;
        }
        let head = of(object, parent, depth - 1)?;
        return Some(Comdat {
            key: head.key,
            is_external: head.is_external,
            selection,
            parent: Some(parent),
            value: 0,
        });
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
    let leader = object
        .symbols
        .iter()
        .find(|s| s.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL && named_here(s))
        .or_else(|| {
            object
                .symbols
                .iter()
                .find(|s| s.record.storage_class == IMAGE_SYM_CLASS_STATIC && named_here(s))
        })?;
    let key = leader.name;
    let is_external = leader.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL;
    let value = object
        .symbols
        .iter()
        .find(|s| s.name == key && s.record.section_number.get() as usize == section + 1)?
        .record
        .value
        .get();
    Some(Comdat { key, is_external, selection, parent: None, value })
}

/// Index all groups with one symbol pass, preserving `of`'s depth budget.
pub fn all<'a>(object: &reader::Object<'a>, depth: u8) -> Vec<Option<Comdat<'a>>> {
    let count = object.sections.len();
    let mut defs = vec![None; count];
    let mut first_ext = vec![None; count];
    let mut first_static = vec![None; count];
    // Key selection prefers externals, but the value comes from the first
    // record of that name, including an earlier static or auxiliary record.
    // Since a leader key always differs from `sec.name`, recording the first
    // non-section symbol per COMDAT section answers >99.9% of value lookups in
    // O(1) with zero hashing; only subsequent distinct names spill to
    // `extra_values`.
    let mut first_other: Vec<Option<(&'a [u8], u32)>> = vec![None; count];
    let mut extra_values: crate::hash::FastMap<(usize, &'a [u8]), u32> =
        crate::hash::FastMap::default();
    for symbol in &object.symbols {
        let number = symbol.record.section_number.get();
        if number <= 0 {
            continue;
        }
        let si = number as usize - 1;
        let Some(sec) = object.sections.get(si) else { continue };
        if sec.record.characteristics.get() & IMAGE_SCN_LNK_COMDAT == 0 {
            continue;
        }
        if symbol.name != sec.name {
            match first_other[si] {
                None => first_other[si] = Some((symbol.name, symbol.record.value.get())),
                Some((first_name, _)) if first_name == symbol.name => {}
                Some(_) => {
                    extra_values
                        .entry((si, symbol.name))
                        .or_insert_with(|| symbol.record.value.get());
                }
            }
        }
        if symbol.record.storage_class == IMAGE_SYM_CLASS_STATIC && symbol.aux.len() >= 16 {
            let linked_lo = u16::from_le_bytes([symbol.aux[12], symbol.aux[13]]);
            let linked_hi = if object.is_bigobj && symbol.aux.len() >= 18 {
                u16::from_le_bytes([symbol.aux[16], symbol.aux[17]])
            } else {
                0
            };
            defs[si].get_or_insert((
                u16::from(symbol.aux[14]),
                ((u32::from(linked_hi) << 16) | u32::from(linked_lo)) as usize,
            ));
        }
        if symbol.aux.is_empty() && symbol.name != sec.name {
            match symbol.record.storage_class {
                IMAGE_SYM_CLASS_EXTERNAL => {
                    first_ext[si].get_or_insert(symbol.name);
                }
                IMAGE_SYM_CLASS_STATIC => {
                    first_static[si].get_or_insert(symbol.name);
                }
                _ => {}
            }
        }
    }
    let resolve = |si: usize| {
        let (selection, linked) = defs[si]?;
        if selection == 0 {
            return None;
        }
        let associative = selection == u16::from(IMAGE_COMDAT_SELECT_ASSOCIATIVE);
        let immediate_parent = if associative { Some(parent(linked, si)?) } else { None };
        let mut cur = si;
        let mut remaining = depth;
        loop {
            let (kind, linked) = *defs.get(cur)?.as_ref()?;
            if kind == 0 {
                return None;
            }
            if kind != u16::from(IMAGE_COMDAT_SELECT_ASSOCIATIVE) {
                let (key, is_external) = if let Some(ext) = first_ext[cur] {
                    (ext, true)
                } else {
                    (first_static[cur]?, false)
                };
                let value = if associative {
                    0
                } else if let Some((first_name, first_val)) = first_other[si]
                    && first_name == key
                {
                    first_val
                } else {
                    extra_values[&(si, key)]
                };
                return Some(Comdat {
                    key,
                    is_external,
                    selection,
                    parent: immediate_parent,
                    value,
                });
            }
            let next = parent(linked, cur)?;
            if remaining == 0 {
                return None;
            }
            remaining -= 1;
            cur = next;
        }
    };
    (0..count).map(resolve).collect()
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

    fn indexed_object(sections: &[(bool, u16, u16)], extra: Vec<Vec<u8>>) -> Vec<u8> {
        let mut bytes = vec![0; 20 + 40 * sections.len()];
        bytes[0..2].copy_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bytes[2..4].copy_from_slice(&(sections.len() as u16).to_le_bytes());
        let table = bytes.len();
        bytes[8..12].copy_from_slice(&(table as u32).to_le_bytes());
        for (si, &(comdat, selection, linked)) in sections.iter().enumerate() {
            let at = 20 + si * 40;
            bytes[at..at + 8].copy_from_slice(b".text\0\0\0");
            let chars = if comdat { IMAGE_SCN_LNK_COMDAT } else { 0 };
            bytes[at + 36..at + 40].copy_from_slice(&chars.to_le_bytes());
            bytes.extend_from_slice(&symbol(
                b".text\0\0\0",
                si as i16 + 1,
                IMAGE_SYM_CLASS_STATIC,
                &[aux(linked, selection)],
            ));
        }
        for record in extra {
            bytes.extend_from_slice(&record);
        }
        let count = (bytes.len() - table) / 18;
        bytes[12..16].copy_from_slice(&(count as u32).to_le_bytes());
        bytes.extend_from_slice(&4u32.to_le_bytes());
        bytes
    }

    fn valued_symbol(name: &[u8; 8], section: i16, class: u8, value: u32) -> Vec<u8> {
        let mut record = symbol(name, section, class, &[]);
        record[8..12].copy_from_slice(&value.to_le_bytes());
        record
    }

    fn assert_index_matches(object: &reader::Object<'_>, depth: u8) {
        let indexed = all(object, depth);
        for (si, actual) in indexed.iter().enumerate() {
            let expected = of(object, si, depth);
            let fields =
                |g: &Comdat<'_>| (g.key.to_vec(), g.is_external, g.selection, g.parent, g.value);
            assert_eq!(
                actual.as_ref().map(fields),
                expected.as_ref().map(fields),
                "section {si}, depth {depth}"
            );
        }
    }

    #[test]
    fn indexed_metadata_preserves_first_definition_key_and_value() {
        let bytes = indexed_object(
            &[(false, 2, 1), (true, 2, 2), (true, 2, 3), (true, 2, 4), (true, 0, 5)],
            vec![
                valued_symbol(b"ignored\0", 0, IMAGE_SYM_CLASS_EXTERNAL, 99),
                valued_symbol(b"ignored\0", -1, IMAGE_SYM_CLASS_EXTERNAL, 99),
                valued_symbol(b".text\0\0\0", 2, IMAGE_SYM_CLASS_EXTERNAL, 99),
                valued_symbol(b"static\0\0", 2, IMAGE_SYM_CLASS_STATIC, 3),
                valued_symbol(b"key\0\0\0\0\0", 2, IMAGE_SYM_CLASS_STATIC, 7),
                valued_symbol(b"key\0\0\0\0\0", 2, IMAGE_SYM_CLASS_EXTERNAL, 11),
                valued_symbol(b"later\0\0\0", 2, IMAGE_SYM_CLASS_EXTERNAL, 13),
                // A later section definition must not override the first.
                symbol(b".text\0\0\0", 2, IMAGE_SYM_CLASS_STATIC, &[aux(2, 0)]),
                valued_symbol(b"local\0\0\0", 3, IMAGE_SYM_CLASS_STATIC, 17),
                valued_symbol(b"later\0\0\0", 3, IMAGE_SYM_CLASS_STATIC, 19),
                valued_symbol(b"zero\0\0\0\0", 5, IMAGE_SYM_CLASS_EXTERNAL, 23),
            ],
        );
        let object = reader::parse("indexed.obj", &bytes).unwrap();
        assert_index_matches(&object, 8);
        let groups = all(&object, 8);
        assert!(groups[0].is_none());
        let external = groups[1].as_ref().unwrap();
        assert_eq!((external.key, external.value), (b"key".as_slice(), 7));
        let local = groups[2].as_ref().unwrap();
        assert_eq!((local.key, local.value), (b"local".as_slice(), 17));
        assert!(groups[3].is_none(), "SYMBOL_ONLY has no key");
        assert!(groups[4].is_none(), "selection zero is not a group");
    }

    #[test]
    fn leader_visibility_is_inherited_by_associative_sections() {
        for (storage, external) in
            [(IMAGE_SYM_CLASS_EXTERNAL, true), (IMAGE_SYM_CLASS_STATIC, false)]
        {
            let bytes = indexed_object(
                &[(true, 1, 1), (true, IMAGE_COMDAT_SELECT_ASSOCIATIVE.into(), 1)],
                vec![valued_symbol(b"local\0\0\0", 1, storage, 0)],
            );
            let object = reader::parse("visibility.obj", &bytes).unwrap();
            assert_index_matches(&object, 8);
            for group in all(&object, 8) {
                assert_eq!(group.unwrap().is_external, external);
            }
        }
    }

    #[test]
    fn indexed_associations_preserve_parents_cycles_and_depth_limits() {
        let assoc = u16::from(IMAGE_COMDAT_SELECT_ASSOCIATIVE);
        let mut sections = vec![(true, 2, 1)];
        // Nine hops: the last section fails at depth eight, but its predecessor succeeds.
        sections.extend((1..=9).map(|si| (true, assoc, si)));
        sections.extend([
            (true, assoc, 11), // self-cycle
            (true, assoc, 13), // two-section cycle
            (true, assoc, 12),
            (true, assoc, 0),  // no parent
            (true, assoc, 99), // out-of-range parent
            (false, 2, 16),
            (true, assoc, 16), // ordinary parent
        ]);
        let bytes = indexed_object(
            &sections,
            vec![valued_symbol(b"key\0\0\0\0\0", 1, IMAGE_SYM_CLASS_EXTERNAL, 29)],
        );
        let object = reader::parse("chains.obj", &bytes).unwrap();
        for depth in 0..=10 {
            assert_index_matches(&object, depth);
        }
        let groups = all(&object, 8);
        assert_eq!(groups[1].as_ref().unwrap().parent, Some(0));
        assert_eq!(groups[8].as_ref().unwrap().parent, Some(7));
        assert_eq!(groups[8].as_ref().unwrap().value, 0);
        assert!(groups[9..].iter().all(Option::is_none));
    }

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

    #[test]
    fn standard_coff_aux_pad2_is_not_read_as_high_section_number() {
        let mut bytes = group_object(
            IMAGE_SCN_CNT_CODE | IMAGE_SCN_LNK_COMDAT,
            IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_LNK_COMDAT,
            IMAGE_COMDAT_SELECT_ANY as u16,
            (1, IMAGE_COMDAT_SELECT_ASSOCIATIVE as u16),
        );
        // Set Pad2 (bytes 16..18) of the associative section's 18-byte aux record
        // to non-zero junk; standard COFF must ignore it rather than combining it
        // as a BigObj HighNumber.
        let symtab = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
        // Records: 0=.text, 1=aux(.text), 2=key, 3=.xdata, 4=aux(.xdata)
        let aux_off = symtab + 4 * 18;
        bytes[aux_off + 16..aux_off + 18].copy_from_slice(&0x1234u16.to_le_bytes());

        let obj = reader::parse("pad2.obj", &bytes).unwrap();
        assert!(!obj.is_bigobj);
        let groups = all(&obj, 8);
        let tail = groups[1].as_ref().expect("associative section must still link to head 0");
        assert_eq!(tail.parent, Some(0));
        assert_eq!(tail.key, b"key");
    }

    #[test]
    fn bigobj_associative_comdat_uses_high_section_number() {
        // Synthesize a minimal COFF BigObj with 65,537 sections where section
        // 65,537 (1-based) is associative to head section 65,536 (0x10000:
        // low=0, high=1).
        let num_sections = 65_537u32;
        let shdr_off = 56usize;
        let sym_off = shdr_off + num_sections as usize * 40;
        let num_syms = 5u32; // head sec + aux + key + assoc sec + aux
        let mut buf = Vec::with_capacity(sym_off + num_syms as usize * 20 + 4);

        buf.extend_from_slice(&0u16.to_le_bytes());
        buf.extend_from_slice(&0xffffu16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        buf.extend_from_slice(&0u32.to_le_bytes());
        buf.extend_from_slice(&BIGOBJ_MAGIC);
        buf.extend_from_slice(&[0u8; 16]); // size_of_data, flags, metadata_size, metadata_offset
        buf.extend_from_slice(&num_sections.to_le_bytes());
        buf.extend_from_slice(&(sym_off as u32).to_le_bytes());
        buf.extend_from_slice(&num_syms.to_le_bytes());

        // 65,535 empty dummy sections + section 65,536 (.text COMDAT) + section 65,537 (.xdata COMDAT)
        buf.resize(shdr_off + 65_535 * 40, 0);
        for (name, chars) in [
            (b".text\0\0\0", IMAGE_SCN_CNT_CODE | IMAGE_SCN_LNK_COMDAT),
            (b".xdata\0\0", IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_LNK_COMDAT),
        ] {
            let mut sh = [0u8; 40];
            sh[0..8].copy_from_slice(name);
            sh[36..40].copy_from_slice(&chars.to_le_bytes());
            buf.extend_from_slice(&sh);
        }

        let mk_big_sym = |name: &[u8; 8], sec: i32, class: u8, aux_cnt: u8| {
            let mut r = [0u8; 20];
            r[0..8].copy_from_slice(name);
            r[12..16].copy_from_slice(&sec.to_le_bytes());
            r[18] = class;
            r[19] = aux_cnt;
            r
        };
        let mk_big_aux = |linked_sec: u32, selection: u8| {
            let mut a = [0u8; 20];
            a[12..14].copy_from_slice(&(linked_sec as u16).to_le_bytes());
            a[14] = selection;
            a[16..18].copy_from_slice(&((linked_sec >> 16) as u16).to_le_bytes());
            a
        };

        buf.extend_from_slice(&mk_big_sym(b".text\0\0\0", 65_536, IMAGE_SYM_CLASS_STATIC, 1));
        buf.extend_from_slice(&mk_big_aux(0, IMAGE_COMDAT_SELECT_ANY));
        buf.extend_from_slice(&mk_big_sym(b"bigkey\0\0", 65_536, IMAGE_SYM_CLASS_EXTERNAL, 0));
        buf.extend_from_slice(&mk_big_sym(b".xdata\0\0", 65_537, IMAGE_SYM_CLASS_STATIC, 1));
        buf.extend_from_slice(&mk_big_aux(65_536, IMAGE_COMDAT_SELECT_ASSOCIATIVE));
        buf.extend_from_slice(&4u32.to_le_bytes());

        let obj = reader::parse("bigassoc.obj", &buf).unwrap();
        assert!(obj.is_bigobj);
        let groups = all(&obj, 8);
        let head = groups[65_535].as_ref().expect("head COMDAT at section 65536");
        assert_eq!(head.key, b"bigkey");
        assert_eq!(head.parent, None);
        let assoc = groups[65_536].as_ref().expect("associative COMDAT at section 65537");
        assert_eq!(assoc.parent, Some(65_535));
        assert_eq!(assoc.key, b"bigkey");
    }
}
