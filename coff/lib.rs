//! A PE/COFF linker for Windows AMD64 executables and DLLs.
//!
//! [`driver`] runs the link. `cmdline` parses options, `input_files` and
//! `archive_selection` load COFF objects and library members, and `symbols`
//! resolves names. `layout` places sections, and `passes` applies relocations.
//! `writer`, `implib`, and `debug` prepare the PE image, import library, and PDB.
//! On Windows, `daemon` handles persistent link requests. The backend shares
//! diagnostics and other format-independent code through `mold-common`.

pub mod archive;
pub(crate) mod archive_selection;
pub(crate) mod cache;
pub(crate) mod cmdline;
pub mod coff;
pub mod comdat;
mod consts;
pub(crate) mod context;
#[cfg(windows)]
pub(crate) mod daemon;
pub(crate) mod debug;
pub(crate) mod directives;
pub mod driver;
pub(crate) mod exports;
pub(crate) mod file_io;
pub(crate) mod fork_exit;
pub(crate) mod gc_sections;
pub(crate) mod guard;
pub(crate) mod hash;
pub(crate) mod icf;
pub mod implib;
pub mod import;
pub(crate) mod import_tables;
pub(crate) mod incremental;
pub(crate) mod input_files;
pub(crate) mod layout;
pub(crate) mod mapfile;
pub(crate) mod parallel;
pub(crate) mod passes;
pub mod pdb;
pub mod reader;
pub mod relocate;
pub mod resource;
pub(crate) mod simd_scan;
pub(crate) mod symbols;
pub mod writer;
