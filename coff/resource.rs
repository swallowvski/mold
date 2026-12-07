use std::collections::BTreeMap;

const NULL_PREFIX: [u8; 16] = [0, 0, 0, 0, 32, 0, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0];
const HIGH_BIT: u32 = 1 << 31;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum ResourceId {
    Name(Vec<u16>),
    Id(u32),
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResourceEntry {
    pub res_type: ResourceId,
    pub name: ResourceId,
    pub language: u32,
    pub data: Vec<u8>,
}

pub fn is_res_file(bytes: &[u8]) -> bool {
    bytes.len() >= 32 && bytes.starts_with(&NULL_PREFIX)
}

fn read_u16(input: &mut &[u8]) -> Option<u16> {
    let (word, rest) = input.split_first_chunk()?;
    *input = rest;
    Some(u16::from_le_bytes(*word))
}

fn read_id(input: &mut &[u8]) -> Option<ResourceId> {
    let first = read_u16(input)?;
    if first == 0xffff {
        let id = read_u16(input)?;
        return Some(ResourceId::Id(id.into()));
    }
    let mut name = Vec::new();
    let mut unit = first;
    while unit != 0 {
        name.push(unit);
        unit = read_u16(input)?;
    }
    Some(ResourceId::Name(name))
}

pub fn parse_res(path: &str, mut bytes: &[u8]) -> Result<Vec<ResourceEntry>, String> {
    if !is_res_file(bytes) {
        return Err(format!("{path}: missing the .res null resource header"));
    }

    let mut entries = Vec::new();
    let mut pos = 0;
    while !bytes.is_empty() {
        let error = |detail| format!("{path}: .res record at {pos:#x}: {detail}");
        let sizes = bytes.first_chunk::<8>().ok_or_else(|| error("truncated size fields"))?;
        let data_size = u32::from_le_bytes(sizes[..4].try_into().unwrap()) as usize;
        let header_size = u32::from_le_bytes(sizes[4..].try_into().unwrap()) as usize;
        if header_size < 32 {
            return Err(error("header is smaller than 32 bytes"));
        }
        let (header, body) =
            bytes.split_at_checked(header_size).ok_or_else(|| error("truncated header"))?;
        let data = body.get(..data_size).ok_or_else(|| error("truncated resource data"))?;

        let mut ids = &header[8..];
        let res_type = read_id(&mut ids).ok_or_else(|| error("incomplete resource type"))?;
        let name = read_id(&mut ids).ok_or_else(|| error("incomplete resource name"))?;
        let tail_at = (header_size - ids.len()).next_multiple_of(4);
        let tail = header
            .get(tail_at..)
            .and_then(<[u8]>::first_chunk::<16>)
            .ok_or_else(|| error("truncated fixed header fields"))?;
        let language = u16::from_le_bytes([tail[6], tail[7]]).into();

        // Only the leading null record is a format marker.
        if pos != 0 {
            entries.push(ResourceEntry { res_type, name, language, data: data.to_vec() });
        }

        let record_size = header_size + data_size;
        let next = record_size
            .checked_next_multiple_of(4)
            .ok_or_else(|| error("record size overflows"))?;
        bytes = bytes.get(next..).ok_or_else(|| error("truncated resource padding"))?;
        pos += next;
    }
    Ok(entries)
}

pub struct BuiltResources {
    pub bytes: Vec<u8>,
    /// The byte offset of each data entry and its payload offset within the tree.
    pub data_rva_offsets: Vec<(usize, u32)>,
}

// Uppercase the UTF-16 string for case-insensitive ordering. Keep unpaired
// surrogates as code units so even these names have a stable ordering.
fn sort_key(id: &ResourceId) -> ResourceId {
    let ResourceId::Name(name) = id else { return id.clone() };
    let mut upper = Vec::with_capacity(name.len());
    for decoded in char::decode_utf16(name.iter().copied()) {
        match decoded {
            Ok(c) => {
                for c in c.to_uppercase() {
                    upper.extend_from_slice(c.encode_utf16(&mut [0; 2]));
                }
            }
            Err(err) => upper.push(err.unpaired_surrogate()),
        }
    }
    ResourceId::Name(upper)
}

fn tree_offset(offset: usize) -> Result<u32, &'static str> {
    if offset >= HIGH_BIT as usize {
        return Err("resource tree offsets exceed 31 bits");
    }
    Ok(offset as u32)
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

// Reserve a directory and leave its children and name strings to be filled in
// once their offsets are known. PE counts named and numeric entries separately.
fn directory(bytes: &mut Vec<u8>, named: usize, ids: usize) -> Result<usize, &'static str> {
    let named = u16::try_from(named).map_err(|_| "too many named resource directory entries")?;
    let ids = u16::try_from(ids).map_err(|_| "too many numeric resource directory entries")?;
    let at = bytes.len();
    bytes.resize(at + 16 + 8 * (usize::from(named) + usize::from(ids)), 0);
    bytes[at + 12..at + 14].copy_from_slice(&named.to_le_bytes());
    bytes[at + 14..at + 16].copy_from_slice(&ids.to_le_bytes());
    Ok(at + 16)
}

fn named_directory<'a, T>(
    bytes: &mut Vec<u8>,
    entries: BTreeMap<&'a ResourceId, T>,
    strings: &mut Vec<(usize, &'a [u16])>,
) -> Result<Vec<(usize, T)>, &'static str> {
    let mut entries: Vec<_> = entries.into_iter().collect();
    entries.sort_by_cached_key(|(id, _)| sort_key(id));
    let named = entries.iter().take_while(|(id, _)| matches!(id, ResourceId::Name(_))).count();
    let start = directory(bytes, named, entries.len() - named)?;
    let mut children = Vec::with_capacity(entries.len());
    for (index, (id, child)) in entries.into_iter().enumerate() {
        let at = start + 8 * index;
        match id {
            ResourceId::Id(id) => {
                let id = u16::try_from(*id).map_err(|_| "resource ID exceeds 16 bits")?;
                put_u32(bytes, at, id.into());
            }
            ResourceId::Name(name) => strings.push((at, name.as_slice())),
        }
        children.push((at + 4, child));
    }
    Ok(children)
}

/// Builds a PE resource tree from entries that fit the PE resource format.
pub fn build_rsrc(entries: &[ResourceEntry]) -> BuiltResources {
    try_build_rsrc(entries).expect("resources must fit the PE resource format")
}

/// The checked form for resource entries supplied as linker inputs.
pub fn try_build_rsrc(entries: &[ResourceEntry]) -> Result<BuiltResources, &'static str> {
    let mut types = BTreeMap::new();
    for entry in entries {
        types
            .entry(&entry.res_type)
            .or_insert_with(BTreeMap::new)
            .entry(&entry.name)
            .or_insert_with(BTreeMap::new)
            .insert(entry.language, entry.data.as_slice());
    }

    let mut bytes = Vec::new();
    let mut strings = Vec::new();
    let mut leaves = Vec::new();
    for (type_child, names) in named_directory(&mut bytes, types, &mut strings)? {
        let offset = tree_offset(bytes.len())?;
        put_u32(&mut bytes, type_child, HIGH_BIT | offset);
        for (name_child, languages) in named_directory(&mut bytes, names, &mut strings)? {
            let offset = tree_offset(bytes.len())?;
            put_u32(&mut bytes, name_child, HIGH_BIT | offset);
            let start = directory(&mut bytes, 0, languages.len())?;
            for (index, (language, data)) in languages.into_iter().enumerate() {
                let at = start + 8 * index;
                let language =
                    u16::try_from(language).map_err(|_| "language ID exceeds 16 bits")?;
                put_u32(&mut bytes, at, language.into());
                leaves.push((at + 4, data));
            }
        }
    }

    let mut data_entries = Vec::with_capacity(leaves.len());
    for (child, data) in leaves {
        let at = bytes.len();
        let offset = tree_offset(at)?;
        put_u32(&mut bytes, child, offset);
        bytes.resize(at + 16, 0);
        let size = u32::try_from(data.len()).map_err(|_| "resource data size exceeds 32 bits")?;
        put_u32(&mut bytes, at + 4, size);
        data_entries.push((at, data));
    }
    for (child, name) in strings {
        let offset = tree_offset(bytes.len())?;
        put_u32(&mut bytes, child, HIGH_BIT | offset);
        let length =
            u16::try_from(name.len()).map_err(|_| "resource name exceeds 65535 UTF-16 units")?;
        bytes.extend_from_slice(&length.to_le_bytes());
        for unit in name {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }

    let mut data_rva_offsets = Vec::with_capacity(data_entries.len());
    for (at, data) in data_entries {
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        let offset =
            u32::try_from(bytes.len()).map_err(|_| "resource data offset exceeds 32 bits")?;
        data_rva_offsets.push((at, offset));
        bytes.extend_from_slice(data);
    }
    u32::try_from(bytes.len()).map_err(|_| "resource section size exceeds 32 bits")?;
    Ok(BuiltResources { bytes, data_rva_offsets })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(res: &mut Vec<u8>, ids: &[u16], language: u16, data: &[u8]) {
        let start = res.len();
        res.extend_from_slice(&(data.len() as u32).to_le_bytes());
        res.extend_from_slice(&[0; 4]);
        for id in ids {
            res.extend_from_slice(&id.to_le_bytes());
        }
        res.resize(res.len().next_multiple_of(4), 0);
        res.extend_from_slice(&[0; 6]);
        res.extend_from_slice(&language.to_le_bytes());
        res.extend_from_slice(&[0; 8]);
        let size = (res.len() - start) as u32;
        put_u32(res, start + 4, size);
        res.extend_from_slice(data);
        res.resize(res.len().next_multiple_of(4), 0);
    }

    fn name(text: &str) -> ResourceId {
        ResourceId::Name(text.encode_utf16().collect())
    }

    #[test]
    fn parses_ordinals_and_utf16_names_with_record_padding() {
        let mut res = Vec::new();
        record(&mut res, &[0xffff, 0, 0xffff, 0], 0, &[]);
        record(&mut res, &[0xffff, 16, 0xffff, 1], 1033, b"abc");
        let names: Vec<_> = "T\0雪x\0".encode_utf16().collect();
        record(&mut res, &names, 1041, b"d");

        assert!(is_res_file(&res));
        assert_eq!(
            parse_res("input.res", &res).unwrap(),
            [
                ResourceEntry {
                    res_type: ResourceId::Id(16),
                    name: ResourceId::Id(1),
                    language: 1033,
                    data: b"abc".to_vec(),
                },
                ResourceEntry {
                    res_type: name("T"),
                    name: name("雪x"),
                    language: 1041,
                    data: b"d".to_vec(),
                },
            ]
        );

        for (length, diagnosis) in [
            (31, "null resource"),
            (38, "size fields"),
            (48, "header"),
            (66, "resource data"),
            (67, "resource padding"),
        ] {
            let err = parse_res("input.res", &res[..length]).unwrap_err();
            assert!(err.contains("input.res") && err.contains(diagnosis), "{err}");
        }
    }

    fn get_u32(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    fn get_string(bytes: &[u8], field: usize) -> String {
        let encoded = get_u32(bytes, field);
        assert_ne!(encoded & HIGH_BIT, 0);
        let start = (encoded & !HIGH_BIT) as usize;
        let len = u16::from_le_bytes(bytes[start..start + 2].try_into().unwrap()) as usize;
        let units: Vec<_> = bytes[start + 2..start + 2 + len * 2]
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes)
            .collect();
        String::from_utf16(&units).unwrap()
    }

    #[test]
    fn emits_sorted_directories_and_keeps_the_last_duplicate() {
        use ResourceId::Id;
        let entry = |res_type, name, language, data: &[u8]| ResourceEntry {
            res_type,
            name,
            language,
            data: data.to_vec(),
        };
        let built = build_rsrc(&[
            entry(Id(24), Id(1), 1033, b"english"),
            entry(name("Zoo"), Id(1), 0, b"zoo"),
            entry(name("apple"), Id(1), 0, b"apple"),
            entry(Id(24), name("custom"), 0, b"custom"),
            entry(Id(24), Id(1), 0, b"old"),
            entry(Id(24), Id(1), 0, b"new"),
        ]);
        let bytes = &built.bytes;
        assert_eq!(&bytes[12..16], &[2, 0, 1, 0]);
        assert_eq!(get_string(bytes, 16), "apple");
        assert_eq!(get_string(bytes, 24), "Zoo");
        assert_eq!(get_u32(bytes, 32), 24);
        let names = (get_u32(bytes, 36) & !HIGH_BIT) as usize;
        assert_eq!(&bytes[names + 12..names + 16], &[1, 0, 1, 0]);
        assert_eq!(get_string(bytes, names + 16), "custom");
        assert_eq!(get_u32(bytes, names + 24), 1);
        let langs = (get_u32(bytes, names + 28) & !HIGH_BIT) as usize;
        assert_eq!(get_u32(bytes, langs + 16), 0);
        assert_eq!(get_u32(bytes, langs + 24), 1033);
        let leaves: Vec<_> = built
            .data_rva_offsets
            .iter()
            .map(|&(entry, at)| {
                let at = at as usize;
                let size = get_u32(bytes, entry + 4) as usize;
                assert_eq!(at % 4, 0);
                &bytes[at..at + size]
            })
            .collect();
        assert_eq!(leaves, [b"apple".as_slice(), b"zoo", b"custom", b"new", b"english"]);
    }
}
