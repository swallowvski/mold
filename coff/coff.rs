//! PE/COFF file format definitions: the fixed-layout records of an object
//! file, and the byte order they are read and written in.
//!
//! PE is little-endian whatever the host, so its integer fields are the
//! byte-backed [`U16`], [`U32`], [`U64`] and [`I16`], which read and write
//! little-endian at any alignment -- as the ELF linker's integers read and
//! write in their target's byte order, and as the Mach-O linker's do. A
//! record therefore has alignment one, and the large tables (sections,
//! symbols, relocations) are viewed in the input rather than copied, which
//! keeps the reader's work proportional to what a link needs from them.

pub use mold_common::record::{FileRecord, record_from_bytes, records_from_bytes};

// The constants are part of the crate's interface: the passes that write
// the image and read auxiliary records name them as the specification does.
pub use crate::consts::*;

/// A little-endian integer, at any alignment.
macro_rules! le_integer {
    ($name:ident, $int:ty) => {
        #[repr(transparent)]
        #[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
        pub struct $name([u8; size_of::<$int>()]);

        impl $name {
            #[inline(always)]
            pub const fn new(value: $int) -> Self {
                Self(value.to_le_bytes())
            }

            #[inline(always)]
            pub const fn get(&self) -> $int {
                <$int>::from_le_bytes(self.0)
            }

            #[inline(always)]
            pub fn set(&mut self, value: $int) {
                self.0 = value.to_le_bytes();
            }
        }

        impl std::fmt::Debug for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                self.get().fmt(f)
            }
        }

        // SAFETY: a transparent wrapper around a byte array.
        unsafe impl FileRecord for $name {}
    };
}

le_integer!(U16, u16);
le_integer!(U32, u32);
le_integer!(U64, u64);
le_integer!(I16, i16);

/// The header of every COFF file: an object file's, and an image's.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct FileHeader {
    pub machine: U16,
    pub number_of_sections: U16,
    pub time_date_stamp: U32,
    pub pointer_to_symbol_table: U32,
    pub number_of_symbols: U32,
    pub size_of_optional_header: U16,
    pub characteristics: U16,
}

// SAFETY: all fields are byte-backed integers, and `repr(C)` inserts no
// padding between fields with alignment one.
unsafe impl FileRecord for FileHeader {}

const _: () = assert!(size_of::<FileHeader>() == 20 && align_of::<FileHeader>() == 1);

/// A section header of an object file, which describes a chunk of code or
/// data and where the file keeps it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SectionHeader {
    pub name: [u8; 8],
    pub virtual_size: U32,
    pub virtual_address: U32,
    pub size_of_raw_data: U32,
    pub pointer_to_raw_data: U32,
    pub pointer_to_relocations: U32,
    pub pointer_to_linenumbers: U32,
    pub number_of_relocations: U16,
    pub number_of_linenumbers: U16,
    pub characteristics: U32,
}

// SAFETY: all fields are bytes or byte-backed integers.
unsafe impl FileRecord for SectionHeader {}

const _: () = assert!(size_of::<SectionHeader>() == 40 && align_of::<SectionHeader>() == 1);

/// A symbol-table record. Its name is either the eight bytes of `name` or,
/// when they are all zero, a NUL-terminated string in the string table at
/// offset `value`. `number_of_aux_symbols` records of this same size follow
/// the record, and their meaning depends on the symbol.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct SymbolRecord {
    pub name: [u8; 8],
    pub value: U32,
    pub section_number: I16,
    pub symbol_type: U16,
    pub storage_class: u8,
    pub number_of_aux_symbols: u8,
}

// SAFETY: all fields are bytes or byte-backed integers.
unsafe impl FileRecord for SymbolRecord {}

const _: () = assert!(size_of::<SymbolRecord>() == 18 && align_of::<SymbolRecord>() == 1);

/// A relocation record: where in a section to patch, which symbol to patch
/// it with, and how. AMD64 has no addend field for `REL32` and friends, so
/// the number already stored at the site is the addend.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct Relocation {
    pub virtual_address: U32,
    pub symbol_table_index: U32,
    pub symbol_type: U16,
}

// SAFETY: all fields are byte-backed integers.
unsafe impl FileRecord for Relocation {}

const _: () = assert!(size_of::<Relocation>() == 10 && align_of::<Relocation>() == 1);

/// One of the sixteen data directories of an optional header: where in the
/// image a table lives and how large it is. All zero until the backend
/// writes imports, base relocations, unwind info or debug data.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct DataDirectory {
    pub virtual_address: U32,
    pub size: U32,
}

// SAFETY: all fields are byte-backed integers.
unsafe impl FileRecord for DataDirectory {}

const _: () = assert!(size_of::<DataDirectory>() == 8 && align_of::<DataDirectory>() == 1);

/// The optional header of a PE32+ image: the fields Windows' loader reads
/// to map the image, followed by the data directories.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct OptionalHeader64 {
    pub magic: U16,
    pub major_linker_version: u8,
    pub minor_linker_version: u8,
    pub size_of_code: U32,
    pub size_of_initialized_data: U32,
    pub size_of_uninitialized_data: U32,
    pub address_of_entry_point: U32,
    pub base_of_code: U32,
    pub image_base: U64,
    pub section_alignment: U32,
    pub file_alignment: U32,
    pub major_operating_system_version: U16,
    pub minor_operating_system_version: U16,
    pub major_image_version: U16,
    pub minor_image_version: U16,
    pub major_subsystem_version: U16,
    pub minor_subsystem_version: U16,
    pub win32_version_value: U32,
    pub size_of_image: U32,
    pub size_of_headers: U32,
    pub check_sum: U32,
    pub subsystem: U16,
    pub dll_characteristics: U16,
    pub size_of_stack_reserve: U64,
    pub size_of_stack_commit: U64,
    pub size_of_heap_reserve: U64,
    pub size_of_heap_commit: U64,
    pub loader_flags: U32,
    pub number_of_rva_and_sizes: U32,
    pub data_directories: [DataDirectory; IMAGE_NUMBEROF_DIRECTORY_ENTRIES],
}

// SAFETY: all fields are bytes or byte-backed integers.
unsafe impl FileRecord for OptionalHeader64 {}

const _: () = assert!(size_of::<OptionalHeader64>() == 240 && align_of::<OptionalHeader64>() == 1);

/// The bytes of an eight-byte, NUL-padded section or symbol name, with the
/// padding dropped.
pub fn padded_name(name: &[u8; 8]) -> &[u8] {
    let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    &name[..len]
}

/// The alignment a section header asks for, in bytes. An unset or reserved
/// selection field means the target's default, which is 16 for AMD64.
pub fn section_alignment(characteristics: u32) -> usize {
    let selection = (characteristics & IMAGE_SCN_ALIGN_MASK) >> IMAGE_SCN_ALIGN_SHIFT;
    if selection == 0 { 16 } else { 1 << (selection - 1) }
}
