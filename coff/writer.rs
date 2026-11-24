//! Writes a PE32+ image: the console executables of stage 1, AMD64 only.
//!
//! An image is laid out in two address spaces at once, and the two are easy
//! to confuse: the loader maps the file so that a byte at file offset
//! `p` is at `ImageBase + rva` only after each section has been moved to its
//! `VirtualAddress`, with the section's start aligned to
//! `SectionAlignment` in memory and to `FileAlignment` in the file. The
//! whole file is built in memory before it is written, so a link that fails
//! never leaves a half-written image behind.
//!
//! Stage 1 writes a fixed-base image (`/FIXED`), which is why the base
//! relocation directory and `IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE` are
//! left empty; ASLR and its relocations come in stage 2, along with the
//! import, unwind and debug directories.

use std::fmt;

use mold_common::bits::align_to;

use crate::coff::*;

/// Why an image cannot be written: a layout the format cannot express.
#[derive(Debug)]
pub struct WriteError(String);

impl fmt::Display for WriteError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for WriteError {}

macro_rules! write_error {
    ($($arg:tt)*) => {
        WriteError(format!($($arg)*))
    };
}

/// Where the entry point is, in the terms a caller knows before the layout
/// is fixed: an output section and an offset within it. The RVA follows from
/// where `build` places that section, so no caller can write an address
/// from before the placement.
#[derive(Debug, Clone, Copy)]
pub struct EntryRef {
    pub section: usize,
    pub offset: u32,
}

/// Where a data directory points, in the same section-and-offset terms a
/// caller has before the layout is fixed.
#[derive(Debug, Clone, Copy)]
pub struct DirectoryRef {
    pub section: usize,
    pub offset: u32,
    pub size: u32,
}

/// The layout to write.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub machine: u16,
    /// The entry point: what the loader starts executing.
    pub entry: EntryRef,
    pub subsystem: u16,
    /// `/FIXED`: no base relocations, so the loader maps the image at its
    /// preferred base or refuses to run it.
    pub is_fixed: bool,
    /// Bytes of uninitialized (`.bss`-like) sections: they occupy memory but
    /// store nothing in the file.
    pub uninitialized_data: u32,
    pub image_base: u64,
    pub section_alignment: u32,
    pub file_alignment: u32,
    /// The import directory table, when the image imports anything.
    pub imports: Option<DirectoryRef>,
}

/// One section of the image. `build` assigns `rva` and `file_offset`, so a
/// caller can turn a symbol's section-relative offset into an RVA only
/// after calling it.
#[derive(Debug)]
pub struct OutputSection {
    pub name: Vec<u8>,
    pub characteristics: u32,
    pub contents: Vec<u8>,
    pub rva: u32,
    pub file_offset: u32,
}

impl OutputSection {
    pub fn new(name: Vec<u8>, characteristics: u32) -> Self {
        Self { name, characteristics, contents: Vec::new(), rva: 0, file_offset: 0 }
    }
}

/// What the placement settled on. A relocation and the entry point can only
/// be named in terms of these addresses, so they come from here rather than
/// from a caller's arithmetic.
#[derive(Debug)]
pub struct Layout {
    pub entry_rva: u32,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub file_len: usize,
}

/// Assigns every section its address in memory and in the file. This is a
/// separate step because applying a relocation needs the addresses the
/// placement produces: symbols live in the sections being placed.
pub fn place(options: &Options, sections: &mut [OutputSection]) -> Result<Layout, WriteError> {
    if sections.is_empty() {
        return Err(write_error!("an image with no sections cannot be loaded"));
    }
    for section in sections.iter() {
        if section.name.len() > 8 {
            return Err(write_error!(
                "section {}: a name of {} bytes does not fit an image header; long names are an \
                 object-file feature",
                String::from_utf8_lossy(&section.name),
                section.name.len()
            ));
        }
    }
    if options.entry.section >= sections.len() {
        return Err(write_error!(
            "the entry point names section {}, which the image does not have",
            options.entry.section
        ));
    }
    if options.entry.offset as usize >= sections[options.entry.section].contents.len() {
        return Err(write_error!(
            "the entry point is at offset {:#x} of a section that holds {} bytes",
            options.entry.offset,
            sections[options.entry.section].contents.len()
        ));
    }
    if let Some(dir) = options.imports {
        let Some(section) = sections.get(dir.section) else {
            return Err(write_error!(
                "the import directory names section {}, which the image does not have",
                dir.section
            ));
        };
        if dir.offset as usize + dir.size as usize > section.contents.len() {
            return Err(write_error!(
                "the import directory at offset {:#x} with {} bytes runs past the {} bytes of {}",
                dir.offset,
                dir.size,
                section.contents.len(),
                String::from_utf8_lossy(&section.name)
            ));
        }
    }
    for (name, align) in
        [("SectionAlignment", options.section_alignment), ("FileAlignment", options.file_alignment)]
    {
        if align == 0 || !align.is_power_of_two() {
            return Err(write_error!("{name} of {} is not a power of two", align));
        }
    }
    if options.section_alignment < options.file_alignment {
        return Err(write_error!(
            "SectionAlignment of {} cannot be below FileAlignment of {}",
            options.section_alignment,
            options.file_alignment
        ));
    }

    let headers_len = DOS_STUB_SIZE
        + 4
        + size_of::<FileHeader>()
        + size_of::<OptionalHeader64>()
        + sections.len() * size_of::<SectionHeader>();
    let size_of_headers = align_to(headers_len as u64, options.file_alignment as u64) as u32;

    // Walk the image twice: once to place the sections in both address
    // spaces, once to write.
    let mut rva = options.section_alignment;
    let mut offset = options.file_alignment;
    for section in sections.iter_mut() {
        section.rva = rva;
        section.file_offset = offset;
        rva = align_to(rva as u64 + section.contents.len() as u64, options.section_alignment as u64)
            as u32;
        offset =
            align_to(offset as u64 + section.contents.len() as u64, options.file_alignment as u64)
                as u32;
    }
    let size_of_image = align_to(rva as u64, options.section_alignment as u64) as u32;
    let file_len = offset as usize;

    // The entry point can only be named once the sections have RVAs.
    let entry_rva = sections[options.entry.section].rva + options.entry.offset;

    Ok(Layout { entry_rva, size_of_image, size_of_headers, file_len })
}

/// Serializes the headers and the contents of the already-placed sections.
pub fn write(options: &Options, layout: &Layout, sections: &[OutputSection]) -> Vec<u8> {
    let mut code_size = 0u64;
    let mut init_size = 0u64;
    let mut base_of_code = 0u32;
    for section in sections.iter() {
        let ch = section.characteristics;
        let aligned = align_to(section.contents.len() as u64, options.file_alignment as u64);
        if ch & IMAGE_SCN_CNT_CODE != 0 {
            code_size += aligned;
            if base_of_code == 0 {
                base_of_code = section.rva;
            }
        } else if ch & IMAGE_SCN_CNT_INITIALIZED_DATA != 0 {
            init_size += aligned;
        }
    }

    let mut out = vec![0u8; layout.file_len];

    // The DOS stub: the loader only needs `MZ` and e_lfanew, the offset of
    // the COFF headers.
    out[..2].copy_from_slice(b"MZ");
    out[0x3c..0x40].copy_from_slice(&(DOS_STUB_SIZE as u32).to_le_bytes());

    let at = DOS_STUB_SIZE;
    out[at..at + 4].copy_from_slice(b"PE\0\0");

    let file = FileHeader {
        machine: U16::new(options.machine),
        number_of_sections: U16::new(sections.len() as u16),
        time_date_stamp: U32::new(0),
        pointer_to_symbol_table: U32::new(0),
        number_of_symbols: U32::new(0),
        size_of_optional_header: U16::new(size_of::<OptionalHeader64>() as u16),
        characteristics: U16::new(
            IMAGE_FILE_EXECUTABLE_IMAGE
                | IMAGE_FILE_LARGE_ADDRESS_AWARE
                | if options.is_fixed { IMAGE_FILE_RELOCS_STRIPPED } else { 0 },
        ),
    };
    file.write(&mut out[at + 4..]);

    let mut directories = [DataDirectory::default(); IMAGE_NUMBEROF_DIRECTORY_ENTRIES];
    if let Some(dir) = options.imports {
        directories[IMAGE_DIRECTORY_ENTRY_IMPORT] = DataDirectory {
            virtual_address: U32::new(sections[dir.section].rva + dir.offset),
            size: U32::new(dir.size),
        };
    }

    let optional = OptionalHeader64 {
        magic: U16::new(0x20b), // PE32+
        major_linker_version: 14,
        minor_linker_version: 0,
        size_of_code: U32::new(code_size as u32),
        size_of_initialized_data: U32::new(init_size as u32),
        size_of_uninitialized_data: U32::new(options.uninitialized_data),
        address_of_entry_point: U32::new(layout.entry_rva),
        base_of_code: U32::new(base_of_code),
        image_base: U64::new(options.image_base),
        section_alignment: U32::new(options.section_alignment),
        file_alignment: U32::new(options.file_alignment),
        major_operating_system_version: U16::new(6),
        minor_operating_system_version: U16::new(0),
        major_image_version: U16::new(0),
        minor_image_version: U16::new(0),
        major_subsystem_version: U16::new(6),
        minor_subsystem_version: U16::new(0),
        size_of_image: U32::new(layout.size_of_image),
        size_of_headers: U32::new(layout.size_of_headers),
        subsystem: U16::new(options.subsystem),
        dll_characteristics: U16::new(
            IMAGE_DLLCHARACTERISTICS_NX_COMPAT
                | IMAGE_DLLCHARACTERISTICS_TERMINAL_SERVER_AWARE
                | IMAGE_DLLCHARACTERISTICS_HIGH_ENTROPY_VA
                | if options.is_fixed { 0 } else { IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE },
        ),
        size_of_stack_reserve: U64::new(1024 * 1024),
        size_of_stack_commit: U64::new(4096),
        size_of_heap_reserve: U64::new(1024 * 1024),
        size_of_heap_commit: U64::new(4096),
        number_of_rva_and_sizes: U32::new(IMAGE_NUMBEROF_DIRECTORY_ENTRIES as u32),
        data_directories: directories,
        ..Default::default()
    };
    optional.write(&mut out[at + 24..]);

    let mut at = at + 4 + size_of::<FileHeader>() + size_of::<OptionalHeader64>();
    for section in sections.iter() {
        let mut hdr = SectionHeader {
            name: [0; 8],
            virtual_size: U32::new(section.contents.len() as u32),
            virtual_address: U32::new(section.rva),
            size_of_raw_data: U32::new(align_to(
                section.contents.len() as u64,
                options.file_alignment as u64,
            ) as u32),
            pointer_to_raw_data: U32::new(section.file_offset),
            characteristics: U32::new(section.characteristics),
            ..Default::default()
        };
        hdr.name[..section.name.len()].copy_from_slice(&section.name);
        hdr.write(&mut out[at..]);
        at += size_of::<SectionHeader>();
    }
    debug_assert_eq!(
        at,
        DOS_STUB_SIZE
            + 4
            + size_of::<FileHeader>()
            + size_of::<OptionalHeader64>()
            + sections.len() * size_of::<SectionHeader>()
    );
    debug_assert!(at <= layout.size_of_headers as usize);

    for section in sections.iter() {
        let from = section.file_offset as usize;
        out[from..from + section.contents.len()].copy_from_slice(&section.contents);
        if section.characteristics & IMAGE_SCN_CNT_CODE != 0 {
            // Padding inside a code section is `int3`, so falling off the
            // end of a function traps instead of running zeroes.
            let to = from
                + align_to(section.contents.len() as u64, options.file_alignment as u64) as usize;
            out[from + section.contents.len()..to].fill(0xcc);
        }
    }

    out
}

/// Places and writes in one step, for callers that need no relocation
/// between the two.
pub fn build(options: &Options, sections: &mut [OutputSection]) -> Result<Vec<u8>, WriteError> {
    let layout = place(options, sections)?;
    Ok(write(options, &layout, sections))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_section() -> OutputSection {
        let mut section = OutputSection::new(
            b".text".to_vec(),
            IMAGE_SCN_CNT_CODE
                | IMAGE_SCN_MEM_EXECUTE
                | IMAGE_SCN_MEM_READ
                | IMAGE_SCN_ALIGN_16BYTES,
        );
        section.contents = vec![0xb8, 0x2a, 0x00, 0x00, 0x00, 0xc3];
        section
    }

    fn options() -> Options {
        Options {
            machine: IMAGE_FILE_MACHINE_AMD64,
            entry: EntryRef { section: 0, offset: 0 },
            subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
            is_fixed: true,
            uninitialized_data: 0,
            image_base: DEFAULT_IMAGE_BASE,
            section_alignment: DEFAULT_SECTION_ALIGNMENT,
            file_alignment: DEFAULT_FILE_ALIGNMENT,
            imports: None,
        }
    }

    #[test]
    fn the_import_directory_points_where_the_caller_put_the_tables() {
        let mut sections = vec![
            text_section(),
            OutputSection::new(
                b".rdata".to_vec(),
                IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ,
            ),
        ];
        // The tables begin eight bytes into .rdata, as a caller that keeps
        // the section's own data first would arrange.
        sections[1].contents = vec![0; 48];
        let mut opt = options();
        opt.imports = Some(DirectoryRef { section: 1, offset: 8, size: 40 });

        let layout = place(&opt, &mut sections).unwrap();
        let out = write(&opt, &layout, &sections);
        let lfanew = u32::from_le_bytes([out[0x3c], out[0x3d], out[0x3e], out[0x3f]]) as usize;
        let optional = record_from_bytes::<OptionalHeader64>(&out[lfanew + 24..]);
        let directory = optional.data_directories[IMAGE_DIRECTORY_ENTRY_IMPORT];
        assert_eq!(directory.virtual_address.get(), sections[1].rva + 8);
        assert_eq!(directory.size.get(), 40);

        // A directory that runs past its section is refused before any byte
        // is written.
        let mut bad = opt;
        bad.imports = Some(DirectoryRef { section: 1, offset: 40, size: 40 });
        let err = place(&bad, &mut sections).expect_err("an out-of-range import directory");
        assert!(err.to_string().contains("runs past"), "{err}");
    }

    #[test]
    fn headers_describe_the_image() {
        let mut sections = vec![text_section()];
        let out = build(&options(), &mut sections).unwrap();

        assert_eq!(&out[..2], b"MZ");
        let lfanew = u32::from_le_bytes([out[0x3c], out[0x3d], out[0x3e], out[0x3f]]) as usize;
        assert_eq!(lfanew, DOS_STUB_SIZE);
        assert_eq!(&out[lfanew..lfanew + 4], b"PE\0\0");

        let file = record_from_bytes::<FileHeader>(&out[lfanew + 4..]);
        assert_eq!(file.machine.get(), IMAGE_FILE_MACHINE_AMD64);
        assert_eq!(file.number_of_sections.get(), 1);
        assert_eq!(file.size_of_optional_header.get(), 240);
        assert_eq!(
            file.characteristics.get() & IMAGE_FILE_RELOCS_STRIPPED,
            IMAGE_FILE_RELOCS_STRIPPED
        );

        let optional = record_from_bytes::<OptionalHeader64>(&out[lfanew + 24..]);
        assert_eq!(optional.magic.get(), 0x20b);
        assert_eq!(optional.address_of_entry_point.get(), 0x1000);
        assert_eq!(optional.base_of_code.get(), 0x1000);
        assert_eq!(optional.section_alignment.get(), 4096);
        assert_eq!(optional.file_alignment.get(), 512);
        assert_eq!(optional.size_of_headers.get(), 512);
        assert_eq!(optional.size_of_image.get(), 4096 + 4096);
        assert_eq!(optional.subsystem.get(), IMAGE_SUBSYSTEM_WINDOWS_CUI);
        assert_eq!(optional.number_of_rva_and_sizes.get(), 16);
        // A fixed-base image asks the loader not to relocate it.
        assert_eq!(
            optional.dll_characteristics.get() & IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE,
            0,
            "a /FIXED image must not claim it can move"
        );

        let shdr = record_from_bytes::<SectionHeader>(&out[lfanew + 264..]);
        assert_eq!(&shdr.name[..5], b".text");
        assert_eq!(shdr.virtual_address.get(), 0x1000);
        assert_eq!(shdr.pointer_to_raw_data.get(), 0x200);
        assert_eq!(shdr.size_of_raw_data.get(), 512);
        assert_eq!(shdr.virtual_size.get(), 6);
        assert_eq!(shdr.characteristics.get() & IMAGE_SCN_CNT_CODE, IMAGE_SCN_CNT_CODE);

        // The section's bytes are where the header says they are, and the
        // file is padded to the last section's aligned size.
        assert_eq!(&out[0x200..0x206], &[0xb8u8, 0x2a, 0x00, 0x00, 0x00, 0xc3][..]);
        // The rest of the block is trapped, not zeroed.
        assert_eq!(&out[0x206..0x208], &[0xccu8, 0xcc][..]);
        assert_eq!(out.len(), 0x400);
    }

    #[test]
    fn sections_are_placed_in_both_address_spaces() {
        let mut sections = vec![text_section(), {
            let mut s = OutputSection::new(
                b".data".to_vec(),
                IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
            );
            s.contents = vec![0u8; 500];
            s
        }];
        let out = build(&options(), &mut sections).unwrap();
        // In memory sections are a page apart; in the file they are a block
        // apart, and the two offsets are not the same distance.
        assert_eq!((sections[0].rva, sections[0].file_offset), (0x1000, 0x200));
        assert_eq!((sections[1].rva, sections[1].file_offset), (0x2000, 0x400));
        assert_eq!(&out[0x400..0x404], &[0u8, 0, 0, 0][..]);
        let optional = record_from_bytes::<OptionalHeader64>(&out[DOS_STUB_SIZE + 24..]);
        assert_eq!(optional.size_of_image.get(), 0x3000);
        assert_eq!(optional.size_of_initialized_data.get(), 512);
        assert_eq!(out.len(), 0x600);
    }

    #[test]
    fn an_unexpressible_layout_is_refused() {
        // A long section name belongs to an object file, not an image.
        let mut sections = vec![OutputSection::new(b".text$.chunk".to_vec(), IMAGE_SCN_CNT_CODE)];
        let err = build(&options(), &mut sections).expect_err("a long name was written");
        assert!(err.to_string().contains("does not fit an image header"), "{err}");

        let mut sections = vec![text_section()];
        let mut opt = options();
        opt.file_alignment = 511;
        let err = build(&opt, &mut sections).expect_err("an unaligned layout was written");
        assert!(err.to_string().contains("FileAlignment"), "{err}");

        opt.file_alignment = 4096;
        opt.section_alignment = 512;
        let err = build(&opt, &mut sections).expect_err("a bad pair was written");
        assert!(err.to_string().contains("SectionAlignment"), "{err}");

        // An entry the layout cannot name is an error, not a zero.
        let mut opt = options();
        opt.entry.section = 7;
        let err = build(&opt, &mut sections).expect_err("an entry outside the image was written");
        assert!(err.to_string().contains("which the image does not have"), "{err}");

        let mut opt = options();
        opt.entry.offset = 999;
        let err = build(&opt, &mut sections).expect_err("an entry past a section was written");
        assert!(err.to_string().contains("that holds 6 bytes"), "{err}");
    }
}
