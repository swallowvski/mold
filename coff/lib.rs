//! The COFF/PE linker backend: it links AMD64 COFF objects into PE32+
//! images, the format Windows runs.
//!
//! It stands beside `elf/` and `macho/` and shares `common/`, which holds
//! the machinery that makes mold fast and that knows nothing about object
//! file formats: memory-mapped inputs, the parallel job runner, the striped
//! concurrent map, the output-file writer and the diagnostics. What is
//! specific to PE/COFF -- reading object records, resolving external
//! symbols across objects, laying out sections into RVA space, applying
//! relocations, and writing the image -- lives here.
//!
//! Stage 1 covered a link `lld-link` can be checked against: plain AMD64
//! COFF objects, `.text` sections, cross-object external symbols and
//! `IMAGE_REL_AMD64_REL32`, and a console PE32+ executable at a fixed base.
//! Stage 2 adds the inputs a Windows build really names: `.lib` files, which
//! are archives (`archive.rs`), the import libraries among them and the
//! import address table they imply (`import.rs`), the default libraries an
//! object or an archive asks for by name, and COMDAT groups, where several
//! objects carry a copy of the same thing and one is kept (`comdat.rs`).
//! What is still to come -- weak externals and `/ALTERNATENAME`, x64 unwind
//! output, base relocations and PDB -- is parsed enough to ignore it without
//! rejecting it, or refused by name.

pub mod archive;
pub mod coff;
pub mod comdat;
mod consts;
pub mod import;
pub mod pdb;
pub mod reader;
pub mod relocate;
pub mod writer;
