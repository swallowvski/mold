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
//! Stage 1 covers a link that `lld-link` can be checked against: plain
//! AMD64 COFF objects, `.text` sections, cross-object external symbols and
//! `IMAGE_REL_AMD64_REL32`, and a console PE32+ executable at a fixed base.
//! Import libraries, the IAT, COMDAT selection, x64 unwind info, base
//! relocations and PDB output come in later stages, so this crate parses
//! their records enough to ignore them without rejecting them.

pub mod coff;
mod consts;
pub mod reader;
pub mod relocate;
pub mod writer;
