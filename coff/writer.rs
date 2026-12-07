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
#[derive(Debug, Clone)]
pub struct Options {
    pub machine: u16,
    pub timestamp: u32,
    pub dynamic_base: bool,
    /// The entry point: what the loader starts executing. A DLL built by a
    /// runtime that has no startup routine in the link has none at all, and
    /// the loader treats a zeroed entry as "nothing to start" -- `lld-link`
    /// writes 0 for a `/DLL` whose default `DllMainCRTStartup` no input
    /// defines, which is every Rust proc-macro DLL (段階 FIELD-1A).
    pub entry: Option<EntryRef>,
    pub subsystem: u16,
    /// `/DLL`: the image is a library, not a program.
    pub is_dll: bool,
    /// `/FIXED`: no base relocations, so the loader maps the image at its
    /// preferred base or refuses to run it.
    pub is_fixed: bool,
    /// `/DRIVER:UPONLY`: sets `IMAGE_FILE_UP_SYSTEM_ONLY` (`0x4000`) in
    /// `FileHeader.Characteristics`.
    pub up_system_only: bool,
    /// `/DRIVER:WDM`: sets `IMAGE_DLLCHARACTERISTICS_WDM_DRIVER` (`0x2000`) in
    /// `OptionalHeader.DllCharacteristics`.
    pub wdm_driver: bool,
    /// `/NXCOMPAT[:YES|:NO]`: whether the image declares itself able to run
    /// with data execution prevention on. `lld-link` leaves the bit set by
    /// default and clears it for `/NXCOMPAT:NO`, measured as `0x8160` and
    /// `0x8060` for the same input.
    pub nx_compat: bool,
    /// `/GUARD:CF`: the image says control-flow checking is on. Measured on
    /// both reference linkers the bit goes up even when no guard function
    /// table follows, because modern inputs carry nothing to build one from
    /// (段階 FIELD-1D).
    pub guard_cf: bool,
    /// Bytes of uninitialized (`.bss`-like) sections: they occupy memory but
    /// store nothing in the file.
    pub uninitialized_data: u32,
    pub image_base: u64,
    /// `/STACK:<reserve>[,<commit>]`: the stack sizes the loader reads out of
    /// the header. A link that says nothing keeps the measured defaults, and
    /// the loader treats a zero commit as "commit the whole reserve" --
    /// whether the value actually steers the running stack is out of a
    /// linker's hands (`COFF-TEST coff-headers.sh`, 未確認).
    pub stack_reserve: u64,
    pub stack_commit: u64,
    /// `/HEAP:<reserve>[,<commit>]`: the same pair for the process heap.
    pub heap_reserve: u64,
    pub heap_commit: u64,
    pub section_alignment: u32,
    pub file_alignment: u32,
    /// What the image declares about the Windows it runs under. The
    /// subsystem option carries both pairs and `/OSVERSION` the operating
    /// system one alone; a link that says nothing declares 6.0, as both
    /// references do (`COFF-TEST coff-subsystem-version.sh`).
    pub operating_system_version: (u16, u16),
    pub subsystem_version: (u16, u16),
    /// The import directory table, when the image imports anything.
    pub imports: Option<DirectoryRef>,
    /// The other entries the header names: each is a `DataDirectory` index
    /// and where it points. The import entry belongs to `imports` above, so
    /// an index of one here is a mistake rather than a second opinion.
    /// An entry the link cannot name is left out, which is what the format
    /// asks for: a zeroed entry means "nothing of this kind in the image".
    pub directories: Vec<(u32, DirectoryRef)>,
}

/// One section of the image. `build` assigns `rva` and `file_offset`, so a
/// caller can turn a symbol's section-relative offset into an RVA only
/// after calling it.
#[derive(Debug)]
pub struct OutputSection {
    pub name: Vec<u8>,
    pub characteristics: u32,
    /// Initialized prefix supplied directly by the caller.
    pub deferred_len: usize,
    /// Synthetic bytes following the deferred prefix.
    pub contents: Vec<u8>,
    /// Bytes the section occupies in memory and not in the file: the
    /// uninitialized tail of `.bss`. The loader leaves that part zero, which
    /// is why the virtual size can exceed the size of the raw data.
    pub virtual_extra: u32,
    pub rva: u32,
    pub file_offset: u32,
}

impl OutputSection {
    pub fn new(name: Vec<u8>, characteristics: u32) -> Self {
        Self {
            name,
            characteristics,
            deferred_len: 0,
            contents: Vec::new(),
            virtual_extra: 0,
            rva: 0,
            file_offset: 0,
        }
    }

    pub fn raw_len(&self) -> usize {
        self.deferred_len + self.contents.len()
    }

    /// The extent of the section as the loader sees it.
    pub fn virtual_len(&self) -> usize {
        self.raw_len() + self.virtual_extra as usize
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
    if let Some(entry) = options.entry {
        if entry.section >= sections.len() {
            return Err(write_error!(
                "the entry point names section {}, which the image does not have",
                entry.section
            ));
        }
        if entry.offset as usize >= sections[entry.section].raw_len() {
            return Err(write_error!(
                "the entry point is at offset {:#x} of a section that holds {} bytes",
                entry.offset,
                sections[entry.section].raw_len()
            ));
        }
    }
    if let Some(dir) = options.imports {
        let Some(section) = sections.get(dir.section) else {
            return Err(write_error!(
                "the import directory names section {}, which the image does not have",
                dir.section
            ));
        };
        if dir.offset as usize + dir.size as usize > section.raw_len() {
            return Err(write_error!(
                "the import directory at offset {:#x} with {} bytes runs past the {} bytes of {}",
                dir.offset,
                dir.size,
                section.raw_len(),
                String::from_utf8_lossy(&section.name)
            ));
        }
    }
    // The other directories the header will name are checked the same way:
    // an entry that runs past its section would make the image lie.
    for (index, dir) in &options.directories {
        if *index >= IMAGE_NUMBEROF_DIRECTORY_ENTRIES as u32 {
            return Err(write_error!(
                "data directory {} is past the {} the header holds",
                index,
                IMAGE_NUMBEROF_DIRECTORY_ENTRIES
            ));
        }
        if *index as usize == IMAGE_DIRECTORY_ENTRY_IMPORT {
            return Err(write_error!(
                "the import directory is given twice; use the imports field, not a directory entry"
            ));
        }
        let Some(section) = sections.get(dir.section) else {
            return Err(write_error!(
                "data directory {} names section {}, which the image does not have",
                index,
                dir.section
            ));
        };
        if dir.offset as usize + dir.size as usize > section.raw_len() {
            return Err(write_error!(
                "data directory {} at offset {:#x} with {} bytes runs past the {} bytes of {}",
                index,
                dir.offset,
                dir.size,
                section.raw_len(),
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

    // A section that holds nothing -- no file bytes and no zero-filled
    // extent -- has no header: `link.exe` leaves an empty `.bss` out of the
    // table, and a `VirtualSize` of zero in a header is refused outright by
    // the loader (measured: such an image fails to start with
    // ERROR_BAD_EXE_FORMAT). It keeps an rva all the same, which is where
    // the symbols placed in it resolve to -- addresses of size zero, the
    // ones a `rustc` size-zero static is pointed at (段階 FIELD-2).
    let table_len = sections.iter().filter(|section| section.virtual_len() > 0).count();
    let headers_len = DOS_STUB_SIZE
        + 4
        + size_of::<FileHeader>()
        + size_of::<OptionalHeader64>()
        + table_len * size_of::<SectionHeader>();
    let size_of_headers = align_to(headers_len as u64, options.file_alignment as u64) as u32;

    // Walk the image twice: once to place the sections in both address
    // spaces, once to write.
    //
    // The file holds the headers first, and a section's bytes start after
    // them -- not merely after one file-alignment block. The section table
    // grows with the number of sections, and a link with the CRT fills
    // fourteen or more entries, so a first section placed at
    // `FileAlignment` would be written over the table's own tail and the
    // image would describe itself wrongly.
    let mut rva = options.section_alignment;
    let mut offset = size_of_headers;
    for section in sections.iter_mut() {
        section.rva = rva;
        // A section with no bytes in the file has no place in the file: its
        // whole extent is the zero-filled tail the loader provides.
        section.file_offset = if section.raw_len() == 0 { 0 } else { offset };
        rva = align_to(rva as u64 + section.virtual_len() as u64, options.section_alignment as u64)
            as u32;
        offset = align_to(offset as u64 + section.raw_len() as u64, options.file_alignment as u64)
            as u32;
    }
    let size_of_image = align_to(rva as u64, options.section_alignment as u64) as u32;
    let file_len = offset as usize;

    // The entry point can only be named once the sections have RVAs.
    // A DLL without one -- no `/ENTRY:` and no startup routine in the link --
    // keeps the field zero, which is the loader's spelling of "nothing to
    // start" (段階 FIELD-1A).
    let entry_rva = options.entry.map_or(0, |entry| sections[entry.section].rva + entry.offset);

    Ok(Layout { entry_rva, size_of_image, size_of_headers, file_len })
}

/// Serializes the headers and the contents of the already-placed sections.
pub fn write(options: &Options, layout: &Layout, sections: &[OutputSection]) -> Vec<u8> {
    let mut out = vec![0u8; layout.file_len];
    write_into(options, layout, sections, &mut out);
    out
}

/// Serializes the headers and section contents directly into a pre-sized,
/// output buffer. Deferred prefixes retain their existing bytes.
pub fn write_into(options: &Options, layout: &Layout, sections: &[OutputSection], out: &mut [u8]) {
    assert_eq!(out.len(), layout.file_len);
    let mut code_size = 0u64;
    let mut init_size = 0u64;
    let mut base_of_code = 0u32;
    for section in sections.iter() {
        let ch = section.characteristics;
        let aligned = align_to(section.raw_len() as u64, options.file_alignment as u64);
        if ch & IMAGE_SCN_CNT_CODE != 0 {
            code_size += aligned;
            if base_of_code == 0 {
                base_of_code = section.rva;
            }
        } else if ch & IMAGE_SCN_CNT_INITIALIZED_DATA != 0 {
            init_size += aligned;
        }
    }

    out[..layout.size_of_headers as usize].fill(0);

    // The DOS stub: the loader only needs `MZ` and e_lfanew, the offset of
    // the COFF headers. The bytes between are the little program that says the
    // image cannot run under MS-DOS, which is what `lld-link` and `link.exe`
    // put there -- and it is why their e_lfanew reads 120 rather than 64.
    out[..2].copy_from_slice(b"MZ");
    // The remaining MS-DOS header fields carry the values `lld-link` states, so
    // its first 120 bytes and ours match exactly (measured byte by byte: the
    // four fields at 0x02, 0x04, 0x08 and 0x18 were the only difference).
    out[0x02..0x04].copy_from_slice(&0x78u16.to_le_bytes()); // e_cblp
    out[0x04..0x06].copy_from_slice(&1u16.to_le_bytes()); // e_cp
    out[0x08..0x0a].copy_from_slice(&4u16.to_le_bytes()); // e_minalloc
    out[0x18..0x1a].copy_from_slice(&0x40u16.to_le_bytes()); // e_lfarlc
    out[0x3c..0x40].copy_from_slice(&(DOS_STUB_SIZE as u32).to_le_bytes());
    out[64..64 + DOS_STUB_PROGRAM.len()].copy_from_slice(&DOS_STUB_PROGRAM);

    let at = DOS_STUB_SIZE;
    out[at..at + 4].copy_from_slice(b"PE\0\0");

    let file = FileHeader {
        machine: U16::new(options.machine),
        number_of_sections: U16::new(
            sections.iter().filter(|section| section.virtual_len() > 0).count() as u16,
        ),
        time_date_stamp: U32::new(options.timestamp),
        pointer_to_symbol_table: U32::new(0),
        number_of_symbols: U32::new(0),
        size_of_optional_header: U16::new(size_of::<OptionalHeader64>() as u16),
        characteristics: U16::new(
            IMAGE_FILE_EXECUTABLE_IMAGE
                | IMAGE_FILE_LARGE_ADDRESS_AWARE
                | if options.is_dll { IMAGE_FILE_DLL } else { 0 }
                | if options.is_fixed { IMAGE_FILE_RELOCS_STRIPPED } else { 0 }
                | if options.up_system_only { IMAGE_FILE_UP_SYSTEM_ONLY } else { 0 },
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
    for (index, dir) in &options.directories {
        directories[*index as usize] = DataDirectory {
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
        major_operating_system_version: U16::new(options.operating_system_version.0),
        minor_operating_system_version: U16::new(options.operating_system_version.1),
        major_image_version: U16::new(0),
        minor_image_version: U16::new(0),
        major_subsystem_version: U16::new(options.subsystem_version.0),
        minor_subsystem_version: U16::new(options.subsystem_version.1),
        size_of_image: U32::new(layout.size_of_image),
        size_of_headers: U32::new(layout.size_of_headers),
        subsystem: U16::new(options.subsystem),
        dll_characteristics: U16::new(
            if options.nx_compat { IMAGE_DLLCHARACTERISTICS_NX_COMPAT } else { 0 }
                | if options.wdm_driver { IMAGE_DLLCHARACTERISTICS_WDM_DRIVER } else { 0 }
                | if options.guard_cf { IMAGE_DLLCHARACTERISTICS_GUARD_CF } else { 0 }
                | IMAGE_DLLCHARACTERISTICS_TERMINAL_SERVER_AWARE
                | IMAGE_DLLCHARACTERISTICS_HIGH_ENTROPY_VA
                | if !options.is_fixed && options.dynamic_base {
                    IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE
                } else {
                    0
                },
        ),
        size_of_stack_reserve: U64::new(options.stack_reserve),
        size_of_stack_commit: U64::new(options.stack_commit),
        size_of_heap_reserve: U64::new(options.heap_reserve),
        size_of_heap_commit: U64::new(options.heap_commit),
        number_of_rva_and_sizes: U32::new(IMAGE_NUMBEROF_DIRECTORY_ENTRIES as u32),
        data_directories: directories,
        ..Default::default()
    };
    optional.write(&mut out[at + 24..]);

    let mut at = at + 4 + size_of::<FileHeader>() + size_of::<OptionalHeader64>();
    for section in sections.iter() {
        // Empty groups get no row in the table, matching the `NumberOfSections`
        // the header declares (段階 FIELD-2).
        if section.virtual_len() == 0 {
            continue;
        }
        let mut hdr = SectionHeader {
            name: [0; 8],
            virtual_size: U32::new(section.virtual_len() as u32),
            virtual_address: U32::new(section.rva),
            size_of_raw_data: U32::new(align_to(
                section.raw_len() as u64,
                options.file_alignment as u64,
            ) as u32),
            pointer_to_raw_data: U32::new(section.file_offset),
            characteristics: U32::new(section.characteristics),
            ..Default::default()
        };
        // PE image section headers hold an 8-byte name without a COFF string table;
        // `lld-link` and `link.exe` truncate longer names to 8 bytes while keeping
        // distinct long-named sections separate.
        let n = section.name.len().min(hdr.name.len());
        hdr.name[..n].copy_from_slice(&section.name[..n]);
        hdr.write(&mut out[at..]);
        at += size_of::<SectionHeader>();
    }
    debug_assert_eq!(
        at,
        DOS_STUB_SIZE
            + 4
            + size_of::<FileHeader>()
            + size_of::<OptionalHeader64>()
            + sections.iter().filter(|s| s.virtual_len() > 0).count() * size_of::<SectionHeader>()
    );
    debug_assert!(at <= layout.size_of_headers as usize);

    // Scatter section contents into disjoint ranges of `out`. When the image
    // is large, split large sections into 2 MiB chunks and copy concurrently.
    let copy_parallel = layout.file_len >= 1024 * 1024
        && std::thread::available_parallelism().map_or(1, |n| n.get()) > 1;
    let mut cursor = layout.size_of_headers as usize;
    let mut rest = &mut out[cursor..];
    let mut jobs: Vec<(&[u8], &mut [u8])> = Vec::new();
    const CHUNK: usize = 2 * 1024 * 1024;
    for section in sections {
        let raw_len = section.raw_len();
        if raw_len == 0 {
            continue;
        }
        let from = section.file_offset as usize;
        let aligned = align_to(raw_len as u64, options.file_alignment as u64) as usize;
        let pad_byte = if section.characteristics & IMAGE_SCN_CNT_CODE != 0 { 0xcc } else { 0 };
        let (gap, after_gap) = rest.split_at_mut(from - cursor);
        gap.fill(0);
        let (sec_buf, after) = after_gap.split_at_mut(aligned);
        rest = after;
        cursor = from + aligned;
        let (body, pad) = sec_buf.split_at_mut(raw_len);
        pad.fill(pad_byte);
        let tail = &mut body[section.deferred_len..];
        if copy_parallel {
            jobs.extend(section.contents.chunks(CHUNK).zip(tail.chunks_mut(CHUNK)));
        } else {
            tail.copy_from_slice(&section.contents);
        }
    }
    rest.fill(0);
    if !jobs.is_empty() {
        std::thread::scope(|scope| {
            let workers = std::thread::available_parallelism().map_or(1, |n| n.get()).min(16);
            let per_worker = jobs.len().div_ceil(workers);
            for batch in jobs.chunks_mut(per_worker) {
                scope.spawn(move || {
                    for (src, dst) in batch {
                        dst.copy_from_slice(src);
                    }
                });
            }
        });
    }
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

    #[test]
    fn write_preserves_deferred_code_and_places_tail_and_padding() {
        let options = options();
        for tail_len in [3, 2 * 1024 * 1024 + 3] {
            let mut section = text_section();
            section.deferred_len = 4;
            section.contents = vec![0xc3; tail_len];
            let mut sections = [section];
            let placement = place(&options, &mut sections).unwrap();
            let mut out = vec![0xa5; placement.file_len];
            write_into(&options, &placement, &sections, &mut out);
            let from = sections[0].file_offset as usize;
            assert_eq!(&out[from..from + 4], &[0xa5; 4]);
            let end = from + 4 + tail_len;
            assert_eq!(&out[from + 4..end], sections[0].contents);
            assert_eq!(&out[end..], vec![0xcc; options.file_alignment as usize - 7]);
        }
    }

    fn options() -> Options {
        Options {
            machine: IMAGE_FILE_MACHINE_AMD64,
            timestamp: 0,
            dynamic_base: true,
            entry: Some(EntryRef { section: 0, offset: 0 }),
            subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
            is_dll: false,
            is_fixed: true,
            up_system_only: false,
            wdm_driver: false,
            nx_compat: true,
            guard_cf: false,
            uninitialized_data: 0,
            image_base: DEFAULT_IMAGE_BASE,
            stack_reserve: DEFAULT_STACK_RESERVE,
            stack_commit: DEFAULT_COMMIT,
            heap_reserve: DEFAULT_STACK_RESERVE,
            heap_commit: DEFAULT_COMMIT,
            section_alignment: DEFAULT_SECTION_ALIGNMENT,
            file_alignment: DEFAULT_FILE_ALIGNMENT,
            operating_system_version: (6, 0),
            subsystem_version: (6, 0),
            imports: None,
            directories: Vec::new(),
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
        let mut bad = opt.clone();
        bad.imports = Some(DirectoryRef { section: 1, offset: 40, size: 40 });
        let err = place(&bad, &mut sections).expect_err("an out-of-range import directory");
        assert!(err.to_string().contains("runs past"), "{err}");
    }

    #[test]
    fn a_section_can_reach_past_the_bytes_the_file_carries() {
        // `.bss`: the loader zeroes what the file does not hold, so a
        // section's virtual extent can pass its bytes, and a section with no
        // bytes at all has no place in the file.
        let mut sections = vec![text_section()];
        let mut bss = OutputSection::new(
            b".bss".to_vec(),
            IMAGE_SCN_CNT_UNINITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
        );
        bss.virtual_extra = 13;
        sections.push(bss);

        let mut opt = options();
        opt.uninitialized_data = 13;
        let layout = place(&opt, &mut sections).unwrap();
        assert_eq!(sections[1].rva, 0x2000);
        assert_eq!(sections[1].file_offset, 0, "a section with no bytes was given a file place");
        assert_eq!(layout.size_of_image, 0x1000 * 3, "the zero-filled extent is part of the image");

        let out = write(&opt, &layout, &sections);
        let lfanew = u32::from_le_bytes([out[0x3c], out[0x3d], out[0x3e], out[0x3f]]) as usize;
        let shdr = record_from_bytes::<SectionHeader>(&out[lfanew + 264 + 40..]);
        assert_eq!(shdr.virtual_size.get(), 13);
        assert_eq!(shdr.size_of_raw_data.get(), 0);
        assert_eq!(shdr.pointer_to_raw_data.get(), 0);
        assert_eq!(shdr.characteristics.get() & IMAGE_SCN_CNT_UNINITIALIZED_DATA, 0x80);

        let optional = record_from_bytes::<OptionalHeader64>(&out[lfanew + 24..]);
        assert_eq!(optional.size_of_uninitialized_data.get(), 13);
        // The file ends after the last byte of real content: two file-aligned
        // blocks, headers and `.text`.
        assert_eq!(out.len(), 0x400);
    }

    #[test]
    fn a_section_table_that_needs_more_than_one_block_keeps_its_place() {
        // The header block grows with the number of sections, and the file's
        // data starts after that block, not after one alignment unit. A CRT
        // link reaches fourteen sections, whose table ends at 888 bytes --
        // past the 512-byte first block -- and writing `.text` there would
        // overwrite the table the image is read through.
        let mut sections: Vec<OutputSection> = (0..14)
            .map(|i| {
                OutputSection::new(
                    format!(".sec{i}").into_bytes(),
                    IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ,
                )
            })
            .collect();
        for section in sections.iter_mut() {
            section.contents = b"contents".to_vec();
        }
        let options = Options { entry: Some(EntryRef { section: 0, offset: 0 }), ..options() };
        let layout = place(&options, &mut sections).unwrap();
        let headers_len = DOS_STUB_SIZE
            + 4
            + size_of::<FileHeader>()
            + size_of::<OptionalHeader64>()
            + sections.len() * size_of::<SectionHeader>();
        assert!(
            layout.size_of_headers as usize >= headers_len,
            "the header block ({:#x}) is smaller than the table it must hold ({headers_len:#x})",
            layout.size_of_headers
        );
        assert_eq!(sections[0].file_offset, layout.size_of_headers);
        for (index, section) in sections.iter().enumerate() {
            assert!(
                section.file_offset >= layout.size_of_headers,
                "section {index} starts inside the headers at {:#x}",
                section.file_offset
            );
            assert!(
                (section.file_offset + section.contents.len() as u32) as usize <= layout.file_len,
                "section {index} runs past the end of the file"
            );
        }

        // The written file still carries every name where the table says it
        // does: reading the image back is what a loader and `llvm-readobj` do.
        let out = write(&options, &layout, &sections);
        let lfanew = u32::from_le_bytes([out[0x3c], out[0x3d], out[0x3e], out[0x3f]]) as usize;
        let table = lfanew + 4 + size_of::<FileHeader>() + size_of::<OptionalHeader64>();
        for (index, section) in sections.iter().enumerate() {
            let at = table + index * size_of::<SectionHeader>();
            assert_eq!(
                &out[at..at + 8],
                &{
                    let mut name = [0u8; 8];
                    name[..section.name.len().min(8)]
                        .copy_from_slice(&section.name[..section.name.len().min(8)]);
                    name
                }[..],
                "section {index}'s name is not where its header is"
            );
        }
        assert_eq!(
            record_from_bytes::<FileHeader>(&out[lfanew + 4..]).number_of_sections.get(),
            14
        );
    }

    #[test]
    fn headers_describe_the_image() {
        let mut sections = vec![text_section()];
        let out = build(&options(), &mut sections).unwrap();

        assert_eq!(&out[..2], b"MZ");
        let lfanew = u32::from_le_bytes([out[0x3c], out[0x3d], out[0x3e], out[0x3f]]) as usize;
        assert_eq!(lfanew, DOS_STUB_SIZE);
        assert_eq!(lfanew, 120, "`lld-link`'s images start the PE header there");
        assert_eq!(u16::from_le_bytes([out[0x02], out[0x03]]), 0x78, "e_cblp, as lld states");
        assert_eq!(u16::from_le_bytes([out[0x04], out[0x05]]), 1, "e_cp, as lld states");
        assert_eq!(u16::from_le_bytes([out[0x08], out[0x09]]), 4, "e_minalloc, as lld states");
        assert_eq!(u16::from_le_bytes([out[0x18], out[0x19]]), 0x40, "e_lfarlc, as lld states");
        assert_eq!(
            &out[64 + 14..64 + 54],
            b"This program cannot be run in DOS mode.$",
            "the message the stub program prints"
        );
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
    fn long_section_names_are_truncated_to_eight_bytes_and_stay_separate() {
        let names = [b"flags_help_cold".as_slice(), b"protected_memory", b"protected_other"];
        let mut sections = vec![text_section()];
        sections[0].name = names[0].to_vec();
        for name in &names[1..] {
            let mut section = OutputSection::new(
                name.to_vec(),
                IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE,
            );
            section.contents = vec![1, 0, 0, 0];
            sections.push(section);
        }
        let out = build(&options(), &mut sections).unwrap();
        let header = record_from_bytes::<FileHeader>(&out[DOS_STUB_SIZE + 4..]);
        assert_eq!(header.number_of_sections.get(), 3);
        let table = DOS_STUB_SIZE + 4 + size_of::<FileHeader>() + size_of::<OptionalHeader64>();
        for (index, expected) in [b"flags_he", b"protecte", b"protecte"].iter().enumerate() {
            assert_eq!(sections[index].name, names[index]);
            let header = record_from_bytes::<SectionHeader>(
                &out[table + index * size_of::<SectionHeader>()..],
            );
            assert_eq!(&header.name, *expected);
        }
    }

    #[test]
    fn an_unexpressible_layout_is_refused() {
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
        opt.entry = Some(EntryRef { section: 7, offset: 0 });
        let err = build(&opt, &mut sections).expect_err("an entry outside the image was written");
        assert!(err.to_string().contains("which the image does not have"), "{err}");

        let mut opt = options();
        opt.entry = Some(EntryRef { section: 0, offset: 999 });
        let err = build(&opt, &mut sections).expect_err("an entry past a section was written");
        assert!(err.to_string().contains("that holds 6 bytes"), "{err}");
    }

    #[test]
    fn up_system_only_sets_file_header_characteristic_bit() {
        for (is_dll, is_fixed, up_only, expected) in [
            (false, true, false, 0x0023u16),
            (false, true, true, 0x4023u16),
            (false, false, true, 0x4022u16),
            (true, false, false, 0x2022u16),
            (true, false, true, 0x6022u16),
        ] {
            let mut sections = vec![text_section()];
            let mut opt = options();
            opt.is_dll = is_dll;
            opt.is_fixed = is_fixed;
            opt.up_system_only = up_only;
            let out = build(&opt, &mut sections).unwrap();
            let file = record_from_bytes::<FileHeader>(&out[DOS_STUB_SIZE + 4..]);
            assert_eq!(
                file.characteristics.get(),
                expected,
                "is_dll={is_dll} is_fixed={is_fixed} up_only={up_only}"
            );
        }
    }

    #[test]
    fn wdm_driver_sets_dll_characteristic_bit() {
        for (wdm, up_only, is_fixed, expect_fc, expect_dc_bit) in [
            (false, false, true, 0x0023u16, 0u16),
            (true, false, true, 0x0023u16, IMAGE_DLLCHARACTERISTICS_WDM_DRIVER),
            (true, true, true, 0x4023u16, IMAGE_DLLCHARACTERISTICS_WDM_DRIVER),
            (true, true, false, 0x4022u16, IMAGE_DLLCHARACTERISTICS_WDM_DRIVER),
        ] {
            let mut sections = vec![text_section()];
            let mut opt = options();
            opt.subsystem = IMAGE_SUBSYSTEM_NATIVE;
            opt.is_fixed = is_fixed;
            opt.up_system_only = up_only;
            opt.wdm_driver = wdm;
            let out = build(&opt, &mut sections).unwrap();
            let file = record_from_bytes::<FileHeader>(&out[DOS_STUB_SIZE + 4..]);
            let optional = record_from_bytes::<OptionalHeader64>(
                &out[DOS_STUB_SIZE + 4 + size_of::<FileHeader>()..],
            );
            assert_eq!(file.characteristics.get(), expect_fc);
            assert_eq!(
                optional.dll_characteristics.get() & IMAGE_DLLCHARACTERISTICS_WDM_DRIVER,
                expect_dc_bit
            );
        }
    }
}
