//! The constants of the PE/COFF format, named as Microsoft's headers name
//! them so that the specification (see the "PE Format" article on
//! learn.microsoft.com) and this code can be read side by side. Only the
//! parts the COFF backend reads and writes so far are listed; unknown values
//! in the input are reported rather than silently accepted.

pub const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
pub const IMAGE_FILE_MACHINE_I386: u16 = 0x14c;
pub const IMAGE_FILE_MACHINE_ARM64: u16 = 0xaa64;

// The Characteristics field of a file header.
pub const IMAGE_FILE_RELOCS_STRIPPED: u16 = 0x0001;
pub const IMAGE_FILE_EXECUTABLE_IMAGE: u16 = 0x0002;
pub const IMAGE_FILE_LARGE_ADDRESS_AWARE: u16 = 0x0020;
pub const IMAGE_FILE_BYTES_REVERSED_LO: u16 = 0x0080;
pub const IMAGE_FILE_32BIT_MACHINE: u16 = 0x0100;
pub const IMAGE_FILE_DEBUG_STRIPPED: u16 = 0x0200;
/// Set on the members of an import library: they name imported symbols but
/// hold no code or data for a link to place.
pub const IMAGE_FILE_LIBRARY: u16 = 0x2000;
/// An import library's member has this where an object file has its section
/// count. Microsoft's tools and LLVM's reader both identify a member by it;
/// the `IMAGE_FILE_LIBRARY` characteristic is not reliable on its own, and
/// real SDK libraries (`kernel32.lib` among them) do not set it per member.
pub const IMAGE_LIBRARY_MEMBER_SECTIONS: u16 = 0xffff;
pub const IMAGE_FILE_BYTES_REVERSED_HI: u16 = 0x8000;

// The Characteristics field of a section header.
pub const IMAGE_SCN_CNT_UNINITIALIZED_DATA: u32 = 0x0000_0080;
pub const IMAGE_SCN_LNK_INFO: u32 = 0x0000_0200;
pub const IMAGE_SCN_LNK_REMOVE: u32 = 0x0000_0800;
pub const IMAGE_SCN_LNK_COMDAT: u32 = 0x0000_1000;
pub const IMAGE_SCN_GPREL: u32 = 0x0000_8000;
pub const IMAGE_SCN_MEM_FARDATA: u32 = 0x0000_8000;
pub const IMAGE_SCN_CNT_CODE: u32 = 0x0000_0020;
pub const IMAGE_SCN_CNT_INITIALIZED_DATA: u32 = 0x0000_0040;
pub const IMAGE_SCN_ALIGN_1BYTES: u32 = 0x0010_0000;
pub const IMAGE_SCN_ALIGN_16BYTES: u32 = 0x0050_0000;
pub const IMAGE_SCN_ALIGN_MASK: u32 = 0x00f0_0000;
pub const IMAGE_SCN_ALIGN_SHIFT: u32 = 20;
pub const IMAGE_SCN_LNK_NRELOC_OVFL: u32 = 0x0100_0000;
pub const IMAGE_SCN_MEM_DISCARDABLE: u32 = 0x0200_0000;
pub const IMAGE_SCN_MEM_NOT_CACHED: u32 = 0x0400_0000;
pub const IMAGE_SCN_MEM_NOT_PAGED: u32 = 0x0800_0000;
pub const IMAGE_SCN_MEM_SHARED: u32 = 0x1000_0000;
pub const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
pub const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
pub const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;

// The SectionNumber field of a symbol record.
pub const IMAGE_SYM_UNDEFINED: i16 = 0;
pub const IMAGE_SYM_ABSOLUTE: i16 = -1;
pub const IMAGE_SYM_DEBUG: i16 = -2;

// The StorageClass field of a symbol record.
pub const IMAGE_SYM_CLASS_EXTERNAL_DEFINITION: u8 = 1;
pub const IMAGE_SYM_CLASS_EXTERNAL: u8 = 2;
pub const IMAGE_SYM_CLASS_STATIC: u8 = 3;
pub const IMAGE_SYM_CLASS_LABEL: u8 = 6;
pub const IMAGE_SYM_CLASS_WEAK_EXTERNAL: u8 = 107;

// The Type field of a relocation record, for AMD64.
pub const IMAGE_REL_AMD64_ABSOLUTE: u16 = 0x0000;
pub const IMAGE_REL_AMD64_ADDR64: u16 = 0x0001;
pub const IMAGE_REL_AMD64_ADDR32: u16 = 0x0002;
pub const IMAGE_REL_AMD64_ADDR32NB: u16 = 0x0003;
pub const IMAGE_REL_AMD64_REL32: u16 = 0x0004;
pub const IMAGE_REL_AMD64_REL32_1: u16 = 0x0005;
pub const IMAGE_REL_AMD64_REL32_2: u16 = 0x0006;
pub const IMAGE_REL_AMD64_REL32_3: u16 = 0x0007;
pub const IMAGE_REL_AMD64_REL32_4: u16 = 0x0008;
pub const IMAGE_REL_AMD64_REL32_5: u16 = 0x0009;
pub const IMAGE_REL_AMD64_SECTION: u16 = 0x000a;
pub const IMAGE_REL_AMD64_SECREL: u16 = 0x000b;
pub const IMAGE_REL_AMD64_SECREL7: u16 = 0x000c;
pub const IMAGE_REL_AMD64_TOKEN: u16 = 0x000d;
pub const IMAGE_REL_AMD64_SREL32: u16 = 0x000e;
pub const IMAGE_REL_AMD64_PAIR: u16 = 0x000f;
pub const IMAGE_REL_AMD64_SSPAN32: u16 = 0x0010;

/// The data-directory entry that points at the import directory table.
pub const IMAGE_DIRECTORY_ENTRY_IMPORT: usize = 1;

// The Subsystem field of an optional header.
pub const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
pub const IMAGE_SUBSYSTEM_WINDOWS_CUI: u16 = 3;

// The DllCharacteristics field of an optional header.
pub const IMAGE_DLLCHARACTERISTICS_HIGH_ENTROPY_VA: u16 = 0x0020;
pub const IMAGE_DLLCHARACTERISTICS_DYNAMIC_BASE: u16 = 0x0040;
pub const IMAGE_DLLCHARACTERISTICS_NX_COMPAT: u16 = 0x0100;
pub const IMAGE_DLLCHARACTERISTICS_TERMINAL_SERVER_AWARE: u16 = 0x8000;

/// The number of data directories an optional header holds.
pub const IMAGE_NUMBEROF_DIRECTORY_ENTRIES: usize = 16;

/// The size of the DOS stub we write: enough for the `MZ` signature and the
/// `e_lfanew` field that points at the COFF headers.
pub const DOS_STUB_SIZE: usize = 64;

/// The default base of an AMD64 image, and the alignment the format asks an
/// image to keep: sections at page boundaries, data at file-block
/// boundaries.
pub const DEFAULT_IMAGE_BASE: u64 = 0x1_4000_0000;
pub const DEFAULT_SECTION_ALIGNMENT: u32 = 4096;
pub const DEFAULT_FILE_ALIGNMENT: u32 = 512;

// The auxiliary records of a section definition, in the `Selection` field.
pub const IMAGE_COMDAT_SELECT_NODUPLICATES: u8 = 1;
pub const IMAGE_COMDAT_SELECT_ANY: u8 = 2;
pub const IMAGE_COMDAT_SELECT_SAME_SIZE: u8 = 3;
pub const IMAGE_COMDAT_SELECT_EXACT_MATCH: u8 = 4;
pub const IMAGE_COMDAT_SELECT_ASSOCIATIVE: u8 = 5;

// The four directories of an import library's member header, as an array of
// u16 counts; the member is named `/4` for its symbol-table offset.
pub const IMPORT_LIBRARY_HEADERS: u16 = 0xffff;

// A machine type, as it reads in a message.
pub fn machine_name(machine: u16) -> Option<&'static str> {
    match machine {
        IMAGE_FILE_MACHINE_AMD64 => Some("AMD64"),
        IMAGE_FILE_MACHINE_I386 => Some("i386"),
        IMAGE_FILE_MACHINE_ARM64 => Some("ARM64"),
        _ => None,
    }
}
