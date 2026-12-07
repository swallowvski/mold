//! Inputs, output sections, and placements for a link in progress.

use std::sync::Arc;

use crate::hash::FastMap;
use crate::input_files::Input;
use crate::symbols::{Definition, SymbolTable};
use crate::{comdat, writer};

/// A link in progress: the input objects, the output sections taking their
/// contents, and where each input section came to rest.
pub(crate) struct Link<'a> {
    pub(crate) inputs: Vec<Input<'a>>,
    pub(crate) sym_table: Arc<SymbolTable<'a>>,
    pub(crate) comdats: Vec<Vec<Option<comdat::Comdat<'a>>>>,
    pub(crate) sections: Vec<writer::OutputSection>,
    /// `placed[object][section]` is the output section the input section was
    /// appended to and its offset there, or None when the section holds no
    /// bytes (.bss and the empty .data an assembler emits).
    pub(crate) placed: Vec<Vec<Option<(usize, usize)>>>,
    /// Leading alignment padding owned by each initialized input section.
    pub(crate) piece_pad: Vec<Vec<(u32, u8)>>,
    /// Initialized pieces ordered by offset within each output section.
    pub(crate) section_pieces: Vec<Vec<(usize, usize, usize)>>,
    pub(crate) uninitialized_data: u32,
    /// Where each common definition came to rest: a name to the room it was
    /// given in the image's uninitialized section. A common occupies memory and
    /// stores no bytes in the file, so it is placed apart from the input
    /// sections (段階2-DUPLIB5).
    pub(crate) commons: FastMap<&'a [u8], Definition>,
    /// Where the linker's own debug chunk landed: the output section and the
    /// offset of its directory entry there. `lld-link` puts these bytes ahead
    /// of the input pieces, so the pieces are aligned against them (段階4-B-MISC).
    pub(crate) misc_chunk: Option<(usize, usize)>,
    /// Names `/OPT:ICF` folded away: each dropped copy's group key, and the
    /// survivor it gave its place to. A reference that still asks the folded
    /// name is answered at the survivor -- `lld-link`'s own map lists the
    /// folded `?mirror@@YAHXZ` at the address of the `?twin@@YAHXZ` that took
    /// it over (段階4-ICF1).
    pub(crate) folded: FastMap<&'a [u8], (usize, usize)>,
    /// File-local identities of all ICF copies, including static leaders.
    pub(crate) folded_sections: FastMap<(usize, usize), (usize, usize)>,
    /// The names a folded head section answered by, the survivor's place
    /// `(input, section)` that took them over, and the input the copy came
    /// from -- for `/MAP`, which as `lld-link`'s own map lists the folded
    /// name at the survivor's address as a public of its own, naming the
    /// losing object as its origin (段階MAP-FOLD, measured: one line each,
    /// `0001:00000030 ?mirror@@YAHXZ … b.obj`, survivor listed first).
    pub(crate) fold_rows: Vec<(usize, usize, String, String)>,
}
