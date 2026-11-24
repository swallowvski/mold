//! `mold-link`: mold's COFF/PE linker on the command line.
//!
//! It speaks the `link.exe` spelling of the options stage 1 needs --
//! `/MACHINE:X64`, `/SUBSYSTEM:CONSOLE`, `/ENTRY:<symbol>`, `/NODEFAULTLIB`,
//! `/FIXED`, `/OUT:<file>` and the object files named after them -- so a
//! build system can switch to it by naming a different linker. An option
//! that is not implemented is refused by name with the stage that will
//! implement it, rather than quietly ignored: a linker that accepts more
//! than it can do produces images that fail at run time, not link time.
//!
//! The pipeline is the one the ELF and Mach-O linkers use, in the same
//! order: read and parse the inputs, resolve names, place the sections,
//! then apply relocations and write the image. Stage 1 does the first, the
//! last of these, and just enough of the second and third to link two
//! objects and run the result, single-threaded and measured before being
//! made parallel.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;

use mold_coff::archive;
use mold_coff::coff::*;
use mold_coff::import;
use mold_coff::{reader, relocate, writer};
use mold_common::bits::align_to;
use mold_common::fatal;
use mold_common::mapped_file::MappedFile;
use mold_common::out;
use mold_common::output_file::OutputFile;

/// The options stage 1 understands.
#[derive(Debug)]
struct Args {
    output: PathBuf,
    entry: Option<String>,
    subsystem: u16,
    is_fixed: bool,
    inputs: Vec<PathBuf>,
}

/// One input object, with the name to quote in diagnostics.
struct Input<'a> {
    name: String,
    object: reader::Object<'a>,
}

/// A link in progress: the input objects, the output sections taking their
/// contents, and where each input section came to rest.
struct Link<'a> {
    inputs: Vec<Input<'a>>,
    sections: Vec<writer::OutputSection>,
    /// `placed[object][section]` is the output section the input section was
    /// appended to and its offset there, or None when the section holds no
    /// bytes (.bss and the empty .data an assembler emits).
    placed: Vec<Vec<Option<(usize, usize)>>>,
    uninitialized_data: u32,
}

/// What the command line asked for: a link, or a message to print and be
/// done. The second is a result rather than an exit so that it stays
/// testable.
#[derive(Debug)]
enum Command {
    Link(Args),
    Report(String),
}

/// What `mold-link` takes, and what it does not do yet. A user of
/// `link.exe` should learn the difference here, not by trial and error.
fn usage() -> String {
    [
        &format!("mold-link {}: mold's COFF/PE linker\n\n", env!("CARGO_PKG_VERSION"))[..],
        "usage: mold-link /OUT:<file> /ENTRY:<symbol> [/MACHINE:X64]\n",
        "               [/SUBSYSTEM:CONSOLE|WINDOWS] [/NODEFAULTLIB]\n",
        "               [/FIXED[:YES|:NO]] [/NOLOGO] <objects and .lib files...>\n\n",
        "Links AMD64 COFF objects into a PE32+ image. A static .lib is read as\n",
        "an archive and only the members a link needs are taken from it; an\n",
        "import library's names are answered with an import address table.\n\n",
        "Not implemented yet: /DEFAULTLIB and the .drectve sections that imply\n",
        "it, response files (@file), ASLR and base relocations (/FIXED:NO),\n",
        "COMDAT selection, unwind info, exports and PDB output. Options\n",
        "outside that range are refused by name; see COFF_PROGRESS.md for the\n",
        "stage plan.\n",
    ]
    .join("")
}

fn version() -> String {
    match mold_common::GIT_HASH {
        Some(hash) => format!("mold-link {} ({hash})", env!("CARGO_PKG_VERSION")),
        None => format!("mold-link {}", env!("CARGO_PKG_VERSION")),
    }
}

fn main() {
    mold_common::error::install_panic_hook();
    let args = match parse_args(std::env::args_os().skip(1)) {
        Ok(Command::Report(text)) => {
            out!("{text}");
            mold_common::error::exit_after_cleanup(0);
        }
        Ok(Command::Link(args)) => args,
        Err(err) => fatal!("{err}"),
    };
    let (mut inputs, mut libraries) = read_inputs(&args.inputs);
    let entry_name = args.entry.clone().unwrap_or_default();
    let imports = select_members(&mut inputs, &mut libraries, &entry_name);
    let mut link = layout(inputs);
    let definitions = collect_definitions(&link);

    // The import tables and the thunks that answer a plain name are part of
    // the image's sections, so they are appended before anything is placed.
    let placed = place_imports(&mut link, &imports);
    let import_defs = placed.as_ref().map(|p| p.definitions.clone()).unwrap_or_default();
    let entry = entry_ref(&link, &import_defs, &entry_name);

    let options = writer::Options {
        machine: IMAGE_FILE_MACHINE_AMD64,
        entry,
        subsystem: args.subsystem,
        is_fixed: args.is_fixed,
        uninitialized_data: link.uninitialized_data,
        image_base: DEFAULT_IMAGE_BASE,
        section_alignment: DEFAULT_SECTION_ALIGNMENT,
        file_alignment: DEFAULT_FILE_ALIGNMENT,
        imports: placed.as_ref().map(|p| p.directory),
    };
    let mut sections = std::mem::take(&mut link.sections);

    // Place, relocate, write. A relocation is a distance between addresses
    // the placement fixes, so the sites can only be computed in between.
    let placement = match writer::place(&options, &mut sections) {
        Ok(placement) => placement,
        Err(err) => fatal!("mold-link: {err}"),
    };
    // The import tables name each other, and a thunk jumps through a slot,
    // so those numbers can only be written once the placement is known.
    if let Some(placed) = &placed {
        patch_imports(&mut sections, placed);
    }
    apply_relocations(&link, &definitions, &import_defs, &mut sections);
    let image = writer::write(&options, &placement, &sections);

    // The image is complete before anything is written, and
    // OutputFile renames a temporary into place, so a failed link leaves
    // the previous output alone.
    let mut out = OutputFile::open(&args.output, image.len() as u64, 0o755, false, false);
    out.buf().copy_from_slice(&image);
    out.close();
}

/// Reads `link.exe`-style options. Names are case-insensitive, as in the
/// original, and an option's argument follows a `:`; an option given
/// without one is an error rather than a guess at the next word. A problem
/// comes back as the message to print, so these checks are testable without
/// exiting the process, and the driver decides how loudly to report them.
fn parse_args<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut a = Args {
        output: PathBuf::new(),
        entry: None,
        subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
        is_fixed: false,
        inputs: Vec::new(),
    };

    for arg in args {
        let text = match arg.into_string() {
            Ok(text) => text,
            Err(arg) => {
                return Err(format!(
                    "mold-link: {}: stage 1 takes arguments that are valid text",
                    arg.to_string_lossy()
                ));
            }
        };
        if let Some(file) = text.strip_prefix('@') {
            return Err(format!(
                "mold-link: @{file}: response files are read in stage 3, with Cargo support"
            ));
        }
        let Some(rest) = text.strip_prefix('/').or_else(|| text.strip_prefix('-')) else {
            a.inputs.push(PathBuf::from(&text));
            continue;
        };

        let (name, value) = match rest.split_once(':') {
            Some((name, value)) => (name, Some(value)),
            None => (rest, None),
        };
        let name = name.to_ascii_uppercase();
        let need = || match value {
            Some(value) => Ok(value),
            None => Err(format!("mold-link: /{name}: an argument is required")),
        };

        match name.as_str() {
            "OUT" => a.output = PathBuf::from(need()?),
            "ENTRY" => a.entry = Some(need()?.to_owned()),
            "MACHINE" => match need()?.to_ascii_uppercase().as_str() {
                // X64 is what the option says; AMD64 is what the format
                // calls the same thing.
                "X64" | "AMD64" => {}
                other => {
                    return Err(format!("mold-link: /MACHINE:{other}: only X64 images are linked"));
                }
            },
            "SUBSYSTEM" => {
                a.subsystem = match need()?.to_ascii_uppercase().as_str() {
                    "CONSOLE" => IMAGE_SUBSYSTEM_WINDOWS_CUI,
                    "WINDOWS" => IMAGE_SUBSYSTEM_WINDOWS_GUI,
                    other => {
                        return Err(format!(
                            "mold-link: /SUBSYSTEM:{other}: only CONSOLE and WINDOWS are supported"
                        ));
                    }
                };
            }
            // Stage 1 reads no libraries at all, which is what this option
            // asks of a linker.
            "NODEFAULTLIB" => {}
            // `/FIXED` alone fixes the base. `/FIXED:NO` asks for ASLR,
            // which stage 1 cannot write yet, so it is kept as false and
            // the check below says so rather than silently fixing the base.
            "FIXED" => {
                let yes_or_no = value.map(str::to_ascii_uppercase);
                a.is_fixed = match yes_or_no.as_deref() {
                    None | Some("YES") => true,
                    Some("NO") => false,
                    Some(other) => {
                        return Err(format!("mold-link: /FIXED:{other}: YES or NO only"));
                    }
                };
            }
            "NOLOGO" => {}
            // Both spellings users reach for: link.exe's `/HELP` and `/?,
            // and the `--help` and `--version` of every other tool.
            "HELP" | "?" | "H" | "-HELP" | "-?" => return Ok(Command::Report(usage())),
            "VERSION" | "-VERSION" => return Ok(Command::Report(version())),
            other => {
                return Err(format!("mold-link: /{other}: this option is not supported yet"));
            }
        }
    }

    if a.output.as_os_str().is_empty() {
        return Err("mold-link: /OUT:<file> is required".to_owned());
    }
    if a.inputs.is_empty() {
        return Err("mold-link: no input files".to_owned());
    }
    if a.entry.is_none() {
        return Err(
            "mold-link: /ENTRY:<symbol> is required: stage 1 has no CRT to supply an entry"
                .to_owned(),
        );
    }
    if !a.is_fixed {
        return Err(
            "mold-link: ASLR and base relocations come in stage 2; pass /FIXED for now".to_owned()
        );
    }
    Ok(Command::Link(a))
}

/// A `.lib` named on the command line. Its members are candidates: a member
/// joins the link only when it defines a name the link still needs, which is
/// what separates a library from a list of objects.
struct Library<'a> {
    name: String,
    members: Vec<Candidate<'a>>,
    /// Symbol name to the first member defining it, in archive order. The
    /// map is built from the members' own symbol tables rather than from the
    /// archive's index member, so it cannot disagree with the member it
    /// describes; the index is a lookup speed-up for later, once measured.
    symbols: HashMap<&'a [u8], usize>,
    /// What an import library offers, keyed by the plain name: a program may
    /// ask for `Sleep` or `__imp_Sleep` and both name the same import. They
    /// are kept so that needing one says which DLL answers it.
    imports: HashMap<Vec<u8>, ImportOffer>,
}

/// One member of a library, with its object until the member is taken.
struct Candidate<'a> {
    name: Vec<u8>,
    object: Option<reader::Object<'a>>,
    taken: bool,
}

/// Opens and parses each input. The format is decided by what is in the
/// file, not by its name: a `.lib` that is an archive is read as one, and an
/// input named `.obj` that turns out to be something else is refused by
/// `reader::parse`.
fn read_inputs(paths: &[PathBuf]) -> (Vec<Input<'static>>, Vec<Library<'static>>) {
    let mut inputs = Vec::new();
    let mut libraries = Vec::new();

    for path in paths {
        let name = path.display().to_string();
        let Some(mf) = MappedFile::open(path) else {
            fatal!("mold-link: cannot open {name}");
        };
        if !archive::is_archive(mf.data()) {
            match reader::parse(&name, mf.data()) {
                Ok(object) => inputs.push(Input { name, object }),
                Err(err) => fatal!("{err}"),
            }
            continue;
        }

        let parsed = match archive::Archive::parse(&name, mf.data()) {
            Ok(parsed) => parsed,
            Err(err) => fatal!("{err}"),
        };
        let mut library =
            Library { name, members: Vec::new(), symbols: HashMap::new(), imports: HashMap::new() };
        for member in parsed.objects() {
            let label = format!("{}({})", library.name, display(&member.name));
            let object = match reader::parse(&label, member.data) {
                Ok(object) => object,
                Err(err) => fatal!("{err}"),
            };
            let index = library.members.len();
            for sym in &object.symbols {
                if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL && reader::is_defined(sym) {
                    library.symbols.entry(sym.name).or_insert(index);
                }
            }
            library.members.push(Candidate {
                name: member.name.clone(),
                object: Some(object),
                taken: false,
            });
        }

        // An import library's members name imported symbols but hold no
        // code to place. Their names and DLLs are recorded so the link can
        // answer a need with an entry in its import tables.
        for member in parsed.members.iter().filter(|m| m.is_import) {
            let label = format!("{}({})", library.name, display(&member.name));
            if let Ok(entry) = import::parse(&label, member.data)
                && !entry.by_ordinal
                && !entry.name.is_empty()
            {
                library.imports.insert(
                    entry.name.to_vec(),
                    ImportOffer {
                        dll: entry.dll.to_vec(),
                        name: entry.name.to_vec(),
                        hint: entry.hint,
                    },
                );
            }
        }
        libraries.push(library);
    }
    (inputs, libraries)
}

/// The names an input answers.
fn defines_of<'i>(input: &'i Input<'static>) -> impl Iterator<Item = &'static [u8]> + 'i {
    input
        .object
        .symbols
        .iter()
        .filter(|s| s.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL && reader::is_defined(s))
        .map(|s| s.name)
}

/// The names an input refers to without defining them, each with whether the
/// reference is a relative one from code. A relative reference to an imported
/// function is answered by a thunk; a data reference is answered by the slot
/// in the import address table itself, and the difference decides whether one
/// is written.
fn references_of(input: &Input<'static>) -> Vec<(&'static [u8], bool)> {
    let mut out: Vec<(&'static [u8], bool)> = Vec::new();
    for sym in &input.object.symbols {
        if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL && !reader::is_defined(sym) {
            out.push((sym.name, false));
        }
    }
    for section in &input.object.sections {
        for reloc in section.relocations {
            // The record index counts auxiliary records, which the reader
            // folded into their symbol.
            let Some(sym) = input.object.symbol_at(reloc.symbol_table_index.get() as usize) else {
                continue;
            };
            if reader::is_defined(sym) {
                continue;
            }
            let relative = relocate::is_relative(reloc.symbol_type.get());
            match out.iter_mut().find(|(name, _)| *name == sym.name) {
                Some(entry) => entry.1 |= relative,
                None => out.push((sym.name, relative)),
            }
        }
    }
    out
}

/// The plain name an import spelling refers to: a program may ask for
/// `Sleep` or for `__imp_Sleep`, and both name the import of `Sleep`.
fn import_name(name: &[u8]) -> &[u8] {
    name.strip_prefix(b"__imp_").unwrap_or(name)
}

/// An import library's offer: a name, the DLL it comes from, and the hint
/// that DLL's export table gives it.
#[derive(Debug, Clone)]
struct ImportOffer {
    dll: Vec<u8>,
    name: Vec<u8>,
    hint: u16,
}

/// An import the link took. `thunk` says the plain spelling was asked for by
/// a relative reference, so a jump through the table has to be written.
#[derive(Debug)]
struct Imported {
    dll: Vec<u8>,
    name: Vec<u8>,
    hint: u16,
    thunk: bool,
}

/// Pulls members out of the libraries, and takes note of the imports they
/// cannot answer, until the link has nothing left to ask for. This is
/// `link.exe`'s rule: a library is asked for a name only if the link needs it
/// at that moment, a member is taken at most once, and a member taken for one
/// name can make the link need another, so the question is asked again after
/// each pass.
///
/// Names are visited in sorted order and libraries in command-line order, so
/// which member answers a name does not depend on a hash map's order or,
/// later, on which thread got there first.
fn select_members(
    inputs: &mut Vec<Input<'static>>,
    libraries: &mut [Library<'static>],
    entry: &str,
) -> Vec<Imported> {
    // Keyed by the DLL's name folded to lower case, which is how the loader
    // matches it, then by the imported name: two objects importing the same
    // name from the same DLL share one entry, and the tables come out in the
    // same order every run.
    // Keyed by the DLL's name folded to lower case, which is how the loader
    // matches it, then by the imported name: two objects importing the same
    // name from the same DLL share one entry, and the tables come out in the
    // same order every run. The value is how the DLL is spelled, the hint the
    // library gave, and whether a thunk is needed.
    type Taken = (Vec<u8>, u16, bool);
    let mut taken: BTreeMap<(Vec<u8>, Vec<u8>), Taken> = BTreeMap::new();

    loop {
        let defined: HashSet<&'static [u8]> = inputs.iter().flat_map(defines_of).collect();
        let mut wanted: Vec<&'static [u8]> = Vec::new();
        let mut relative: HashMap<&'static [u8], bool> = HashMap::new();
        for input in inputs.iter() {
            for (name, is_relative) in references_of(input) {
                *relative.entry(name).or_insert(false) |= is_relative;
                if !defined.contains(name) {
                    wanted.push(name);
                }
            }
        }
        wanted.retain(|name| !taken.keys().any(|(_, plain)| plain == import_name(name)));
        wanted.sort_unstable();
        wanted.dedup();
        // The entry symbol is asked of the libraries too, so a program that
        // starts inside a .lib is linked.
        let entry_needed = !entry.is_empty()
            && !defined.contains(entry.as_bytes())
            && !taken.keys().any(|(_, plain)| plain == import_name(entry.as_bytes()));
        if wanted.is_empty() && !entry_needed {
            break;
        }

        let mut took = false;
        for library in libraries.iter_mut() {
            // The indices are gathered before any member is taken, so the
            // scan of the symbol map is not mutated underneath it.
            let mut chosen: Vec<usize> = Vec::new();
            let lookups = wanted.iter().copied().chain(if entry_needed {
                Some(entry.as_bytes())
            } else {
                None
            });
            for name in lookups {
                if let Some(&index) = library.symbols.get(name)
                    && !library.members[index].taken
                    && !chosen.contains(&index)
                {
                    chosen.push(index);
                }
            }
            for index in chosen {
                let member = &mut library.members[index];
                member.taken = true;
                let object = member.object.take().unwrap();
                inputs.push(Input {
                    name: format!("{}({})", library.name, display(&member.name)),
                    object,
                });
                took = true;
            }
        }

        // What no member answers, an import library may: the name comes from
        // a DLL rather than from code to place. The thunk flag records which
        // spelling the program used.
        for name in
            wanted.iter().copied().chain(if entry_needed { Some(entry.as_bytes()) } else { None })
        {
            for library in libraries.iter() {
                let Some(offer) = library.imports.get(import_name(name)) else { continue };
                let wants_thunk = name == offer.name && *relative.get(name).unwrap_or(&false);
                let key = (offer.dll.to_ascii_lowercase(), offer.name.clone());
                match taken.get_mut(&key) {
                    Some((_, _, thunk)) => *thunk |= wants_thunk,
                    None => {
                        taken.insert(key, (offer.dll.clone(), offer.hint, wants_thunk));
                    }
                }
                took = true;
            }
        }
        if !took {
            break;
        }
    }

    taken
        .into_iter()
        .map(|((_, name), (dll, hint, thunk))| Imported { dll, name, hint, thunk })
        .collect()
}

/// Appends each input section to the output section of the same name, in
/// the order the command line gives.
fn layout<'a>(inputs: Vec<Input<'a>>) -> Link<'a> {
    let mut link = Link { inputs, sections: Vec::new(), placed: Vec::new(), uninitialized_data: 0 };

    for input in &link.inputs {
        let mut row = Vec::new();
        for sec in &input.object.sections {
            let ch = sec.record.characteristics.get();
            let label = format!("{}({})", input.name, display(sec.name));

            if ch & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
                link.uninitialized_data =
                    link.uninitialized_data.saturating_add(sec.record.virtual_size.get());
                row.push(None);
                continue;
            }
            if sec.contents.is_empty() {
                row.push(None);
                continue;
            }

            let gi = match link.sections.iter().position(|s| s.name == sec.name) {
                Some(gi) => gi,
                None => {
                    // The alignment bits of a section header describe a
                    // chunk inside an object; an image's sections are
                    // aligned by SectionAlignment, so they are not carried
                    // over.
                    let ch = ch & !IMAGE_SCN_ALIGN_MASK;
                    link.sections.push(writer::OutputSection::new(sec.name.to_vec(), ch));
                    link.sections.len() - 1
                }
            };
            let group = &mut link.sections[gi];
            let kind = ch & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA);
            let have =
                group.characteristics & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA);
            if have != kind {
                fatal!(
                    "{label}: a section of this name is already {}, so it cannot hold {}",
                    if have & IMAGE_SCN_CNT_CODE != 0 { "code" } else { "data" },
                    if kind & IMAGE_SCN_CNT_CODE != 0 { "code" } else { "data" }
                );
            }
            // Code is kept 16-byte aligned as the format's default asks;
            // what the object itself specifies wins if it asks for more.
            let align = sec.alignment().max(if kind & IMAGE_SCN_CNT_CODE != 0 { 16 } else { 1 });
            let offset = align_to(group.contents.len() as u64, align as u64) as usize;
            group.contents.resize(offset, if kind & IMAGE_SCN_CNT_CODE != 0 { 0xcc } else { 0 });
            group.contents.extend_from_slice(sec.contents);
            group.characteristics |= ch & !IMAGE_SCN_ALIGN_MASK;
            row.push(Some((gi, offset)));
        }
        link.placed.push(row);
    }
    link
}

/// Stage 1D applies relocations. A symbol that no input defines is reported
/// with the file that asked for it, because "undefined symbol" without the
/// asker sends the user looking in the wrong place.
fn apply_relocations<'a>(
    link: &Link<'a>,
    definitions: &HashMap<&'a [u8], Definition>,
    import_defs: &HashMap<Vec<u8>, Definition>,
    sections: &mut [writer::OutputSection],
) {
    let mut sites = Vec::new();
    for (oi, input) in link.inputs.iter().enumerate() {
        for (si, sec) in input.object.sections.iter().enumerate() {
            let Some(Some((gi, base))) = link.placed[oi].get(si).copied() else { continue };
            let base = base as u32;
            for reloc in sec.relocations {
                // The record index counts auxiliary records, which the
                // reader folded into their symbol.
                let Some(sym) = input.object.symbol_at(reloc.symbol_table_index.get() as usize)
                else {
                    fatal!(
                        "{}({}): the relocation at {:#x} names auxiliary record {}",
                        input.name,
                        display(sec.name),
                        reloc.virtual_address.get(),
                        reloc.symbol_table_index.get()
                    );
                };
                let target = match definition_of(link, definitions, import_defs, oi, sym) {
                    Some(target) => target,
                    None => fatal!(
                        "{}({}): undefined symbol: {}",
                        input.name,
                        display(sec.name),
                        display(sym.name)
                    ),
                };
                sites.push((
                    relocate::Site {
                        section: gi,
                        offset: base + reloc.virtual_address.get(),
                        kind: reloc.symbol_type.get(),
                    },
                    target,
                ));
            }
        }
    }

    if let Err(err) = relocate::apply(sections, &sites) {
        fatal!("mold-link: {err}");
    }
}

/// Where a symbol referenced by a relocation lives: in its own object, or
/// in whichever object defines the name.
fn definition_of<'a>(
    link: &Link<'a>,
    definitions: &HashMap<&'a [u8], Definition>,
    import_defs: &HashMap<Vec<u8>, Definition>,
    object: usize,
    sym: &reader::Symbol<'_>,
) -> Option<relocate::Target> {
    if reader::is_defined(sym) {
        let sec = sym.record.section_number.get();
        let Some((gi, offset)) = link.placed[object].get(sec as usize - 1).copied().flatten()
        else {
            fatal!(
                "mold-link: a relocation refers to {}, which is defined in a section that holds \
                 no bytes",
                display(sym.name)
            );
        };
        return Some(relocate::Target {
            section: gi,
            offset: offset as u32 + sym.record.value.get(),
        });
    }
    if let Some(d) = definitions.get(sym.name) {
        return Some(relocate::Target { section: d.section, offset: d.offset });
    }
    // Or a name the import tables answer: the slot in the import address
    // table, or the thunk that jumps through it.
    import_defs.get(sym.name).map(|d| relocate::Target { section: d.section, offset: d.offset })
}

/// A name another object can be pointed at: where it came to rest, and who
/// defined it, so a clash can name both files.
#[derive(Clone, Copy, Debug)]
struct Definition {
    section: usize,
    offset: u32,
    file: usize,
}

/// The external symbols the inputs define. Only names count: the section
/// definitions an assembler emits (`.text`, `.data`, `.bss`) are static and
/// are not in the namespace objects link against.
fn collect_definitions<'a>(link: &Link<'a>) -> HashMap<&'a [u8], Definition> {
    let mut definitions = HashMap::new();
    for (oi, input) in link.inputs.iter().enumerate() {
        for sym in &input.object.symbols {
            if sym.record.storage_class != IMAGE_SYM_CLASS_EXTERNAL || !reader::is_defined(sym) {
                continue;
            }
            let sec = sym.record.section_number.get();
            if sec < 1 {
                continue;
            }
            let Some(Some((gi, offset))) = link.placed[oi].get(sec as usize - 1).copied() else {
                continue;
            };
            let definition = Definition {
                section: gi,
                offset: offset as u32 + sym.record.value.get(),
                file: oi,
            };
            if let Some(previous) = definitions.insert(sym.name, definition) {
                fatal!(
                    "mold-link: {}: {} is defined by both {} and {}",
                    input.name,
                    display(sym.name),
                    link.inputs[previous.file].name,
                    input.name
                );
            }
        }
    }
    definitions
}

/// Where the import structures came to rest, and what still needs an address
/// written into it.
#[derive(Debug)]
struct ImportPlan {
    /// The output section holding the tables, and the offset the block was
    /// appended at.
    section: usize,
    base: usize,
    /// Fields inside the block that hold the RVA of elsewhere in the block.
    fixups: Vec<import::Fixup>,
    directory: writer::DirectoryRef,
    /// A thunk: the section and offset of a `jmp` through a slot, and the
    /// section and offset of that slot.
    thunks: Vec<(usize, usize, usize, usize)>,
    /// The symbols the tables answer: `__imp_Sleep` at its slot in the
    /// import address table, and `Sleep` at the thunk that jumps through it.
    /// A synthesized name, so the key is owned rather than a borrow from an
    /// object's string table.
    definitions: HashMap<Vec<u8>, Definition>,
}

/// The output section with this name, added when the image does not have one
/// yet.
fn find_or_add(link: &mut Link<'static>, name: &[u8], characteristics: u32) -> usize {
    if let Some(gi) = link.sections.iter().position(|s| s.name == name) {
        return gi;
    }
    link.sections.push(writer::OutputSection::new(name.to_vec(), characteristics));
    link.sections.len() - 1
}

/// Appends the import tables, and a thunk for every plain name a relative
/// reference asked for, to the image's sections.
fn place_imports(link: &mut Link<'static>, imports: &[Imported]) -> Option<ImportPlan> {
    if imports.is_empty() {
        return None;
    }

    // One entry per DLL. select_members hands the names over in a stable
    // order, so the tables are byte-identical from run to run.
    let mut dlls: Vec<import::Dll> = Vec::new();
    for imported in imports {
        let entry = import::Entry { name: imported.name.clone(), hint: imported.hint };
        match dlls.iter_mut().find(|d| d.name.eq_ignore_ascii_case(&imported.dll)) {
            Some(dll) => dll.entries.push(entry),
            None => dlls.push(import::Dll { name: imported.dll.clone(), entries: vec![entry] }),
        }
    }
    let plan = import::plan(&dlls);

    let rdata = find_or_add(link, b".rdata", IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ);
    let base = align_to(link.sections[rdata].contents.len() as u64, 8) as usize;
    link.sections[rdata].contents.resize(base, 0);
    link.sections[rdata].contents.extend_from_slice(&plan.bytes);

    let mut definitions = HashMap::new();
    let mut thunks = Vec::new();
    for imported in imports {
        let Some((_, slot)) = plan.slots.iter().find(|(name, _)| *name == imported.name) else {
            continue;
        };
        // `__imp_Sleep` is the slot itself: a program reading the pointer
        // gets the address of the eight bytes the loader fills in.
        let mut pointer = b"__imp_".to_vec();
        pointer.extend_from_slice(&imported.name);
        definitions.insert(
            pointer,
            Definition { section: rdata, offset: (base + slot) as u32, file: usize::MAX },
        );

        // The plain spelling has to be something a `call` can reach, so it
        // becomes a jump through the slot. Its displacement is written once
        // the sections have addresses.
        if imported.thunk {
            let text = find_or_add(
                link,
                b".text",
                IMAGE_SCN_CNT_CODE | IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ,
            );
            let at = align_to(link.sections[text].contents.len() as u64, 16) as usize;
            // Padding inside code is `int3`, so running into it traps.
            link.sections[text].contents.resize(at, 0xcc);
            link.sections[text].contents.extend_from_slice(&[0xff, 0x25, 0, 0, 0, 0]);
            definitions.insert(
                imported.name.clone(),
                Definition { section: text, offset: at as u32, file: usize::MAX },
            );
            thunks.push((text, at, rdata, base + slot));
        }
    }

    Some(ImportPlan {
        section: rdata,
        base,
        fixups: plan.fixups,
        directory: writer::DirectoryRef {
            section: rdata,
            offset: base as u32,
            size: plan.directory_size as u32,
        },
        thunks,
        definitions,
    })
}

/// Writes the addresses the import tables and thunks could not name before
/// the sections had them.
fn patch_imports(sections: &mut [writer::OutputSection], plan: &ImportPlan) {
    let base_rva = sections[plan.section].rva + plan.base as u32;
    for fixup in &plan.fixups {
        let at = plan.base + fixup.at;
        let value = base_rva + fixup.target as u32;
        if at + fixup.width > sections[plan.section].contents.len() {
            fatal!(
                "mold-link: an import fixup at offset {at:#x} runs past the {} bytes of .rdata",
                sections[plan.section].contents.len()
            );
        }
        if fixup.width == 8 {
            // A PE32+ lookup or address table entry: the RVA in a 64-bit
            // word, with the ordinal flag clear because this is a name.
            sections[plan.section].contents[at..at + 8]
                .copy_from_slice(&u64::from(value).to_le_bytes());
        } else if fixup.width == 4 {
            sections[plan.section].contents[at..at + 4].copy_from_slice(&value.to_le_bytes());
        } else {
            fatal!("mold-link: an import fixup is {} bytes wide", fixup.width);
        }
    }

    for (text, at, rdata, slot) in &plan.thunks {
        // `jmp qword ptr [rip + disp]`: measured from the byte after the
        // six-byte instruction, not from its start.
        let target = sections[*rdata].rva + *slot as u32;
        let next = sections[*text].rva + *at as u32 + 6;
        let displacement = target.wrapping_sub(next) as i32;
        sections[*text].contents[at + 2..at + 6].copy_from_slice(&displacement.to_le_bytes());
    }
}

/// The entry symbol, in the form the writer needs: which output section it
/// is in and how far into it. The section's RVA is the writer's to assign.
fn entry_ref(
    link: &Link<'_>,
    import_defs: &HashMap<Vec<u8>, Definition>,
    entry: &str,
) -> writer::EntryRef {
    for (oi, input) in link.inputs.iter().enumerate() {
        for sym in &input.object.symbols {
            if sym.name != entry.as_bytes() || !reader::is_defined(sym) {
                continue;
            }
            let sec = sym.record.section_number.get();
            if sec < 1 {
                continue;
            }
            let Some(Some((gi, offset))) = link.placed[oi].get(sec as usize - 1).copied() else {
                fatal!(
                    "mold-link: /ENTRY:{entry}: {} defines it in a section that holds no bytes",
                    input.name
                );
            };
            return writer::EntryRef {
                section: gi,
                offset: offset as u32 + sym.record.value.get(),
            };
        }
    }
    // An entry point can be an import too: a program whose start is a
    // library's function reaches it through the thunk.
    if let Some(definition) = import_defs.get(entry.as_bytes()) {
        return writer::EntryRef { section: definition.section, offset: definition.offset };
    }
    fatal!("mold-link: /ENTRY:{entry}: no input object or import defines it")
}

fn display(name: &[u8]) -> std::borrow::Cow<'_, str> {
    mold_common::bytes::display(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Command, String> {
        parse_args(args.iter().map(OsString::from))
    }

    /// The options a link would run with, or a panic saying what came back
    /// instead - a message where a link was asked for is a bug.
    fn link_args(args: &[&str]) -> Args {
        match parse(args) {
            Ok(Command::Link(args)) => args,
            Ok(Command::Report(text)) => panic!("asked to link, got a message: {text}"),
            Err(err) => panic!("{err}"),
        }
    }

    fn message(args: &[&str]) -> String {
        match parse(args) {
            Ok(Command::Report(text)) => text,
            Ok(Command::Link(_)) => panic!("asked for a message, got a link"),
            Err(err) => panic!("{err}"),
        }
    }

    const FULL: &[&str] = &[
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:answer",
        "/NODEFAULTLIB",
        "/FIXED",
        "/OUT:a.exe",
        "a.obj",
        "b.obj",
    ];

    #[test]
    fn stage1_options_are_read() {
        let a = link_args(FULL);
        assert_eq!(a.output, PathBuf::from("a.exe"));
        assert_eq!(a.entry.as_deref(), Some("answer"));
        assert_eq!(a.subsystem, IMAGE_SUBSYSTEM_WINDOWS_CUI);
        assert!(a.is_fixed);
        assert_eq!(a.inputs, [PathBuf::from("a.obj"), PathBuf::from("b.obj")]);

        // `-` is accepted for `/`, as link.exe and lld-link both allow, and
        // the GUI subsystem is spelled WINDOWS.
        let a = link_args(&[
            "-ENTRY:x",
            "-MACHINE:x64",
            "-SUBSYSTEM:windows",
            "-FIXED",
            "-OUT:x.exe",
            "x.obj",
        ]);
        assert_eq!(a.entry.as_deref(), Some("x"));
        assert_eq!(a.subsystem, IMAGE_SUBSYSTEM_WINDOWS_GUI);
    }

    #[test]
    fn fixed_no_is_not_fixed() {
        // /FIXED:NO asks for a relocatable image, which stage 1 says it
        // cannot write instead of quietly fixing the base.
        let err = parse(&[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:answer",
            "/NODEFAULTLIB",
            "/FIXED:NO",
            "/OUT:a.exe",
            "a.obj",
        ])
        .expect_err("/FIXED:NO was taken as /FIXED");
        assert!(err.contains("ASLR"), "{err}");

        let a = link_args(&["/FIXED:YES", "/ENTRY:a", "/OUT:x.exe", "x.obj"]);
        assert!(a.is_fixed);
        let err = parse(&["/FIXED:MAYBE", "/ENTRY:a", "/OUT:x.exe", "x.obj"])
            .expect_err("an unset value was accepted");
        assert!(err.contains("YES or NO only"), "{err}");
    }

    #[test]
    fn what_stage1_cannot_do_is_named() {
        let err = parse(&["/DEFAULTLIB:foo.lib", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("/DEFAULTLIB"), "{err}");
        assert!(err.contains("not supported yet"), "{err}");

        let err = parse(&["@response.rsp", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("stage 3"), "{err}");

        let err = parse(&["/MACHINE:ARM64", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("only X64"), "{err}");

        let err = parse(&["/SUBSYSTEM:POSIX", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("CONSOLE and WINDOWS"), "{err}");

        let err = parse(&["/ENTRY:answer", "/FIXED", "/OUT:a.exe"]).unwrap_err();
        assert!(err.contains("no input files"), "{err}");

        let err = parse(&["a.obj"]).unwrap_err();
        assert!(err.contains("/OUT:<file> is required"), "{err}");

        let err = parse(&["/FIXED", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("/ENTRY:<symbol> is required"), "{err}");

        let err = parse(&["/ENTRY:answer", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("/FIXED"), "{err}");

        let err = parse(&["/OUT", "/ENTRY:answer", "/FIXED", "a.obj"]).unwrap_err();
        assert!(err.contains("an argument is required"), "{err}");
    }

    #[test]
    fn asked_politely_it_says_what_it_is_and_what_it_takes() {
        for arg in ["/HELP", "/?", "-h", "--help"] {
            let text = message(&[arg]);
            assert!(text.starts_with("mold-link "), "{arg}: {text}");
            assert!(text.contains("/OUT:<file>"), "{arg}: {text}");
            // The stage limits belong in the message: a user of link.exe
            // should learn what is missing here, not by trial and error.
            assert!(text.contains("Not implemented yet"), "{arg}: {text}");
        }
        for arg in ["/VERSION", "--version"] {
            assert!(message(&[arg]).starts_with("mold-link "), "{arg}");
        }
    }
}
