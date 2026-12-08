//! The `!<arch>` container a `.lib` file is built from.
//!
//! `common::archive_file` reads the same container for the ELF backends and
//! knows GNU's and BSD's member-name spellings. MSVC's flavour differs in
//! the details of those fields: a member name carries a trailing `/`, a long
//! name is `/` plus an offset into the `//` member and ends with `/` or NUL
//! depending on which tool wrote the archive, and the index members are not
//! GNU's layout -- `llvm-ar` writes both the GNU index and MSVC's, MSVC's
//! `lib.exe` writes only its own. This module reads the container and says
//! which members are COFF objects, leaving the member's contents to
//! [`crate::reader`], the same code path a `.obj` on the command line takes.
//!
//! The symbol index members are not read here. Whether a member is needed
//! is answered by that member's own symbol table, which every archiver
//! writes and which cannot disagree with the member it describes. The index
//! is a lookup speed-up for a later stage, once measured, not a source of
//! truth.

use std::fmt;

use mold_common::record::record_from_bytes;

use crate::coff::{FileHeader, IMAGE_FILE_LIBRARY};

const MAGIC: &[u8] = b"!<arch>\n";
const THIN_MAGIC: &[u8] = b"!<thin>\n";

/// One archive member header: 16 bytes of name, 16 of date, 6 of user id,
/// 6 of group id, 8 of mode, 10 of size, then a two-byte terminator.
const HEADER_SIZE: usize = 60;

/// True when `bytes` begins like an archive, which is how the caller decides
/// to read it as one rather than as an object.
pub fn is_archive(bytes: &[u8]) -> bool {
    bytes.starts_with(MAGIC) || bytes.starts_with(THIN_MAGIC)
}

/// An archive that cannot be walked. The offset is named so the reader of
/// the message can find the member header that asked for bytes the file
/// does not have.
#[derive(Debug)]
pub enum ArchiveError {
    Truncated { name: String, offset: usize },
    MalformedHeader { name: String, offset: usize },
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArchiveError::Truncated { name, offset } => {
                write!(f, "{name}: an archive member at offset {offset} runs past the end")
            }
            ArchiveError::MalformedHeader { name, offset } => {
                write!(f, "{name}: the archive member header at offset {offset} is malformed")
            }
        }
    }
}

impl std::error::Error for ArchiveError {}

/// One member of an archive, with the name it stores and its bytes.
#[derive(Debug)]
pub struct Member<'a> {
    /// The member's own name, long names already resolved.
    pub name: &'a [u8],
    pub data: &'a [u8],
    /// Where the member's 60-byte header begins in the file. The symbol index
    /// names members by exactly this position, so the two can be matched up.
    pub offset: usize,
    /// False for a member that is not a COFF object: the index members, the
    /// long-name table, a linker directive, or an import library's stub.
    pub is_object: bool,
    /// True for the members an import library is made of. They look like
    /// objects and carry the names a program imports, but linking them
    /// means writing an import address table, which is a later step.
    pub is_import: bool,
}

/// An archive's members, in the order the file gives them.
#[derive(Debug)]
pub struct Archive<'a> {
    pub name: String,
    pub members: Vec<Member<'a>>,
    /// The member the archiver writes as its symbol table: MSVC names it `/`
    /// and lists, for every defined name, where the member defining it begins.
    pub index: Option<&'a [u8]>,
    pub thin: bool,
}

impl<'a> Archive<'a> {
    /// Reads the container. `bytes` is the whole file.
    pub fn parse(name: &str, bytes: &'a [u8]) -> Result<Archive<'a>, ArchiveError> {
        let malformed = |offset| ArchiveError::MalformedHeader { name: name.to_owned(), offset };
        if !is_archive(bytes) {
            return Err(malformed(0));
        }
        let thin = bytes.starts_with(THIN_MAGIC);
        let mut pos = MAGIC.len();
        let mut strtab: &'a [u8] = &[];
        // Names are resolved after the walk: MSVC puts the `//` table first,
        // but a member may reference it before or after, and an archiver
        // that writes it later should still be readable.
        let mut raw: Vec<(&'a [u8], &'a [u8], usize)> = Vec::new();
        let mut index: Option<&'a [u8]> = None;

        while pos + HEADER_SIZE <= bytes.len() {
            let header = &bytes[pos..pos + HEADER_SIZE];
            if &header[58..60] != b"`\n" {
                return Err(malformed(pos));
            }
            let size = match decimal(&header[48..58]) {
                Some(size) => size,
                None => return Err(malformed(pos)),
            };
            let field = header[..16].trim_ascii_end();
            let is_special = field == b"/" || field == b"//" || field == b"/SYM64/";
            if !thin || is_special {
                let end = pos + HEADER_SIZE + size;
                if end > bytes.len() {
                    return Err(ArchiveError::Truncated { name: name.to_owned(), offset: pos });
                }
                let data = &bytes[pos + HEADER_SIZE..end];
                if field.starts_with(b"//") {
                    strtab = data;
                } else if field == b"/" && index.is_none() {
                    index = Some(data);
                }
                raw.push((field, data, pos));
                pos = end + (end & 1);
            } else {
                raw.push((field, &[], pos));
                pos += HEADER_SIZE;
            }
        }

        let members = raw
            .into_iter()
            .filter_map(|(field, data, offset)| {
                let name = member_name(field, strtab, thin)?;
                let (is_object, is_import) = if thin { (true, false) } else { classify(data) };
                Some(Member { name, data, offset, is_object, is_import })
            })
            .collect();
        Ok(Archive { name: name.to_owned(), members, index, thin })
    }

    /// The archive's own symbol index: a defined name and the position, among
    /// the members that are COFF objects, of the one that defines it. Every
    /// `.lib` Microsoft's tools write carries this, and reading it lets a link
    /// find the member answering a name without opening every member first.
    /// Names whose member the index points outside the archive, and an archive
    /// with no index at all, simply produce fewer entries.
    pub fn symbols(&self) -> Vec<(&'a [u8], usize)> {
        let Some(index) = self.index else {
            return Vec::new();
        };
        if index.len() < 4 {
            return Vec::new();
        }
        let count = u32::from_be_bytes([index[0], index[1], index[2], index[3]]) as usize;
        let table = 4 + count.saturating_mul(4);
        if index.len() < table {
            return Vec::new();
        }
        // The index gives the file offset of each member's header, which is
        // what `Member::offset` records; translating to the order a link uses
        // keeps the caller from walking the file again.
        let heads: Vec<usize> = self.objects().map(|m| m.offset).collect();
        let mut out = Vec::with_capacity(count);
        let mut names = &index[table..];
        let mut last_rva = usize::MAX;
        let mut last_pos = usize::MAX;
        for i in 0..count {
            let at = 4 + i * 4;
            let rva = u32::from_be_bytes([index[at], index[at + 1], index[at + 2], index[at + 3]])
                as usize;
            let Some((name, rest)) = mold_common::bytes::split_once(names, 0) else {
                break;
            };
            names = rest;
            let position = if rva == last_rva {
                last_pos
            } else {
                last_rva = rva;
                last_pos = heads.binary_search(&rva).unwrap_or(usize::MAX);
                last_pos
            };
            if position != usize::MAX {
                out.push((name, position));
            }
        }
        out
    }

    /// The members that are COFF objects, which is what a link may take.
    pub fn objects(&self) -> impl Iterator<Item = &Member<'a>> {
        self.members.iter().filter(|m| m.is_object)
    }
}

/// The name a member header stores, with MSVC's spellings resolved. None for
/// a pseudo-member: the symbol index (`/`) and the long-name table (`//`).
fn member_name<'a>(field: &'a [u8], strtab: &'a [u8], thin: bool) -> Option<&'a [u8]> {
    if let Some(rest) = field.strip_prefix(b"/") {
        if rest.is_empty() {
            return None;
        }
        if !rest.first().is_some_and(u8::is_ascii_digit) {
            return None;
        }
        // A long name: an offset into the `//` table, where the entry ends
        // with `/` in an archive written by MSVC and with NUL in one written
        // by llvm-ar.
        let offset = decimal(rest)?;
        let start = strtab.get(offset..)?;
        let terminator = start.iter().position(|&b| b == b'\n' || b == 0);
        if thin || terminator.is_some_and(|end| start[end] == b'\n') {
            let name = &start[..terminator.unwrap_or(start.len())];
            let name = name.strip_suffix(b"\r").unwrap_or(name);
            return Some(name.strip_suffix(b"/").unwrap_or(name));
        }
        let end = start.iter().position(|&b| b == b'/' || b == 0).unwrap_or(start.len());
        return Some(&start[..end]);
    }
    // A short name, space-padded and terminated with `/`.
    let end = field.iter().position(|&b| b == b'/').unwrap_or(field.len());
    Some(&field[..end])
}

/// Whether a member's bytes are a COFF object, an import library's stub, or
/// something else a link does not take (a directive, an embedded path).
fn classify(data: &[u8]) -> (bool, bool) {
    // A linker directive member holds text, not a file: MSVC spells the two
    // kinds `/DEFAULTLIB:"..."` and `/LINKER ...`.
    if data.starts_with(b"/DEFAULTLIB") || data.starts_with(b"/LINKER") {
        return (false, false);
    }
    // An import library's member is recognised by the field where an object
    // file keeps its section count, which is what Microsoft's tools and
    // LLVM's reader look at. The `IMAGE_FILE_LIBRARY` characteristic is not
    // dependable: `kernel32.lib` sets it on none of its members.
    if crate::coff::is_bigobj(data) {
        let header = record_from_bytes::<crate::coff::AnonObjectHeaderBigObj>(data);
        let machine = header.machine.get();
        return (
            matches!(
                machine,
                crate::consts::IMAGE_FILE_MACHINE_AMD64
                    | crate::consts::IMAGE_FILE_MACHINE_I386
                    | crate::consts::IMAGE_FILE_MACHINE_ARM64
                    | crate::consts::IMAGE_FILE_MACHINE_UNKNOWN
            ),
            false,
        );
    }
    if crate::import::is_import_member(data) {
        return (false, true);
    }
    if data.len() < std::mem::size_of::<FileHeader>() {
        return (false, false);
    }
    let header = record_from_bytes::<FileHeader>(data);
    if header.machine.get() == crate::consts::IMAGE_FILE_MACHINE_UNKNOWN {
        return (
            header.size_of_optional_header.get() == 0
                && (header.number_of_sections.get() > 0
                    || (header.pointer_to_symbol_table.get() as usize
                        >= std::mem::size_of::<FileHeader>()
                        && header.number_of_symbols.get() > 0)),
            false,
        );
    }
    if !matches!(
        header.machine.get(),
        crate::consts::IMAGE_FILE_MACHINE_AMD64
            | crate::consts::IMAGE_FILE_MACHINE_I386
            | crate::consts::IMAGE_FILE_MACHINE_ARM64
    ) {
        // Not a COFF file at all, or a machine this linker does not link.
        // Reading text as a file header invents a machine number; a real
        // member of a supported machine goes on to `reader::parse`, which
        // reports anything wrong inside it.
        return (false, false);
    }
    if header.characteristics.get() & IMAGE_FILE_LIBRARY != 0 {
        // A member that declares itself a library stub but does not carry
        // the import member's shape: named as an import, not placed.
        return (false, true);
    }
    (true, false)
}

/// Reads the decimal digits of a header field. The fields are space-padded
/// on either side, so the digits need not start at the field's beginning --
/// reading them as if they did turns a right-aligned size into zero and
/// quietly drops every member of a real archive.
fn decimal(field: &[u8]) -> Option<usize> {
    let digits = field
        .iter()
        .skip_while(|b| b.is_ascii_whitespace())
        .take_while(|b| b.is_ascii_digit())
        .map(|&b| b - b'0');
    let mut value: usize = 0;
    for digit in digits {
        value = value.checked_mul(10)?.checked_add(digit as usize)?;
    }
    Some(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mold_common::bytes::display;

    #[test]
    fn machine_unknown_requires_an_object_header() {
        let mut bytes = vec![0; 20];
        assert_eq!(classify(&bytes), (false, false));
        bytes[8..12].copy_from_slice(&20u32.to_le_bytes());
        bytes[12..16].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(classify(&bytes), (true, false));
    }

    /// Builds an archive in memory the way an archiver writes one, so the
    /// reader is tested against the layout rather than against a file that
    /// happens to exist on this machine.
    fn member(name: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut header = [b' '; HEADER_SIZE];
        header[..name.len()].copy_from_slice(name);
        let size = data.len().to_string();
        header[48..48 + size.len()].copy_from_slice(size.as_bytes());
        header[58..60].copy_from_slice(b"`\n");
        out.extend_from_slice(&header);
        out.extend_from_slice(data);
        if data.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    /// A COFF file header for AMD64, enough for the classifier.
    fn object_header(library: bool) -> Vec<u8> {
        let mut bytes = vec![0u8; 20];
        bytes[..2].copy_from_slice(&0x8664u16.to_le_bytes());
        if library {
            // An import member's shape: the field that holds an object's
            // section count holds 0xffff.
            bytes[2..4].copy_from_slice(&crate::coff::IMAGE_LIBRARY_MEMBER_SECTIONS.to_le_bytes());
        } else {
            bytes[2..4].copy_from_slice(&1u16.to_le_bytes());
        }
        bytes
    }

    fn archive(parts: &[(&[u8], &[u8])]) -> Vec<u8> {
        let mut out = Vec::from(b"!<arch>\n".as_slice());
        for (name, data) in parts {
            out.extend_from_slice(&member(name, data));
        }
        out
    }

    #[test]
    fn the_symbol_index_names_the_member_that_defines_a_name() {
        // Written the MSVC way: a count, then one big-endian file offset per
        // name, then the NUL-terminated names. The offset is where the member's
        // own header begins. The index is appended last here only so the two
        // object members keep the offsets the first pass reports.
        let base = archive(&[
            (b"entry.obj/", &object_header(false)),
            (b"other.obj/", &object_header(false)),
        ]);
        let first = Archive::parse("t.lib", &base).unwrap();
        assert_eq!(first.symbols().len(), 0, "an archive with no index names nothing");
        let offset = first.members[1].offset;

        let mut index = Vec::new();
        index.extend_from_slice(&2u32.to_be_bytes());
        index.extend_from_slice(&(offset as u32).to_be_bytes());
        index.extend_from_slice(&0xffff_ffffu32.to_be_bytes());
        index.extend_from_slice(b"needed\0missing\0");
        let mut bytes = base;
        bytes.extend_from_slice(&member(b"/", &index));

        let a = Archive::parse("t.lib", &bytes).unwrap();
        assert_eq!(a.symbols(), [(b"needed".as_slice(), 1usize)].to_vec());
    }

    #[test]
    fn the_first_index_member_is_the_one_that_counts() {
        // `libcmt.lib` carries a second member named `/` after its symbol
        // index. Reading the last of them finds no plausible count and the link
        // falls back to opening every member, which costs more than the whole
        // search that follows (段階4-LAZYMEM2).
        let base = archive(&[(b"entry.obj/", &object_header(false))]);
        let offset = Archive::parse("t.lib", &base).unwrap().members[0].offset;

        let mut good = Vec::new();
        good.extend_from_slice(&1u32.to_be_bytes());
        good.extend_from_slice(&(offset as u32).to_be_bytes());
        good.extend_from_slice(b"keepme\0");
        let mut junk = Vec::new();
        junk.extend_from_slice(b"not an index at all, but a member with the same name");

        let mut bytes = base;
        bytes.extend_from_slice(&member(b"/", &good));
        bytes.extend_from_slice(&member(b"/", &junk));

        let a = Archive::parse("t.lib", &bytes).unwrap();
        assert_eq!(a.symbols(), [(b"keepme".as_slice(), 0usize)].to_vec());
    }

    #[test]
    fn short_names_lose_their_terminator() {
        let bytes = archive(&[
            (b"/", b"not the index we read"),
            (b"entry.obj/", &object_header(false)),
            (b"//", b"a-long-name.obj/\0"),
        ]);
        let a = Archive::parse("t.lib", &bytes).unwrap();
        let names: Vec<String> =
            a.members.iter().map(|m| String::from_utf8_lossy(&m.name).into_owned()).collect();
        assert_eq!(names, ["entry.obj"]);
        assert!(a.members[0].is_object);
        assert_eq!(a.objects().count(), 1);
    }

    #[test]
    fn long_names_come_from_the_string_table() {
        // Written the MSVC way: the table holds entries separated by `/`.
        let msvc = archive(&[
            (b"//", b"a-quite-long-member-name.obj/entry.obj/"),
            (b"/0", &object_header(false)),
            (b"/29", &object_header(false)),
        ]);
        let a = Archive::parse("t.lib", &msvc).unwrap();
        let names: Vec<String> =
            a.members.iter().map(|m| String::from_utf8_lossy(&m.name).into_owned()).collect();
        assert_eq!(names, ["a-quite-long-member-name.obj", "entry.obj"]);

        // Written the llvm-ar way: the same table with NUL terminators.
        let llvm =
            archive(&[(b"//", b"a-quite-long-member-name.obj\0"), (b"/0", &object_header(false))]);
        let a = Archive::parse("t.lib", &llvm).unwrap();
        assert_eq!(a.members.len(), 1);
        assert_eq!(display(&a.members[0].name), "a-quite-long-member-name.obj");
    }

    #[test]
    fn a_right_aligned_size_is_still_a_size() {
        // `lib.exe` pads the size field on the left. Reading the field as if
        // its digits came first turns every such member into an empty one
        // and loses all the definitions it holds.
        let mut bytes = Vec::from(b"!<arch>\n".as_slice());
        let mut header = [b' '; HEADER_SIZE];
        header[..10].copy_from_slice(b"entry.obj/");
        header[48..58].copy_from_slice(b"        20");
        header[58..60].copy_from_slice(b"`\n");
        bytes.extend_from_slice(&header);
        bytes.extend_from_slice(&object_header(false));
        let a = Archive::parse("t.lib", &bytes).unwrap();
        assert_eq!(a.members.len(), 1);
        assert_eq!(a.members[0].data.len(), 20);
        assert!(a.members[0].is_object);
    }

    #[test]
    fn library_stubs_are_named_as_imports_not_objects() {
        let bytes = archive(&[
            (b"foo.obj/", &object_header(false)),
            (b"bar.obj/", &object_header(true)),
            (b"defaults/", b"/DEFAULTLIB:\"msvcrt\""),
        ]);
        let a = Archive::parse("t.lib", &bytes).unwrap();
        assert_eq!(a.members.len(), 3);
        assert_eq!(a.objects().count(), 1);
        assert_eq!(a.members.iter().filter(|m| m.is_import).count(), 1);
        // A directive member is neither: it names no bytes to place.
        assert!(!a.members[2].is_object && !a.members[2].is_import);
        assert_eq!(display(&a.members[2].name), "defaults");
    }

    #[test]
    fn a_library_characteristic_also_names_a_stub() {
        // Older and third-party archivers set IMAGE_FILE_LIBRARY on the
        // member's file header without the import member's shape. Such a
        // member is a stub to be named, not code to be placed.
        let mut header = object_header(false);
        header[18..20].copy_from_slice(&IMAGE_FILE_LIBRARY.to_le_bytes());
        let bytes = archive(&[(b"foo.obj/", &header)]);
        let a = Archive::parse("t.lib", &bytes).unwrap();
        assert_eq!(a.members.len(), 1);
        assert!(!a.members[0].is_object);
        assert!(a.members[0].is_import);
    }

    #[test]
    fn a_member_asking_for_more_than_the_file_has_is_refused() {
        // The size field claims 4000 bytes; only 20 are there.
        let bytes = archive(&[(b"entry.obj/", &object_header(false))]);
        let mut broken = bytes.clone();
        broken[8 + 48..8 + 58].copy_from_slice(b"      4000");
        let err = Archive::parse("t.lib", &broken).expect_err("a truncated member");
        assert!(matches!(err, ArchiveError::Truncated { offset: 8, .. }), "{err}");
        assert!(err.to_string().contains("t.lib"), "{err}");

        // The two-byte terminator is what marks a header as a header.
        let mut junk = Vec::from(b"!<arch>\n".as_slice());
        junk.extend_from_slice(&[b' '; HEADER_SIZE]);
        let err = Archive::parse("t.lib", &junk).expect_err("a header without a terminator");
        assert!(matches!(err, ArchiveError::MalformedHeader { .. }), "{err}");
    }

    #[test]
    fn an_odd_sized_member_pads_to_the_next_even_byte() {
        let bytes = archive(&[(b"a/", &[b'x'; 7]), (b"b/", &object_header(false))]);
        let a = Archive::parse("t.lib", &bytes).unwrap();
        let names: Vec<String> =
            a.members.iter().map(|m| String::from_utf8_lossy(&m.name).into_owned()).collect();
        assert_eq!(names, ["a", "b"]);
        assert_eq!(a.members[0].data.len(), 7);
    }
    fn external_header(name: &[u8], size: usize) -> Vec<u8> {
        let mut header = member(name, &[]);
        let size = size.to_string();
        header[48..58].fill(b' ');
        header[48..48 + size.len()].copy_from_slice(size.as_bytes());
        header
    }

    #[test]
    fn thin_members_are_external_and_the_index_resolves_them() {
        let names = b"sub/first.obj/\nsub/second.obj/\n";
        let mut index = 2u32.to_be_bytes().to_vec();
        let first = 8 + member(b"/", &[0; 25]).len() + member(b"//", names).len();
        index.extend_from_slice(&(first as u32).to_be_bytes());
        index.extend_from_slice(&((first + HEADER_SIZE) as u32).to_be_bytes());
        index.extend_from_slice(b"first\0second\0");
        let mut bytes = THIN_MAGIC.to_vec();
        bytes.extend(member(b"/", &index));
        bytes.extend(member(b"//", names));
        bytes.extend(external_header(b"/0", 25000));
        bytes.extend(external_header(b"/15", 30000));
        let parsed = Archive::parse("thin.lib", &bytes).unwrap();
        assert!(parsed.thin);
        assert_eq!(
            parsed.members.iter().map(|m| m.name).collect::<Vec<_>>(),
            [b"sub/first.obj".as_slice(), b"sub/second.obj".as_slice()]
        );
        assert!(parsed.members.iter().all(|m| m.is_object && !m.is_import && m.data.is_empty()));
        assert_eq!(parsed.symbols(), [(b"first".as_slice(), 0), (b"second".as_slice(), 1)]);
    }

    #[test]
    fn thin_inline_special_members_must_not_be_truncated() {
        for name in [b"/".as_slice(), b"//".as_slice()] {
            let mut bytes = THIN_MAGIC.to_vec();
            bytes.extend(external_header(name, 25000));
            assert!(matches!(
                Archive::parse("thin.lib", &bytes),
                Err(ArchiveError::Truncated { .. })
            ));
        }
    }

    #[test]
    fn thin_malformed_headers_are_refused() {
        let mut bytes = THIN_MAGIC.to_vec();
        bytes.extend([b' '; HEADER_SIZE]);
        assert!(matches!(
            Archive::parse("thin.lib", &bytes),
            Err(ArchiveError::MalformedHeader { .. })
        ));
    }

    #[test]
    fn classify_recognizes_coff_bigobj_and_distinguishes_from_import() {
        let mut bigobj = vec![0u8; 56];
        bigobj[0..2].copy_from_slice(&0u16.to_le_bytes());
        bigobj[2..4].copy_from_slice(&0xffffu16.to_le_bytes());
        bigobj[4..6].copy_from_slice(&2u16.to_le_bytes());
        bigobj[6..8].copy_from_slice(&crate::coff::IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
        bigobj[12..28].copy_from_slice(&crate::coff::BIGOBJ_MAGIC);
        assert_eq!(classify(&bigobj), (true, false));

        // Truncated BigObj header must not be misclassified as an object or import.
        assert_eq!(classify(&bigobj[..20]), (false, false));

        // Short import header (version 0, sig1=0, sig2=0xffff) is an import member.
        let mut short_imp = vec![0u8; 20];
        short_imp[2..4].copy_from_slice(&0xffffu16.to_le_bytes());
        assert_eq!(classify(&short_imp), (false, true));
    }
}
