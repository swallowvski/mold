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

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use mold_coff::archive;
use mold_coff::coff::*;
use mold_coff::comdat;
use mold_coff::import;
use mold_coff::{reader, relocate, writer};
use mold_common::bits::align_to;
use mold_common::fatal;
use mold_common::mapped_file::MappedFile;
use mold_common::out;
use mold_common::output_file::OutputFile;
use mold_common::perf::Timers;

/// The options stage 1 understands.
#[derive(Debug)]
struct Args {
    output: PathBuf,
    entry: Option<String>,
    subsystem: u16,
    is_fixed: bool,
    inputs: Vec<PathBuf>,
    /// Libraries named by `/DEFAULTLIB:`, in the order given.
    default_libs: Vec<String>,
    /// Aliases named by `/ALTERNATENAME:A=B`, in the order given.
    aliases: Vec<(String, String)>,
    /// Sections named by `/MERGE:.from=.to`, in the order given: a later
    /// directive may ask for another merge, and the order decides which
    /// section ends up holding the bytes.
    merge: Vec<(String, String)>,
    /// Libraries named by `/DISALLOWLIB:`, which the CRT uses to keep a
    /// program from linking the DLL runtime and the static one at once.
    disallow_libs: Vec<String>,
    /// Symbols named by `/INCLUDE:`, which force a reference the program does
    /// not make itself. `libvcruntime.lib(threads.obj)` asks for
    /// `/INCLUDE:_tls_used`, and that is how the CRT's thread-local support
    /// gets into an image that never mentions it.
    include: Vec<String>,
    /// Directories named by `/LIBPATH:`, searched for those names.
    library_paths: Vec<PathBuf>,
    /// `/NODEFAULTLIB`: the names an object's own `.drectve` section asks for
    /// are not linked. A name given on the command line still is: asking not
    /// to have libraries chosen for you is not asking for a refusal.
    no_default_libs: bool,
    /// `/NXCOMPAT[:YES|:NO]`: the image says it can run with DEP. Set unless
    /// told otherwise, as `lld-link` has it set by default (measured `0x8160`
    /// with nothing said, `0x8060` for `/NXCOMPAT:NO`).
    nx_compat: bool,
    /// `/DEBUG`: asked for debugging information. The information itself --
    /// a PDB -- comes in stage 4; the option is accepted now so a real Cargo
    /// command line reaches the link instead of being refused.
    debug: bool,
    /// `/MAP[:<file>]`: write a text description of what the image holds. An
    /// empty name means the output name with a `.map` extension.
    map: Option<String>,
    /// `/PDB:<file>`: the name the image's debug information points at. An
    /// empty name means the output name with a `.pdb` extension. The file
    /// itself is not written yet; what is written is the debug directory
    /// naming it, which is the part the image carries.
    pdb: Option<String>,
    /// `/OPT:REF,NOICF`: the two words are recorded separately because they
    /// are separate decisions, and neither is implemented yet.
    opt_ref: Option<bool>,
    opt_icf: Option<bool>,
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
    /// Where each common definition came to rest: a name to the room it was
    /// given in the image's uninitialized section. A common occupies memory and
    /// stores no bytes in the file, so it is placed apart from the input
    /// sections (段階2-DUPLIB5).
    commons: HashMap<&'a [u8], Definition>,
    /// Where the linker's own debug chunk landed: the output section and the
    /// offset of its directory entry there. `lld-link` puts these bytes ahead
    /// of the input pieces, so the pieces are aligned against them (段階4-B-MISC).
    misc_chunk: Option<(usize, usize)>,
    /// Names `/OPT:ICF` folded away: each dropped copy's group key, and the
    /// survivor it gave its place to. A reference that still asks the folded
    /// name is answered at the survivor -- `lld-link`'s own map lists the
    /// folded `?mirror@@YAHXZ` at the address of the `?twin@@YAHXZ` that took
    /// it over (段階4-ICF1).
    folded: HashMap<&'a [u8], (usize, usize)>,
}

/// What the command line asked for: a link, or a message to print and be
/// done. The second is a result rather than an exit so that it stays
/// testable.
#[derive(Debug)]
enum Command {
    // Boxed because the options carry lists: the enum stays small for the
    // callers that only want a message.
    Link(Box<Args>),
    Report(String),
}

/// What `mold-link` takes, and what it does not do yet. A user of
/// `link.exe` should learn the difference here, not by trial and error.
fn usage() -> String {
    [
        &format!("mold-link {}: mold's COFF/PE linker\n\n", env!("CARGO_PKG_VERSION"))[..],
        "usage: mold-link /OUT:<file> /ENTRY:<symbol> [/MACHINE:X64]\n",
        "               [/SUBSYSTEM:CONSOLE|WINDOWS] [/NODEFAULTLIB]\n",
        "               [/DEFAULTLIB:<lib>] [/LIBPATH:<dir>]\n",
        "               [/ALTERNATENAME:<old>=<new>] [/MERGE:<.from>=<.to>]\n",
        "               [/DISALLOWLIB:<lib>] [/INCLUDE:<symbol>] [/FIXED[:YES|:NO]]\n",
        "               [/NOLOGO] <objects and .lib files...> [@file]\n\n",
        "Links AMD64 COFF objects into a PE32+ image. A static .lib is read as\n",
        "an archive and only the members a link needs are taken from it; an\n",
        "import library's names are answered with an import address table.\n",
        "A library named by /DEFAULTLIB:, by an object's .drectve section, or\n",
        "by an archive's directive member is searched for in the current\n",
        "directory and then in each /LIBPATH:. Where several objects carry a\n",
        "copy of one group (a COMDAT), the first copy is kept. A name nothing\n",
        "defines can be answered with another by /ALTERNATENAME: or by the\n",
        "same directive in a file's directives; __ImageBase names the start of\n",
        "the image.\n\n",
        "Not implemented yet: unwind output, exports and PDB output, dropping\n",
        "unreferenced sections (/OPT:REF), and the directives /THROWINGNEW and\n",
        "/GUARDSYM:. Options outside that range are refused by name; see\n",
        "COFF_PROGRESS.md for the stage plan.\n",
    ]
    .join("")
}

fn version() -> String {
    match mold_common::GIT_HASH {
        Some(hash) => format!("mold-link {} ({hash})", env!("CARGO_PKG_VERSION")),
        None => format!("mold-link {}", env!("CARGO_PKG_VERSION")),
    }
}

/// `MOLD_ARGV_LOG=<path>` records the arguments this process was handed, one
/// per line, before anything is read. A build system's link -- Cargo's, for
/// instance -- can then be replayed with another build of this linker, which is
/// how the `.tls` fold is being bisected (段階4-B-xxxv). Recording is best
/// effort: a log that cannot be written is reported, and the link goes ahead.
fn record_argv_if_asked() {
    let Some(path) = std::env::var_os("MOLD_ARGV_LOG") else { return };
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let text = argv_log_text(&args);
    use std::io::Write;
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut file) => {
            if let Err(err) = file.write_all(text.as_bytes()) {
                eprintln!("mold-link: could not write to the argument log: {err}");
            }
        }
        Err(err) => eprintln!("mold-link: could not open {}: {err}", path.to_string_lossy()),
    }
}

/// One line per argument, and a blank line marking the end of one call.
fn argv_log_text(args: &[std::ffi::OsString]) -> String {
    let mut out = String::new();
    for arg in args {
        out.push_str(&arg.to_string_lossy());
        out.push('\n');
    }
    out.push('\n');
    out
}

fn main() {
    mold_common::error::install_panic_hook();
    record_argv_if_asked();
    let args = match parse_args(std::env::args_os().skip(1)) {
        Ok(Command::Report(text)) => {
            out!("{text}");
            mold_common::error::exit_after_cleanup(0);
        }
        Ok(Command::Link(args)) => *args,
        Err(err) => fatal!("{err}"),
    };
    // `MOLD_TIME=1` measures the passes the link is made of, so a comparison
    // with `lld-link` can say which part costs what (段階4-TIMING). Without it
    // the timers are disabled and cost nothing.
    let timers =
        if std::env::var_os("MOLD_TIME").is_some() { Timers::new() } else { Timers::disabled() };
    let mut t_all = timers.start("all");
    let (mut inputs, mut libraries) = (Vec::new(), Vec::new());
    let mut defaults = DefaultLibraries::new(&args);
    let mut timer = timers.start("read_inputs");
    read_inputs(&args.inputs, &mut defaults, &mut inputs, &mut libraries, &timers);
    timer.stop();
    let entry_name = args.entry.clone().unwrap_or_default();
    let mut timer = timers.start("select_members");
    let imports = select_members(&mut inputs, &mut libraries, &mut defaults, &entry_name, &timers);
    timer.stop();
    // A name the link was told to ask for has to be answered even though no
    // object refers to it. `lld-link` reports `undefined symbol` for it, and a
    // silently dropped directive would leave, say, the CRT's thread-local
    // support out of the image while the link claims to have worked.
    {
        let defined: HashSet<&[u8]> = inputs.iter().flat_map(defines_of).collect();
        for name in defaults.forces.clone() {
            let answered = defined.contains(name.as_slice())
                || imports
                    .iter()
                    .any(|import| import.name == name || import.name == import_name(&name));
            if !answered {
                fatal!(
                    "mold-link: undefined symbol: {}, asked for by /INCLUDE",
                    String::from_utf8_lossy(&name)
                );
            }
        }
    }
    // What `/OPT:REF` measures reachability from: the entry point, and every
    // name the link was forced to ask for. Both are roots however little
    // reaches them -- measured against `lld-link`, a forced member's bytes
    // survive `/OPT:REF`.
    let mut roots: Vec<Vec<u8>> = vec![entry_name.clone().into_bytes()];
    roots.extend(defaults.forces.iter().cloned());
    // `lld-link` discards unreferenced groups without being asked: measured in
    // 4-A-i, no flag and `/OPT:REF` write the same image, and only
    // `/OPT:NOREF` keeps everything. The default follows the reference linker.
    // What the walk may throw away is narrow -- a section that belongs to no
    // group survives whatever happens (4-A-x), and a group's unwind half is in
    // the image because its head is, never a demand of its own (4-A-xiii).
    // Against the shipping CRT the two linkers agree on which members survive,
    // and the discarded image still runs (`link/tests/gcreal.rs`).
    // `/OPT:REF` is on unless the link says otherwise, and `/DEBUG` says
    // otherwise: measured against `lld-link`, `/DEBUG` alone gives the same
    // 494,592 bytes as `/OPT:NOREF` on the same CRT link, and an explicit
    // `/OPT:REF` next to `/DEBUG` gives back the 107,008 bytes of the collected
    // image. So `/DEBUG` only moves the default, and being told directly wins.
    // The growth is not CodeView being kept: objects assembled without `-g`
    // measure the same two numbers.
    let discard_unreferenced = match args.opt_ref {
        Some(explicit) => explicit,
        None => !args.debug,
    };
    // `/OPT:ICF` folds the COMDAT groups that are exact copies of one another
    // onto a single survivor. Measured against `lld-link` on inline functions
    // shared by two objects (段階4-ICF1): no `/OPT` flag at all still folds
    // both names onto one address, `/DEBUG` alone keeps the two copies -- so
    // `/DEBUG` moves this default exactly as it moves the `/OPT:REF` one --
    // and being told either way wins.
    let fold_identical = match args.opt_icf {
        Some(explicit) => explicit,
        None => !args.debug,
    };
    // `/DEBUG` asks the image to name its debug information: a debug directory
    // at data directory 6, whose entry points at a CodeView record carrying the
    // PDB's age, GUID and file name. `lld-link` writes that shape -- `[6]
    // rva=0x6c564 size=28`, and the entry reads Type=2 (CodeView), SizeOfData=96
    // -- measured in 段階4-B-i. Its bytes go at the **front** of `.rdata`, so
    // they are ready before the sections are assembled: `layout` places them
    // and every input piece is aligned behind them (段階4-B-MISC). The GUID is
    // filled once the PDB is built, which is how a debugger decides the two
    // files belong together.
    let misc = args.debug.then(|| {
        // `/PDB:` says where the file goes and what the record names. Without
        // it, the name is the output's with the extension replaced -- `lld-link`
        // and `link.exe` do that, and appending `.pdb` to the whole path left
        // Cargo looking for `hello.pdb` beside `hello.exe` and finding nothing
        // (段階4-B-PDBNAME). The derived path is made absolute: a build system
        // may hand a bare `/OUT:name.exe`, and a relative debug file would land
        // in whatever directory the linker happens to run from.
        let pdb = match args.pdb.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => name.to_owned(),
            None => {
                let out = args.output.with_extension("pdb");
                std::path::absolute(&out).unwrap_or(out).to_string_lossy().into_owned()
            }
        };
        let (bytes, record_size) = debug_chunk_bytes(&pdb);
        (pdb, bytes, record_size)
    });
    let mut timer = timers.start("layout");
    let mut link = layout(
        inputs,
        &defaults.merges,
        discard_unreferenced,
        fold_identical,
        &roots,
        &defaults.aliases,
        misc.as_ref().map_or(&[][..], |(_, bytes, _)| bytes.as_slice()),
    );
    timer.stop();
    let mut directories = Vec::new();
    let debug = misc.map(|(pdb, _, record_size)| {
        let Some((section, entry)) = link.misc_chunk else {
            unreachable!("layout places the chunk it was given");
        };
        directories.push((
            mold_coff::coff::IMAGE_DIRECTORY_ENTRY_DEBUG,
            writer::DirectoryRef { section, offset: entry as u32, size: 28 },
        ));
        (pdb, DebugRecord { section, entry, record: entry + 28, record_size })
    });

    // What every input defines, as the section and the offset inside it. The
    // relocation pass reads this, and the offsets already count the linker's
    // chunk because it was placed with the sections (段階4-B-MISC).
    let mut timer = timers.start("definitions");
    let definitions = collect_definitions(&link);
    timer.stop();

    // The import tables and the thunks that answer a plain name are part of
    // the image's sections, so they are appended before anything is placed.
    let mut timer = timers.start("imports");
    let placed = place_imports(&mut link, &imports);
    timer.stop();
    // The names the linker supplies for itself: the slots and thunks of the
    // import tables, and `__ImageBase`, which names the first byte of the
    // image -- before the first section, so it cannot belong to one.
    let mut provided = placed.as_ref().map(|p| p.definitions.clone()).unwrap_or_default();
    provided.insert(
        b"__ImageBase".to_vec(),
        Definition { section: relocate::ABSOLUTE, offset: 0, file: usize::MAX, public_type: None },
    );
    // A name that folded away under `/OPT:ICF` answers wherever its survivor
    // came to rest -- so does the entry point if the link names one, and so
    // does every table that asks by name rather than by relocation.
    for (key, &(soi, ssi)) in &link.folded {
        if let Some((gi, offset)) = link.placed[soi].get(ssi).copied().flatten() {
            provided.entry(key.to_vec()).or_insert(Definition {
                section: gi,
                offset: offset as u32,
                file: soi,
                public_type: None,
            });
        }
    }
    add_alias_definitions(&mut provided, &definitions, &defaults);
    let entry = entry_ref(&link, &provided, &entry_name);

    // The header names more than the imports when the image holds the things
    // that need naming: the unwind tables, the load configuration, the TLS
    // directory, and the range the loader writes function addresses into.
    // Without them a linker can produce an image that the loader runs into a
    // wall -- measured with the CRT, where every one of these was missing.
    directories.extend(named_directories(&link.sections, &definitions, &provided, placed.as_ref()));

    let options = writer::Options {
        machine: IMAGE_FILE_MACHINE_AMD64,
        entry,
        subsystem: args.subsystem,
        is_fixed: args.is_fixed,
        nx_compat: args.nx_compat,
        uninitialized_data: link.uninitialized_data,
        image_base: DEFAULT_IMAGE_BASE,
        section_alignment: DEFAULT_SECTION_ALIGNMENT,
        file_alignment: DEFAULT_FILE_ALIGNMENT,
        imports: placed.as_ref().map(|p| p.directory),
        directories,
    };
    let mut sections = std::mem::take(&mut link.sections);

    // Place, relocate, write. A relocation is a distance between addresses
    // the placement fixes, so the sites can only be computed in between.
    let mut timer = timers.start("place");
    let mut placement = match writer::place(&options, &mut sections) {
        Ok(placement) => placement,
        Err(err) => fatal!("mold-link: {err}"),
    };
    timer.stop();
    // The import tables name each other, and a thunk jumps through a slot,
    // so those numbers can only be written once the placement is known.
    let mut timer = timers.start("relocate");
    if let Some(placed) = &placed {
        patch_imports(&mut sections, placed);
    }
    let moved =
        apply_relocations(&link, &definitions, &provided, &mut sections, options.image_base);

    // A moveable image carries a `.reloc` section naming every field the
    // loader has to fix. It is appended after the sections it describes --
    // adding it cannot move them -- and the placement is computed again so the
    // header can name it.
    let mut options = options;
    if !args.is_fixed && !moved.is_empty() {
        let body = relocate::base_relocations(&moved);
        sections.push(writer::OutputSection::new(
            b".reloc".to_vec(),
            IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_DISCARDABLE,
        ));
        let index = sections.len() - 1;
        sections[index].contents = body;
        placement = match writer::place(&options, &mut sections) {
            Ok(placement) => placement,
            Err(err) => fatal!("mold-link: {err}"),
        };
        options.directories.push((
            mold_coff::coff::IMAGE_DIRECTORY_ENTRY_BASERELOC,
            writer::DirectoryRef {
                section: index,
                offset: 0,
                size: sections[index].contents.len() as u32,
            },
        ));
    }
    timer.stop();

    // The placement is known, so the entry can address the record it names.
    if let Some((_, record)) = &debug {
        patch_debug_record(&mut sections, record);
    }

    // An exception table the loader could not search is refused before any
    // output is written (段階4-B-xxxv).
    if let Err(err) = check_pdata(&sections) {
        fatal!("mold-link: {err}");
    }

    let mut timer = timers.start("image");
    let mut image = writer::write(&options, &placement, &sections);
    timer.stop();

    let mut t_pdb = timers.start("pdb");
    if let Some((pdb, record)) = &debug {
        // The synthetic `* Linker *` module names where the link ran, which
        // `lld-link` records the same way (段階4-B-xxv). The command line is the
        // argv this process was given, response file and all.
        let cwd =
            std::env::current_dir().map(|path| path.display().to_string()).unwrap_or_default();
        let exe =
            std::env::current_exe().map(|path| path.display().to_string()).unwrap_or_default();
        let cmd = std::env::args().collect::<Vec<_>>().join(" ");
        let provenance = mold_coff::pdb::Provenance {
            producer: "mold-link",
            cwd: &cwd,
            exe: &exe,
            pdb,
            cmd: &cmd,
        };
        // The two ranges the linker wrote itself, as contribution rows.
        let section = &sections[record.section];
        let linker_rows =
            [(record.entry, 28), (record.record, record.record_size)].map(|(offset, length)| {
                mold_coff::pdb::Contribution {
                    section: (record.section + 1) as u16,
                    offset: offset as u32,
                    length: length as u32,
                    characteristics: section.characteristics,
                    data_crc: 0,
                }
            });
        let types = {
            let _t_types = t_pdb.handle().child("pdb_types");
            type_streams(&link)
        };
        let mut t_publics = t_pdb.handle().child("pdb_publics");
        let mut publics: Vec<_> = definitions
            .iter()
            .filter_map(|(&name, def)| {
                Some(mold_coff::pdb::PublicSymbol {
                    name,
                    section: (def.section + 1) as u16,
                    offset: def.offset,
                    is_function: def.public_type? & 0x30 == 0x20,
                })
            })
            .collect();
        publics.sort_unstable_by_key(|symbol| symbol.name);
        t_publics.stop();
        // `lld-link` names each imported dll twice in the PDB: once with no
        // module stream at all, and once as `Import:<dll>` holding one fake
        // compiland per imported function (段階4-IMPORT7). The names live here
        // so the modules below can borrow them.
        let import_modules: Vec<(String, String, Vec<u8>)> = {
            let mut by_dll: std::collections::BTreeMap<String, Vec<(String, u32, u16)>> =
                std::collections::BTreeMap::new();
            if let Some(plan) = placed.as_ref() {
                for (dll, name, section, offset) in &plan.compilands {
                    let dll = String::from_utf8_lossy(dll).into_owned();
                    let name = String::from_utf8_lossy(name).into_owned();
                    by_dll.entry(dll).or_default().push((name, *offset, (section + 1) as u16));
                }
            }
            by_dll
                .into_iter()
                .map(|(dll, mut entries)| {
                    // Symbol order inside the module must not depend on the
                    // order imports were taken in.
                    entries.sort();
                    let records: Vec<(&str, u32, u16)> = entries
                        .iter()
                        .map(|(name, offset, section)| (name.as_str(), *offset, *section))
                        .collect();
                    let body = mold_coff::pdb::import_compilands(&dll, &records);
                    (dll.clone(), format!("Import:{dll}"), body)
                })
                .collect()
        };
        let mut mods = {
            let _t_modules = t_pdb.handle().child("pdb_modules");
            pdb_modules(&link, &types)
        };
        for (dll, import_name, records) in &import_modules {
            mods.push(mold_coff::pdb::Module {
                name: dll,
                obj_name: dll,
                has_debug_info: false,
                contributions: Vec::new(),
                symbols: Vec::new(),
                lines: Vec::new(),
                source_file_count: 0,
                source_files: Vec::new(),
                referenced_files: Vec::new(),
            });
            mods.push(mold_coff::pdb::Module {
                name: import_name,
                obj_name: dll,
                has_debug_info: true,
                contributions: Vec::new(),
                symbols: records.clone(),
                lines: Vec::new(),
                source_file_count: 0,
                source_files: Vec::new(),
                referenced_files: Vec::new(),
            });
        }
        report_type_reach(&types, &mods);
        let secs = {
            let _t_sections = t_pdb.handle().child("pdb_sections");
            image_section_table(&image)
        };
        let groups = {
            let _t_groups = t_pdb.handle().child("pdb_groups");
            pdb_groups(&link)
        };
        let mut t_build = t_pdb.handle().child("pdb_build");
        let (pdb_bytes, guid) = mold_coff::pdb::build(
            &image,
            1,
            0,
            pdb,
            mods,
            &secs,
            &provenance,
            &types,
            &linker_rows,
            &groups,
            &publics,
            Some(&t_pdb.handle()),
        );
        t_build.stop();
        let guid_offset = section.file_offset as usize + record.record + 4;
        image[guid_offset..guid_offset + 16].copy_from_slice(&guid);
        {
            let _t_write = t_pdb.handle().child("pdb_write");
            if let Err(err) = std::fs::write(pdb, pdb_bytes) {
                fatal!("mold-link: {pdb}: the PDB could not be written: {err}");
            }
        }
    }
    if args.map.is_some() {
        write_map(&args, &link, &sections, &definitions);
    }

    t_pdb.stop();

    // Publish the executable only after the requested debug and map files succeed.
    let mut timer = timers.start("write");
    let mut out = OutputFile::open(&args.output, image.len() as u64, 0o755, false, false);
    out.buf().copy_from_slice(&image);
    out.close();
    timer.stop();

    if std::env::var_os("MOLD_PDB_KINDS").is_some() {
        let mut counts = mold_coff::pdb::kind_counts();
        counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        for (kind, count) in counts.iter().take(24) {
            eprintln!("mold-link: kind {kind:#06x}: {count}");
        }
    }
    t_all.stop();
    if std::env::var_os("MOLD_TIME").is_some() {
        timers.print(&mut std::io::stderr());
    }
}

/// `MOLD_PDB_PARTS=1` reports how much of the two type streams the emitted
/// symbol records could reach. Every four-byte word inside the index range is
/// taken as a possible citation, so the reachable set is deliberately larger
/// than the true one and the bytes reported as unreachable are a lower bound
/// on what pruning could save (段階4-TPISIZE5).
fn report_type_reach(types: &mold_coff::pdb::TypeStreams, modules: &[mold_coff::pdb::Module<'_>]) {
    if std::env::var_os("MOLD_PDB_PARTS").is_none() {
        return;
    }
    // (index, start, end) for every record of a stream body.
    let table = |body: &[u8]| -> Vec<(u32, usize, usize)> {
        let mut out = Vec::new();
        let mut at = 0;
        let mut index = 0x1000u32;
        while at + 4 <= body.len() {
            let len = u16::from_le_bytes([body[at], body[at + 1]]) as usize;
            if len < 2 || at + 2 + len > body.len() {
                break;
            }
            out.push((index, at, at + 2 + len));
            index += 1;
            at = (at + 2 + len + 3) & !3;
        }
        out
    };
    let tpi = table(&types.tpi);
    let ipi = table(&types.ipi);
    let high = |table: &[(u32, usize, usize)]| table.last().map_or(0x1000, |last| last.0 + 1);

    let mut reached: HashSet<(bool, u32)> = HashSet::new();
    let mut queue: Vec<(bool, u32)> = Vec::new();
    let add = |queue: &mut Vec<(bool, u32)>, reached: &mut HashSet<(bool, u32)>, cite| {
        if reached.insert(cite) {
            queue.push(cite);
        }
    };
    for module in modules {
        // A module's symbols are a plain run of records rather than a CodeView
        // section, so every word of them is offered as a possible citation.
        for word in module.symbols.as_chunks::<4>().0 {
            let value = u32::from_le_bytes(*word);
            if value >= 0x1000 && value < high(&tpi) {
                add(&mut queue, &mut reached, (false, value));
            }
            if value >= 0x1000 && value < high(&ipi) {
                add(&mut queue, &mut reached, (true, value));
            }
        }
    }
    while let Some((ipi_side, index)) = queue.pop() {
        let table = if ipi_side { &ipi } else { &tpi };
        let Some(&(_, start, end)) = table.iter().find(|entry| entry.0 == index) else {
            continue;
        };
        let body = if ipi_side { &types.ipi } else { &types.tpi };
        for word in body[start..end].as_chunks::<4>().0 {
            let value = u32::from_le_bytes(*word);
            if value >= 0x1000 && value < high(&tpi) {
                add(&mut queue, &mut reached, (false, value));
            }
            if value >= 0x1000 && value < high(&ipi) {
                add(&mut queue, &mut reached, (true, value));
            }
        }
    }
    let summary = |table: &[(u32, usize, usize)], ipi_side: bool| -> (usize, usize, usize, usize) {
        let mut bytes_all = 0;
        let mut bytes_unreached = 0;
        let mut count_unreached = 0;
        for (index, start, end) in table {
            bytes_all += end - start;
            if !reached.contains(&(ipi_side, *index)) {
                bytes_unreached += end - start;
                count_unreached += 1;
            }
        }
        (table.len(), bytes_all, count_unreached, bytes_unreached)
    };
    let (tpi_records, tpi_bytes, tpi_free, tpi_free_bytes) = summary(&tpi, false);
    let (ipi_records, ipi_bytes, ipi_free, ipi_free_bytes) = summary(&ipi, true);
    eprintln!(
        "mold-link: types reach: symbol bytes {}; tpi {}/{} records unreachable, {} of {} B; ipi \
         {}/{} records unreachable, {} of {} B",
        modules.iter().map(|module| module.symbols.len()).sum::<usize>(),
        tpi_free,
        tpi_records,
        tpi_free_bytes,
        tpi_bytes,
        ipi_free,
        ipi_records,
        ipi_free_bytes,
        ipi_bytes,
    );
}

/// The map `/MAP` asks for: which input put which bytes where. The finished
/// image cannot answer that question from outside -- its contents carry the
/// relocated addresses, so searching for an object's bytes misses every piece
/// that has a relocation (measured in 4-A-xix) -- and `lld-link`'s map is what
/// a user compares against, so the two blocks that matter here are the pieces
/// making up each output section and the public symbols naming the input each
/// came from. The columns that would make the file differ from run to run (the
/// timestamp) or need the loader's view (`Rva+Base`) are left out; the order is
/// the placement's, not a hash's.
/// Where the debug directory entry and the CodeView record it names were put.
struct DebugRecord {
    section: usize,
    entry: usize,
    record: usize,
    /// The size of the CodeView record as it sits in the section, padding
    /// included -- what the DBI's contribution row has to state.
    record_size: usize,
}

/// The bytes of the debug directory entry and the CodeView record it names.
/// `lld-link`'s `createMiscChunks` puts these at the **front** of `.rdata`,
/// ahead of every input piece (measured: the entry at 0002:0000, the record at
/// 0002:0028, and the object's own `.xdata` right behind them), so `layout`
/// writes them before the pieces and each piece is aligned against them the way
/// it is aligned against its neighbours. Rounding a later insert instead -- the
/// shape this had before -- left the input ranges further along than
/// `lld-link`'s and needed a 16-byte pad to keep a Rust image running
/// (段階4-B-MISC).
///
/// The two address fields stay zero until the placement is known, and the GUID
/// stays zero until the PDB is built. The returned length is what the CodeView
/// record occupies once padded to four bytes -- what the DBI's contribution row
/// states (measured: a 91-byte record for a 66-character path reads as 92).
fn debug_chunk_bytes(pdb: &str) -> (Vec<u8>, usize) {
    let record_size = 4 + 4 + 16 + pdb.len() + 1;
    let mut body = Vec::new();
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u32.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&0u16.to_le_bytes());
    body.extend_from_slice(&IMAGE_DEBUG_TYPE_CODEVIEW.to_le_bytes());
    body.extend_from_slice(&(record_size as u32).to_le_bytes());
    body.extend_from_slice(&[0; 8]);
    // CodeView PDB70: signature, GUID, age, then the NUL-terminated PDB path.
    body.extend_from_slice(b"RSDS");
    body.extend_from_slice(&[0; 16]);
    body.extend_from_slice(&1u32.to_le_bytes());
    body.extend_from_slice(pdb.as_bytes());
    body.push(0);
    (body, record_size.next_multiple_of(4))
}

/// A runtime-function record in `.pdata`: three words.
const RUNTIME_FUNCTION_SIZE: usize = 12;

/// The exception table is a run of 12-byte records, and the loader finds a
/// function in it by binary search. A table that does not divide by 12 cannot
/// be searched at all, so the link is refused with the words `lld-link` uses
/// (`unexpected .pdata size: 8 is not a multiple of 12`, 段階4-B-xxxv).
fn check_pdata(sections: &[writer::OutputSection]) -> Result<(), String> {
    let Some(section) = sections.iter().find(|s| s.name == b".pdata") else {
        return Ok(());
    };
    let len = section.contents.len();
    if len % RUNTIME_FUNCTION_SIZE != 0 {
        return Err(format!(
            "unexpected .pdata size: {len} is not a multiple of {RUNTIME_FUNCTION_SIZE}"
        ));
    }
    Ok(())
}

/// Writes the record's address into the entry now that the placement is known:
/// the RVA for the loader, the file offset for a reader of the file.
fn patch_debug_record(sections: &mut [writer::OutputSection], debug: &DebugRecord) {
    let (rva, offset) = {
        let section = &sections[debug.section];
        (section.rva + debug.record as u32, section.file_offset + debug.record as u32)
    };
    let contents = &mut sections[debug.section].contents;
    contents[debug.entry + 20..debug.entry + 24].copy_from_slice(&rva.to_le_bytes());
    contents[debug.entry + 24..debug.entry + 28].copy_from_slice(&offset.to_le_bytes());
}

/// The PDB names every input that put bytes in the image, together with the
/// ranges each one holds -- the same pairs the map lists, shaped the way the
/// DBI stream wants them.
/// The image's section table as written, which the PDB keeps a copy of: the
/// docs call `DbgStreamArray[5]` "a dump of all section headers from the
/// original executable", and `llvm-pdbutil dump --section-contribs` reads the
/// section names from it. Taken from the bytes already built, so it cannot
/// drift from what the file holds.
fn image_section_table(image: &[u8]) -> Vec<u8> {
    if image.len() < 0x40 {
        return Vec::new();
    }
    let lfanew = u32::from_le_bytes([image[0x3c], image[0x3d], image[0x3e], image[0x3f]]) as usize;
    if lfanew + 24 + 40 > image.len() {
        return Vec::new();
    }
    let count = u16::from_le_bytes([image[lfanew + 6], image[lfanew + 7]]) as usize;
    let optional = u16::from_le_bytes([image[lfanew + 20], image[lfanew + 21]]) as usize;
    let table = lfanew + 24 + optional;
    if table + count * 40 > image.len() {
        return Vec::new();
    }
    image[table..table + count * 40].to_vec()
}

/// The symbol records an input's CodeView section carries: the contents of the
/// subsections that hold symbol records, in the order the object holds them.
/// Their relocations are not applied yet, so the values inside still name the
/// input's own sections (段階4-B-xxii stops there; `link/tests/pdbfile.rs`
/// prints what `lld-link` puts in the same fields).
///
/// Only the layout `clang -g` and `cl /Z7` write is understood: subsection
/// headers follow one another from the offset named first, each ending on a
/// 4-byte boundary. An input whose section does not fit that shape is left with
/// the module stream we write ourselves rather than failing the link -- the
/// import stubs of `msvcrt.lib`, whose 70-byte `.debug$S` is no chain at all,
/// take that path (measured in 段階4-B-xxiii).
/// Runs `work` for every input index on several threads and puts the results
/// back in input order, so what a module or a type stream contains never
/// depends on which thread finished first (段階4-PARALLEL).
fn par_inputs<T, F>(count: usize, work: F) -> Vec<T>
where
    T: Send,
    F: Fn(usize) -> T + Sync,
{
    if count < 2 {
        return (0..count).map(work).collect();
    }
    let workers = std::thread::available_parallelism().map_or(1, |count| count.get()).min(count);
    let mut slots: Vec<Vec<(usize, T)>> = (0..workers).map(|_| Vec::new()).collect();
    std::thread::scope(|scope| {
        for (worker, slot) in slots.iter_mut().enumerate() {
            let work = &work;
            scope.spawn(move || {
                for index in (worker..count).step_by(workers) {
                    slot.push((index, work(index)));
                }
            });
        }
    });
    let mut filled: Vec<Option<T>> = (0..count).map(|_| None).collect();
    for slot in slots {
        for (index, value) in slot {
            filled[index] = Some(value);
        }
    }
    filled.into_iter().map(|value| value.expect("every input is worked on once")).collect()
}

fn cv_symbol_records(
    link: &Link<'static>,
    oi: usize,
    input: &Input<'static>,
    types: &mold_coff::pdb::TypeStreams,
) -> Vec<u8> {
    let mut out = Vec::new();
    for section in input.object.sections.iter().filter(|sec| sec.name == b".debug$S") {
        let Ok(subs) = mold_coff::pdb::subsections(section.contents) else {
            return Vec::new();
        };
        for sub in
            subs.into_iter().filter(|sub| sub.kind == mold_coff::coff::CV_SECTION_SYMBOL_RECORDS)
        {
            // `lld-link` does not copy these records verbatim: it counts each
            // record's padding in its length word and drops the ID form of
            // procedure records. Both rules were measured byte by byte in
            // 段階4-B-xxiv and 段階4-B-xxv, and `copy_records` applies them.
            // A subsection that does not walk as records loses the whole input's
            // symbols rather than leaving a half-written stream behind.
            // A procedure whose code lost a COMDAT fold never reached the image;
            // `lld-link` leaves that record group out of the module stream, and
            // keeping it leaves every address inside unreadable (`addr =
            // 0000:0000`) for every tool (段階4-B-DEFRANGE5).
            let dead = dead_procedure_spans(link, oi, input, section, sub.offset, sub.bytes);
            let Some(maps) = mold_coff::pdb::copy_records_with_types(
                &mut out,
                sub.bytes,
                types.function_types.get(oi),
                &dead,
            ) else {
                return Vec::new();
            };
            // A CodeView record names a place in the image through two
            // relocations: `SECREL` writes the target's offset inside its output
            // section and `SECTION` the ordinal of that section. The addresses
            // in the source are relative to the section, so they map onto the
            // copy through the record map (段階4-B-xxvi).
            for reloc in section.relocations {
                let at = reloc.virtual_address.get() as usize;
                if at < sub.offset {
                    continue;
                }
                let inside = at - sub.offset;
                let Some(map) =
                    maps.iter().find(|map| inside >= map.from && inside < map.from + map.len)
                else {
                    continue;
                };
                let dest = map.to + (inside - map.from);
                let Some(symbol) = input.object.symbol_at(reloc.symbol_table_index.get() as usize)
                else {
                    continue;
                };
                // A debug record only ever points inside its own object, so the
                // placement of the section the symbol name sits in answers it.
                let number = symbol.record.section_number.get();
                if number == 0 {
                    continue;
                }
                let Some(Some((gi, offset))) = link.placed[oi].get(number as usize - 1).copied()
                else {
                    continue;
                };
                // A def-range names a *place in a section*, so its word already
                // holds an offset and only the section's move has to be added:
                // the rustc object holds 0x12 and `lld-link` writes 0x364 with the
                // section placed at 0x352, and `clang -g` holds 1 with the section
                // placed at 0 -- which is the case that earlier looked like "lld
                // leaves the word alone" (段階4-B-xxxii) and is only the delta
                // being zero (段階4-B-DEFRANGE). Leaving the word untouched makes
                // Visual Studio report every local variable as optimized away.
                let additive = mold_coff::pdb::defrange_needs_placement(map.kind);
                let in_section = offset as u32 + symbol.record.value.get();
                match reloc.symbol_type.get() {
                    mold_coff::coff::IMAGE_REL_AMD64_SECREL if dest + 4 <= out.len() => {
                        let current = u32::from_le_bytes(out[dest..dest + 4].try_into().unwrap());
                        let value =
                            if additive { current.wrapping_add(offset as u32) } else { in_section };
                        out[dest..dest + 4].copy_from_slice(&value.to_le_bytes());
                    }
                    mold_coff::coff::IMAGE_REL_AMD64_SECTION if dest + 2 <= out.len() => {
                        out[dest..dest + 2].copy_from_slice(&((gi + 1) as u16).to_le_bytes());
                    }
                    _ => {}
                }
            }
        }
    }
    // Procedure records have to name their enclosing scope and closing record;
    // `symbol_part` ties that chain once the records sit at their final module
    // stream offsets (段階3-RUSTPDB).
    if let Some(map) = types.maps.get(oi) {
        mold_coff::pdb::remap_type_indices(&mut out, map);
    }
    out
}

/// The spans of procedure records whose code never reached the image.
///
/// A procedure names its own body with a `SECREL`/`SECTION` pair. When the
/// section that relocation points at lost a COMDAT fold, nothing was placed for
/// it, and the record -- with everything nested up to its closing record --
/// describes an address no contribution covers. `lld-link` omits those groups
/// (段階4-B-DEFRANGE5: `msvcrt.lib(gs_support.obj)` keeps `__security_init_cookie`
/// in lld's PDB and drops `__get_entropy`, where we kept both).
fn dead_procedure_spans(
    link: &Link<'static>,
    oi: usize,
    input: &Input<'static>,
    section: &mold_coff::reader::Section<'static>,
    sub_start: usize,
    bytes: &[u8],
) -> Vec<std::ops::Range<usize>> {
    // S_GPROC32_ID, S_LPROC32_ID, S_GPROC32, S_LPROC32 open a scope;
    // S_PROC_ID_END and S_END close it (段階4-B-xxvii).
    const OPEN: [u16; 4] = [0x1147, 0x1146, 0x1110, 0x110f];
    const CLOSE: [u16; 2] = [0x114F, 0x0006];
    let mut spans = Vec::new();
    let mut stack: Vec<(usize, bool)> = Vec::new();
    let mut at = 0usize;
    while at + 4 <= bytes.len() {
        let len = u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize;
        let whole = 2 + len;
        if whole < 4 || at + whole > bytes.len() {
            break;
        }
        let kind = u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]);
        if OPEN.contains(&kind) {
            let placed = procedure_is_placed(link, oi, input, section, sub_start, at, whole);
            stack.push((at, placed));
        } else if CLOSE.contains(&kind)
            && let Some((start, false)) = stack.pop()
        {
            spans.push(start..at + whole);
        }
        at += whole;
    }
    spans
}

/// Whether a procedure record's own address relocation names placed code. A
/// record with no such relocation is kept: there is nothing to judge it by.
fn procedure_is_placed(
    link: &Link<'static>,
    oi: usize,
    input: &Input<'static>,
    section: &mold_coff::reader::Section<'static>,
    sub_start: usize,
    at: usize,
    whole: usize,
) -> bool {
    let mut judged = false;
    for reloc in section.relocations {
        let site = reloc.virtual_address.get() as usize;
        if site < sub_start + at || site >= sub_start + at + whole {
            continue;
        }
        if reloc.symbol_type.get() != mold_coff::coff::IMAGE_REL_AMD64_SECREL {
            continue;
        }
        judged = true;
        let Some(symbol) = input.object.symbol_at(reloc.symbol_table_index.get() as usize) else {
            continue;
        };
        let number = symbol.record.section_number.get();
        if number == 0 {
            continue;
        }
        if link.placed[oi].get(number as usize - 1).is_some_and(Option::is_some) {
            return true;
        }
    }
    !judged
}

/// The line-carrying subsections of an input's CodeView, copied with their
/// framing for the tail of its module stream (段階4-B-xxviii).
fn cv_line_sections(link: &Link<'static>, oi: usize, input: &Input<'static>) -> Vec<u8> {
    let mut out = Vec::new();
    for section in input.object.sections.iter().filter(|sec| sec.name == b".debug$S") {
        let maps = mold_coff::pdb::copy_line_sections(section.contents, &mut out);
        // A line block names the function it describes with an offset into a
        // section and a section number: verbatim those are the object's own
        // numbers, and a block naming section 0 makes every `llvm-pdbutil` dump
        // crash with an access violation. Apply the same relocation target the
        // symbol records use (段階4-B-xxxii).
        for reloc in section.relocations {
            let at = reloc.virtual_address.get() as usize;
            let Some(map) = maps.iter().find(|map| at >= map.from && at < map.from + map.len)
            else {
                continue;
            };
            let dest = map.to + (at - map.from);
            let Some(symbol) = input.object.symbol_at(reloc.symbol_table_index.get() as usize)
            else {
                continue;
            };
            let number = symbol.record.section_number.get();
            if number == 0 {
                continue;
            }
            let Some(Some((gi, offset))) = link.placed[oi].get(number as usize - 1).copied() else {
                continue;
            };
            let in_section = offset as u32 + symbol.record.value.get();
            match reloc.symbol_type.get() {
                mold_coff::coff::IMAGE_REL_AMD64_SECREL if dest + 4 <= out.len() => {
                    out[dest..dest + 4].copy_from_slice(&in_section.to_le_bytes());
                }
                mold_coff::coff::IMAGE_REL_AMD64_SECTION if dest + 2 <= out.len() => {
                    out[dest..dest + 2].copy_from_slice(&((gi + 1) as u16).to_le_bytes());
                }
                _ => {}
            }
        }
    }
    out
}

/// The merged type and id streams for the whole link, built from every input's
/// `.debug$T` (段階4-B-xxxiii). An object cites its own type indices; the PDB
/// cites indices in these merged streams, so the map below rewrites the records
/// as they are copied.
fn type_streams(link: &Link<'static>) -> mold_coff::pdb::TypeStreams {
    // The bodies are held back: an object's type records cite each other by the
    // object's own numbers (measured: `LF_BUILDINFO` lists the id records as
    // 0x1006…0x100a), and writing the records without rewriting those interior
    // indices made `llvm-pdbutil dump --symbols` crash with an access violation
    // even with the line subsections still withheld. The parse, the split and
    // the map are in place and covered by unit tests; rewriting the interior
    // indices is 段階4-B-xxxiv (段階4-B-xxxiii).
    const TYPES: bool = true;
    if !TYPES {
        return Default::default();
    }
    let per_input = par_inputs(link.inputs.len(), |oi| {
        let input = &link.inputs[oi];
        let list: Vec<&[u8]> = input
            .object
            .sections
            .iter()
            .filter(|sec| sec.name == b".debug$T")
            .flat_map(|sec| mold_coff::pdb::type_records(sec.contents).unwrap_or_default())
            .collect();
        // What each object could cite, taken loosely: every four-byte word of
        // the object's own CodeView symbols is offered as a possible citation,
        // and the walk then follows its type records, so the kept set is never
        // smaller than the true one and a rewritten citation can never point at
        // a record that was dropped (段階4-TPISIZE6: 64% of our TPI bytes were
        // unreachable).
        let mut reached: HashSet<usize> = HashSet::new();
        let mut queue: Vec<usize> = Vec::new();
        let offer = |value: u32, queue: &mut Vec<usize>, reached: &mut HashSet<usize>| {
            if value < 0x1000 {
                return;
            }
            let position = value as usize - 0x1000;
            if position < list.len() && reached.insert(position) {
                queue.push(position);
            }
        };
        for section in input.object.sections.iter().filter(|sec| sec.name == b".debug$S") {
            let Ok(subs) = mold_coff::pdb::subsections(section.contents) else { continue };
            for sub in subs
                .into_iter()
                .filter(|sub| sub.kind == mold_coff::coff::CV_SECTION_SYMBOL_RECORDS)
            {
                for word in sub.bytes.as_chunks::<4>().0 {
                    offer(u32::from_le_bytes(*word), &mut queue, &mut reached);
                }
            }
        }
        while let Some(position) = queue.pop() {
            for word in list[position].as_chunks::<4>().0 {
                offer(u32::from_le_bytes(*word), &mut queue, &mut reached);
            }
        }
        (list, reached)
    });
    let (records, keep): (Vec<Vec<&[u8]>>, Vec<HashSet<usize>>) = per_input.into_iter().unzip();
    mold_coff::pdb::merge_types_pruned(&records, &keep)
}

/// The byte groups inside each image section, named after the input sections
/// that produced them. The linker's own ranges are left out, as `lld-link`
/// leaves them (段階4-B-xxxv).
fn pdb_groups(link: &Link<'static>) -> Vec<mold_coff::pdb::Group> {
    let mut out: Vec<mold_coff::pdb::Group> = Vec::new();
    for (oi, input) in link.inputs.iter().enumerate() {
        for (si, sec) in input.object.sections.iter().enumerate() {
            let Some((gi, offset)) = link.placed[oi][si] else {
                continue;
            };
            if sec.name.starts_with(b".debug$") {
                continue;
            }
            let name =
                String::from_utf8_lossy(sec.name).split('$').next().unwrap_or_default().to_string();
            let length = sec.contents.len() as u32;
            let characteristics = sec.record.characteristics.get();
            let section = (gi + 1) as u16;
            match out.iter_mut().find(|group| {
                group.section == section
                    && group.name == name
                    && group.characteristics == characteristics
            }) {
                Some(group) => {
                    group.offset = group.offset.min(offset as u32);
                    group.length += length;
                }
                None => out.push(mold_coff::pdb::Group {
                    name,
                    section,
                    offset: offset as u32,
                    length,
                    characteristics,
                }),
            }
        }
    }
    out.sort_by_key(|group| (group.section, group.offset));
    out
}

/// The name a PDB module gets: for an archive member, the path the archive
/// stores inside it, without the archive in front (段階4-NAMES). A plain object
/// keeps its own name.
fn module_display_name(name: &str) -> &str {
    let Some(without) = name.strip_suffix(')') else {
        return name;
    };
    match without.rfind('(') {
        // The last opening parenthesis opens the member name; anything before
        // it -- including parentheses in a directory such as `(x86)` -- is the
        // archive.
        Some(at) => &without[(at + 1)..],
        None => name,
    }
}

/// The object name a PDB module gets: for an archive member, the archive's own
/// path ✓（`lld-link` writes that, not the member display ✓ 段階4-NAMES2 ✓).
fn module_object_name(name: &str) -> &str {
    let Some(without) = name.strip_suffix(')') else {
        return name;
    };
    match without.rfind('(') {
        Some(at) => &without[..at],
        None => name,
    }
}

fn pdb_modules<'a>(
    link: &'a Link<'static>,
    types: &mold_coff::pdb::TypeStreams,
) -> Vec<mold_coff::pdb::Module<'a>> {
    // Copying an input's CodeView records and line subsections looks at no
    // other input, so both run on several threads; the vectors come back in
    // input order, which is the order the module streams are written in
    // (段階4-PARALLEL).
    let debug_input = |oi: usize| {
        link.inputs[oi].object.sections.iter().any(|sec| sec.name.starts_with(b".debug$"))
    };
    let mut symbol_streams = par_inputs(link.inputs.len(), |oi| {
        if debug_input(oi) {
            cv_symbol_records(link, oi, &link.inputs[oi], types)
        } else {
            Vec::new()
        }
    });
    let mut line_streams = par_inputs(link.inputs.len(), |oi| {
        if debug_input(oi) { cv_line_sections(link, oi, &link.inputs[oi]) } else { Vec::new() }
    });
    let mut out = Vec::new();
    for (oi, input) in link.inputs.iter().enumerate() {
        let mut contributions = Vec::new();
        for (si, sec) in input.object.sections.iter().enumerate() {
            let Some((gi, offset)) = link.placed[oi][si] else { continue };
            // `lld-link` puts a JamCRC of the **input section's own bytes** --
            // before relocation -- in the contribution row. Measured on the
            // two-function fixture: the object's `.text`, `.xdata` and `.pdata`
            // hash to 406362758, 1183868784 and 3356481950, which are exactly
            // the numbers its PDB reports; hashing the relocated image bytes
            // gives different values (段階4-B-VS-CROSS).
            let data_crc = mold_coff::pdb::jam_crc(sec.contents);
            contributions.push(mold_coff::pdb::Contribution {
                section: (gi + 1) as u16,
                offset: offset as u32,
                length: sec.contents.len() as u32,
                characteristics: sec.record.characteristics.get(),
                data_crc,
            });
        }
        // An input can lose every section to `/OPT:REF` and still be a module
        // `lld-link` names in the DBI stream with a module stream of its own
        // (measured: 60 CRT members it lists and we did not, 段階4-OPT3). The
        // contributions are simply empty for it, and its procedure records are
        // filtered away by the dead-range check below.
        // Only an input that carries CodeView gets a module stream; the
        // others are named in the DBI stream with an absent stream index,
        // as `lld-link` does. Such an input brings its own symbol records,
        // which the stream holds verbatim (段階4-B-xxii).
        let has_debug_info =
            input.object.sections.iter().any(|sec| sec.name.starts_with(b".debug$"));
        // Nothing of this input reached the image, so no line of it can be
        // stepped through: `lld-link` still names the module but carries no line
        // blocks for it, and copying them inflated the PDB of an `/OPT:REF` link
        // by a third (段階4-OPT4).
        let nothing_placed = contributions.is_empty();
        let symbols =
            if has_debug_info { std::mem::take(&mut symbol_streams[oi]) } else { Vec::new() };
        let lines = if has_debug_info && !nothing_placed {
            std::mem::take(&mut line_streams[oi])
        } else {
            Vec::new()
        };
        // The line bytes and the source-file count stay withheld until this
        // module also gets its global references and the PDB gains the streams
        // `llvm-pdbutil` reads for a file table. Measured in 段階4-B-xxviii: with
        // the line subsections copied and `SourceFileCount` taken from the
        // object's `0xf3` run (one file for the fixture), **every** dump option
        // -- `--modules` included -- crashed with an access violation
        // (0xC0000005), even though the module stream was then byte-for-byte the
        // size of `lld-link`'s (424 B). `pdb::count_source_files` already
        // answers the count, so the missing part is on the global side: the
        // stream that holds the source path and the globals `lld-link` writes
        // (48 B of symbol records for a one-object link, plus a 596-byte
        // `* Linker *` stream). The count stays at zero until those exist.
        // The source files the object names in its CodeView. Line information
        // and the file count go together: the DBI's file info substream holds
        // these names and the per-module counts point into it (段階4-B-xxxi).
        let source_files = if has_debug_info {
            input
                .object
                .sections
                .iter()
                .filter(|sec| sec.name == b".debug$S")
                .flat_map(|sec| mold_coff::pdb::source_files(sec.contents))
                .collect()
        } else {
            Vec::new()
        };
        // The names the line tables point at. The module's own `0xf3` run above
        // is copied as it stands because the copied line subsections index into
        // it, while the DBI's global file table lists only what is referenced
        // (段階4-FILEMAP).
        let referenced_files = if has_debug_info {
            input
                .object
                .sections
                .iter()
                .filter(|sec| sec.name == b".debug$S")
                .flat_map(|sec| {
                    mold_coff::pdb::referenced_source_files(sec.contents).unwrap_or_default()
                })
                .collect()
        } else {
            Vec::new()
        };
        let source_file_count = source_files.len() as u16;
        out.push(mold_coff::pdb::Module {
            // `lld-link` names a module by the path stored inside the archive
            // and keeps the `archive(member)` spelling only in the object-name
            // field: measured on a corpus link, its `Mod` names are the internal
            // paths while the `Obj:` line carries the archive form
            // (段階4-NAMES). Diagnostics such as `/MAP` keep the full name.
            name: module_display_name(&input.name),
            // The object name is the file the member came from: `lld-link` puts
            // the archive itself here, not the `archive(member)` pair we use in
            // diagnostics (measured, 段階4-NAMES2).
            obj_name: module_object_name(&input.name),
            has_debug_info,
            contributions,
            symbols,
            lines,
            source_file_count,
            source_files,
            referenced_files,
        });
    }
    out
}

fn write_map(
    args: &Args,
    link: &Link<'_>,
    sections: &[writer::OutputSection],
    definitions: &HashMap<&[u8], Definition>,
) {
    let path = match args.map.as_deref() {
        Some(name) if !name.is_empty() => PathBuf::from(name),
        _ => {
            let mut name = args.output.clone();
            name.set_extension("map");
            name
        }
    };
    let mut text = format!("{}\n\n", args.output.display());
    text.push_str(" Start         Length     Name                   Class   Object\n");
    let mut pieces: Vec<(usize, usize, String, String, usize, u32)> = Vec::new();
    for (oi, input) in link.inputs.iter().enumerate() {
        for (si, sec) in input.object.sections.iter().enumerate() {
            let Some((gi, offset)) = link.placed[oi][si] else { continue };
            if sec.contents.is_empty() {
                continue;
            }
            pieces.push((
                gi,
                offset,
                display(sec.name).into_owned(),
                input.name.clone(),
                sec.contents.len(),
                sections[gi].characteristics,
            ));
        }
    }
    pieces.sort_by_key(|piece| (piece.0, piece.1, piece.2.clone(), piece.3.clone()));
    for (gi, offset, name, input, len, ch) in &pieces {
        // Segment numbers count from one, as `lld-link`'s map does.
        let segment = *gi + 1;
        // The object is named in quotes: a path holds spaces, and 4-A-xxv
        // measured how a padded column makes a reader guess where one field
        // ends. The column itself is a divergence from `lld-link`, which does
        // not say which input a piece came from.
        text.push_str(&format!(
            " {segment:04x}:{offset:08x} {len:08x}H {name:<24} {:<6} \"{input}\"\n",
            section_class(*ch),
            input = input.replace('"', "'")
        ));
    }
    text.push_str("\n Address         Publics by Value              Lib:Object\n");
    let mut pubs: Vec<(usize, u32, String, String)> = Vec::new();
    for (symbol, def) in definitions {
        if def.file == usize::MAX || def.section == relocate::ABSOLUTE {
            continue;
        }
        pubs.push((
            def.section,
            def.offset,
            String::from_utf8_lossy(symbol).into_owned(),
            link.inputs[def.file].name.clone(),
        ));
    }
    pubs.sort_by_key(|p| (p.0, p.1, p.2.clone(), p.3.clone()));
    for (gi, offset, symbol, origin) in &pubs {
        let segment = *gi + 1;
        // Quoted for the same reason as the pieces above: the name holds
        // spaces, and reading it back out should not depend on column widths.
        text.push_str(&format!(
            " {segment:04x}:{offset:08x}       {symbol:<30} \"{origin}\"\n",
            origin = origin.replace('"', "'")
        ));
    }
    if let Err(err) = std::fs::write(&path, text) {
        fatal!("mold-link: {}: the map could not be written: {err}", path.display());
    }
}

/// The class word `lld-link`'s map puts next to a section.
fn section_class(characteristics: u32) -> &'static str {
    if characteristics & IMAGE_SCN_CNT_CODE != 0 {
        "CODE"
    } else if characteristics & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
        "BSS"
    } else if characteristics & IMAGE_SCN_CNT_INITIALIZED_DATA != 0 {
        "DATA"
    } else {
        "OTHER"
    }
}

/// Replaces every `@file` argument with the arguments written in that file.
/// `link.exe` reads a response file the way a shell splits a command line: at
/// whitespace, with a quoted run kept together -- which is how a name with a
/// space in it survives. A response file may name another; the depth is
/// bounded so a file pointing at itself is reported instead of looping.
fn expand_response(args: Vec<OsString>) -> Result<Vec<OsString>, String> {
    expand_at(args, 0)
}

fn expand_at(args: Vec<OsString>, depth: u32) -> Result<Vec<OsString>, String> {
    let mut out = Vec::new();
    for arg in args {
        let name = match arg.to_string_lossy().strip_prefix('@') {
            Some(name) => name.to_owned(),
            None => {
                out.push(arg);
                continue;
            }
        };
        if name.is_empty() {
            return Err("mold-link: @: a response file name is required".to_owned());
        }
        if depth >= 8 {
            return Err(format!(
                "mold-link: {name}: a response file names response files too deeply"
            ));
        }
        let bytes = match std::fs::read(&name) {
            Ok(bytes) => bytes,
            Err(err) => {
                return Err(format!("mold-link: @{name}: could not be read: {err}"));
            }
        };
        // `rustc` writes its argument file in UTF-16 with a byte-order mark
        // (measured: it begins `ff fe` and holds one quoted argument per line),
        // while a hand-written `.rsp` is plain text. Decode by what the bytes
        // say rather than by the name.
        let mut text = match decode_response(&bytes) {
            Ok(text) => text,
            Err(err) => {
                return Err(format!("mold-link: @{name}: its contents are not valid text: {err}"));
            }
        };
        // `link.exe` and editors both leave a byte-order mark on occasion.
        if let Some(rest) = text.strip_prefix('\u{feff}') {
            text = rest.to_owned();
        }
        // Spliced in place: what a file contributes sits where the `@` stood,
        // so the link sees the order the build system wrote.
        let tokens = split_response(&text).into_iter().map(OsString::from).collect();
        out.extend(expand_at(tokens, depth + 1)?);
    }
    Ok(out)
}

/// Splits a response file into arguments: whitespace separates them, and a
/// run inside double quotes is one argument even with spaces in it.
fn split_response(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut token = String::new();
    let mut quoted = false;
    let mut started = false;
    for ch in text.chars() {
        if ch == '"' {
            quoted = !quoted;
            started = true;
            continue;
        }
        if !quoted && ch.is_ascii_whitespace() {
            if started {
                out.push(std::mem::take(&mut token));
                started = false;
            }
            continue;
        }
        token.push(ch);
        started = true;
    }
    if started {
        out.push(token);
    }
    out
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
        // Moveable unless told otherwise, as `link.exe` and `lld-link` are:
        // the link writes base relocations for every field that holds an
        // address. `/FIXED` strips the need for them, and is what the stage-1
        // tests ask for.
        is_fixed: false,
        inputs: Vec::new(),
        default_libs: Vec::new(),
        aliases: Vec::new(),
        merge: Vec::new(),
        disallow_libs: Vec::new(),
        include: Vec::new(),
        library_paths: Vec::new(),
        no_default_libs: false,
        nx_compat: true,
        debug: false,
        map: None,
        pdb: None,
        opt_ref: None,
        opt_icf: None,
    };

    // Response files first: everything after this point sees one flat list of
    // arguments, whichever file each came from.
    let args = expand_response(args.into_iter().collect())?;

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
            // `/NXCOMPAT` says the image can run with data execution
            // prevention. It is already the default, so the option only ever
            // takes the declaration away (`:NO`) -- measured against
            // `lld-link`, whose `DllCharacteristics` go from `0x8160` to
            // `0x8060` for exactly that.
            "NXCOMPAT" => {
                let yes_or_no = value.map(str::to_ascii_uppercase);
                a.nx_compat = match yes_or_no.as_deref() {
                    None | Some("YES") => true,
                    Some("NO") => false,
                    Some(other) => {
                        return Err(format!("mold-link: /NXCOMPAT:{other}: YES or NO only"));
                    }
                };
            }
            // `/DEBUG` asks for debugging information. What it asks for -- a
            // PDB -- is stage 4; the option is taken now so that a real Cargo
            // command line reaches the link instead of stopping at it.
            // `/DEBUG:NONE` says there is none. `lld-link` writes no PDB at all
            // for it (measured: lld left a 1,024 B image and no PDB, where we
            // wrote a 57,344 B one), and the timing comparison in stage 4
            // depends on that difference being honoured. The other spellings --
            // bare, `:FULL`, `:PARTIAL` -- ask for the debug information we
            // write (段階4-TIMING).
            "DEBUG" => a.debug = !value.is_some_and(|v| v.eq_ignore_ascii_case("NONE")),
            // `/MAP[:<file>]` describes what the image holds. Bytes in an image
            // are relocated, so a text map is the only way to compare, input by
            // input, what two linkers put in (4-A-xix). An unsaid name means
            // the output name with a `.map` extension, as `lld-link` does.
            "MAP" => a.map = Some(value.unwrap_or_default().to_owned()),
            // `/PDB:<file>`: the name to point the debug directory at.
            "PDB" => a.pdb = Some(unquote(need()?).to_owned()),
            // `/OPT:REF,NOICF`: a comma-separated list of decisions. They are
            // recorded apart because they are apart, and implemented later;
            // an unrecognised word is named rather than silently kept.
            "OPT" => {
                for word in need()?.split(',') {
                    match word.to_ascii_uppercase().as_str() {
                        "REF" => a.opt_ref = Some(true),
                        "NOREF" => a.opt_ref = Some(false),
                        "ICF" => a.opt_icf = Some(true),
                        "NOICF" => a.opt_icf = Some(false),
                        other => {
                            eprintln!("mold-link: /OPT:{other} on the command line is ignored");
                        }
                    }
                }
            }
            // Visualiser hints and the path written into a PDB: both belong to
            // the debug output that comes in stage 4, and both need an
            // argument so a mistyped command line still says so.
            "NATVIS" | "PDBALTPATH" => {
                need()?;
            }
            // `/NODEFAULTLIB` asks that the linker not choose libraries on
            // the program's behalf, which is what an object's `.drectve`
            // section does. Libraries named out loud still link.
            "NODEFAULTLIB" => a.no_default_libs = true,
            // A library to search for whether or not it is named as an
            // input. `libcmt` and `libcmt.lib` name the same file, and
            // `link.exe` quotes the name when it contains a space.
            "DEFAULTLIB" => a.default_libs.push(unquote(need()?).to_owned()),
            // A name the program asks for that nothing defines, answered with
            // another name: `/ALTERNATENAME:wanted=real`. The CRT uses this
            // for the hooks it wants a program to call without any object
            // having to provide them.
            "ALTERNATENAME" => a.aliases.push(parse_alias(need()?)?),
            // Move the bytes of one output section into another. The CRT asks
            // for this in its directives (`/MERGE:.rtc=.rdata` in
            // `initsect.obj`, `/merge:.CRT=.rdata` in `initializers.obj`), and
            // the option name reaches us in either spelling because the
            // directive parser folds it to upper case.
            "MERGE" => a.merge.push(parse_merge(need()?)?),
            // A library the link must not open, however it was asked for.
            "DISALLOWLIB" => a.disallow_libs.push(unquote(need()?).to_owned()),
            // A reference the link has to make even though no object asks:
            // `/INCLUDE:<symbol>`.
            "INCLUDE" => a.include.push(unquote(need()?).to_owned()),
            // `/THROWINGNEW`: accepted, no effect measured. `lld-link` takes it
            // on the command line and writes the same image with or without it;
            // it does not recognise the `:NO` form and reads that as an input
            // file, which we do not imitate.
            "THROWINGNEW" => {
                let _ = value;
            }
            // `/GUARDSYM:<symbol>,S`: read and set aside. `lld-link` does not
            // pull a member for it (measured in the guard-symbol test); the
            // table it feeds is `/GUARD:CF`, which is not implemented yet.
            "GUARDSYM" => {
                let _ = unquote(need()?);
            }
            "LIBPATH" => a.library_paths.push(PathBuf::from(need()?)),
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
            // `/INCREMENTAL:NO` asks for what a plain link already is, so it
            // changes nothing. A bare `/INCREMENTAL` is answered the way
            // `lld-link` answers it -- a warning that reference elimination is
            // on, not a refusal -- because build systems pass it to linkers that
            // cannot honour it (measured: lld exits 0 with `ignoring
            // '/incremental' because REF is enabled; use '/opt:noref' to
            // disable`). lld reads `/INCREMENTAL:YES` as a file name and fails;
            // we take it as the same request as a bare `/INCREMENTAL`.
            "INCREMENTAL" => match value.map(str::to_ascii_uppercase).as_deref() {
                None | Some("YES") | Some("TRUE") | Some("ON") => {
                    eprintln!(
                        "mold-link: warning: ignoring '/incremental' because REF is \
                             enabled; use '/opt:noref' to disable"
                    );
                }
                Some("NO") | Some("FALSE") | Some("OFF") => {}
                Some(other) => {
                    return Err(format!("mold-link: /INCREMENTAL:{other}: YES or NO only"));
                }
            },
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
    // An unsaid entry point follows the subsystem, as `lld-link` does: measured
    // on the same object holding both, a console link entered at
    // `mainCRTStartup` (exit 42) and a WINDOWS link at `WinMainCRTStartup`
    // (exit 43). The name is then looked for in the libraries like any other,
    // which is how a Cargo command line -- which never says `/ENTRY:` -- links.
    if a.entry.is_none() {
        a.entry = Some(
            match a.subsystem {
                IMAGE_SUBSYSTEM_WINDOWS_GUI => "WinMainCRTStartup",
                _ => "mainCRTStartup",
            }
            .to_owned(),
        );
    }
    Ok(Command::Link(Box::new(a)))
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
    /// The member's bytes, kept so the object is read only when the link takes
    /// the member (段階4-TIMING: opening every member of every library cost more
    /// than the whole search that follows it).
    data: &'a [u8],
    object: Option<reader::Object<'a>>,
    taken: bool,
}

/// The two names of `/ALTERNATENAME:A=B`. An alias with no `=`, or with
/// either half missing, is a mistake in the command line rather than
/// something to guess at.
fn parse_alias(value: &str) -> Result<(String, String), String> {
    let (from, to) = value
        .split_once('=')
        .ok_or_else(|| format!("mold-link: /ALTERNATENAME:{value}: expected OLD=NEW"))?;
    if from.is_empty() || to.is_empty() {
        return Err(format!("mold-link: /ALTERNATENAME:{value}: both names are needed"));
    }
    Ok((unquote(from).to_owned(), unquote(to).to_owned()))
}

/// `/MERGE:.from=.to`: the two section names a merge needs. A directive with
/// one name and no `=` is not a merge anyone meant, so it is refused by name
/// rather than guessed at.
fn parse_merge(value: &str) -> Result<(String, String), String> {
    let (from, to) = value
        .split_once('=')
        .ok_or_else(|| format!("mold-link: /MERGE:{value}: expected FROM=TO"))?;
    if from.is_empty() || to.is_empty() {
        return Err(format!("mold-link: /MERGE:{value}: both section names are needed"));
    }
    Ok((unquote(from).to_owned(), unquote(to).to_owned()))
}

/// A library the link may reach for without being named as an input: asked
/// for by `/DEFAULTLIB:`, by an archive's directive member, or by a
/// `.drectve` section an object carries. The same directives also carry
/// Reads a response file's bytes as text: UTF-16 when it carries a byte-order
/// mark -- which is how `rustc` spells its argument file (measured `ff fe`, one
/// quoted argument per line) -- and UTF-8 otherwise.
fn decode_response(bytes: &[u8]) -> Result<String, String> {
    if bytes.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16(&units).map_err(|err| err.to_string());
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16(&units).map_err(|err| err.to_string());
    }
    String::from_utf8(bytes.to_vec()).map_err(|err| err.utf8_error().to_string())
}

/// A version spelled with dots, compared as numbers: `14.16.27023` is one step
/// newer than `14.9.0`, which a text comparison gets backwards. A name with no
/// leading number (`bin`, `x64`, a stray file) has no key and is not a
/// candidate.
fn version_key(name: &str) -> Vec<u64> {
    let mut parts = Vec::new();
    for part in name.split('.') {
        match part.parse::<u64>() {
            Ok(value) => parts.push(value),
            Err(_) => return Vec::new(),
        }
    }
    parts
}

/// `/ALTERNATENAME:A=B`, which is a name rather than a file, so it lives
/// here too: these are the promises the inputs make about the link.
struct DefaultLibraries {
    /// Names still to open, in the order they were asked for.
    queue: VecDeque<String>,
    /// Names already asked for, folded to lower case: opening a library once
    /// is enough, and a library whose objects ask for itself does not loop.
    /// A trailing `.lib` is not part of the name, because `/DEFAULTLIB:libcmt`
    /// and a directive's `libcmt.lib` are the same library.
    seen: HashSet<String>,
    /// Libraries already opened, by the path they resolved to: two names in
    /// different search directories can lead to one file, and reading it
    /// twice would make every symbol in it a duplicate.
    opened: HashSet<String>,
    /// Directories named by `/LIBPATH:`, searched after the current one.
    paths: Vec<PathBuf>,
    /// Whether the inputs themselves may ask. `/NODEFAULTLIB` says no; a name
    /// given on the command line still counts, because refusing to link what
    /// the user wrote out loud is not what the option asks for.
    from_objects: bool,
    /// `/ALTERNATENAME:A=B`, keyed by A: the name a request for A is answered
    /// with. The first promise for a name wins, so a file that repeats a
    /// directive cannot change the link by arriving later.
    aliases: HashMap<Vec<u8>, Vec<u8>>,
    /// Libraries the link must not open, folded the same way as `seen`. The
    /// static CRT names the DLL runtime here (`/disallowlib:msvcrt.lib` in
    /// `initializers.obj`), so the choice between the two is made by the
    /// inputs rather than by luck.
    disallowed: HashSet<String>,
    /// Section merges the inputs and the command line asked for, in the order
    /// they were asked for.
    merges: Vec<(Vec<u8>, Vec<u8>)>,
    /// Names a link must ask for even though nothing refers to them, from
    /// `/INCLUDE:` on the command line or in an input's directives.
    forces: Vec<Vec<u8>>,
}

impl DefaultLibraries {
    fn new(args: &Args) -> Self {
        let mut me = Self {
            queue: VecDeque::new(),
            seen: HashSet::new(),
            opened: HashSet::new(),
            paths: Self::search_dirs(
                &args.library_paths,
                std::env::var_os("LIB").as_deref(),
                &Self::installed_library_dirs(&Self::program_file_roots()),
            ),
            from_objects: !args.no_default_libs,
            aliases: HashMap::new(),
            disallowed: HashSet::new(),
            merges: Vec::new(),
            forces: Vec::new(),
        };
        for name in &args.include {
            me.force(name.as_bytes());
        }
        // A refusal is recorded before any name is asked for, so the order of
        // `/DISALLOWLIB:` and `/DEFAULTLIB:` on the command line cannot change
        // the link.
        for name in &args.disallow_libs {
            me.disallow(name);
        }
        // `link.exe` and `lld-link` fold the x64 unwind data into `.rdata`, so
        // the reference image has no `.xdata` of its own; the section map, the
        // contributions and the DBI all line up once the same fold is made
        // (段階4-B-xxxv). Explicit `/MERGE:` requests are applied after this.
        me.merges.push((b".xdata".to_vec(), b".rdata".to_vec()));
        // `link.exe` and `lld-link` fold uninitialized data into `.data`; the
        // layout applies a `.bss` fold after every other merge so the zeros sit
        // at the end of whichever section takes them (`mergeSections` in LLVM's
        // `Writer.cpp`, 段階4-B-xxxv).
        me.merges.push((b".bss".to_vec(), b".data".to_vec()));
        // TLS data joins `.data` too. The fold only works because a `.tls`
        // piece is placed at the front of the section that takes it: the loader
        // reads the TLS template from that section's start (段階4-B-xxxv).
        me.merges.push((b".tls".to_vec(), b".data".to_vec()));
        for (from, to) in &args.merge {
            me.merges.push((from.as_bytes().to_vec(), to.as_bytes().to_vec()));
        }
        for (from, to) in &args.aliases {
            me.alias(from.as_bytes(), to.as_bytes());
        }
        for name in &args.default_libs {
            me.ask(name);
        }
        me
    }

    /// Where a library is looked for. `lld-link` was measured on three
    /// settings: with `LIB` unset it finds the CRT and SDK libraries on its
    /// own, with `LIB` set to a directory that holds nothing it fails to find
    /// them, and with `LIB` set to the real directories it finds them without
    /// any `/LIBPATH:`. So `LIB`, when present, joins the search and the
    /// toolchain's own locations are left out; when it is absent, the installed
    /// locations are searched -- which is what a plain shell needs, because
    /// `cargo build` says nothing about where the libraries live.
    ///
    /// `/LIBPATH:` comes first, then `LIB` or the installed locations, and a
    /// directory named twice is searched once: where a name is found must not
    /// depend on how the same directory was written down.
    fn search_dirs(
        library_paths: &[PathBuf],
        lib: Option<&std::ffi::OsStr>,
        installed: &[PathBuf],
    ) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let mut add = |dir: PathBuf| {
            if !out.iter().any(|held| held == &dir) {
                out.push(dir);
            }
        };
        for dir in library_paths {
            add(dir.clone());
        }
        match lib {
            Some(lib) => {
                for entry in std::env::split_paths(lib) {
                    if !entry.as_os_str().is_empty() {
                        add(entry);
                    }
                }
            }
            None => {
                for dir in installed {
                    add(dir.clone());
                }
            }
        }
        out
    }

    /// The library directories of a toolchain installed the published way.
    /// Measured on this machine: a plain shell has no `LIB`, no
    /// `WindowsSdkDir` and no `VCINSTALLDIR`, and the `VisualStudio\SxS\VS7`
    /// registry key that `lld-link` can read is absent for Visual Studio 18 --
    /// but the libraries are where the published layout says:
    /// `<ProgramFiles(x86)>\Windows Kits\10\Lib\<version>\{ucrt,um}\x64` and
    /// `<ProgramFiles>\Microsoft Visual Studio\<year>\<edition>\VC\Tools\MSVC\
    /// <version>\lib\x64`. Two toolchains are installed here (`14.16.27023` and
    /// `14.50.35717`), so the highest is taken -- compared as dotted numbers,
    /// because `14.9` is older than `14.16` and a text sort says the opposite.
    fn installed_library_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for root in roots {
            let kits = root.join("Windows Kits").join("10").join("Lib");
            if let Some(version) = Self::highest_directory(&kits) {
                for part in ["ucrt", "um"] {
                    let dir = kits.join(&version).join(part).join("x64");
                    if dir.is_dir() {
                        out.push(dir);
                    }
                }
            }
            let studio = root.join("Microsoft Visual Studio");
            if let Some(dir) = Self::highest_msvc_lib(&studio) {
                out.push(dir);
            }
        }
        out
    }

    /// The roots the installed layout hangs under. The registry is not read:
    /// measured here, it holds no usable Visual Studio key.
    fn program_file_roots() -> Vec<PathBuf> {
        let mut out = Vec::new();
        for name in ["ProgramFiles(x86)", "ProgramFiles"] {
            if let Some(value) = std::env::var_os(name) {
                let path = PathBuf::from(value);
                if path.is_dir() {
                    out.push(path);
                }
            }
        }
        out
    }

    /// The version-like name highest among a directory's entries, compared as
    /// dotted numbers (`14.16.27023` beats `14.9.0`); a tie in version is
    /// broken by the path so the answer does not waver between runs.
    fn highest_directory(parent: &Path) -> Option<String> {
        let mut best: Option<(Vec<u64>, String)> = None;
        let Ok(entries) = std::fs::read_dir(parent) else { return None };
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let key = version_key(&name);
            if key.is_empty() {
                continue;
            }
            if best.as_ref().is_none_or(|(held, _)| &key > held) {
                best = Some((key, name));
            }
        }
        best.map(|(_, name)| name)
    }

    /// `<studio>\<year>\<edition>\VC\Tools\MSVC\<version>\lib\x64`, taking the
    /// highest version across every year and edition installed.
    fn highest_msvc_lib(studio: &Path) -> Option<PathBuf> {
        let mut best: Option<(Vec<u64>, PathBuf)> = None;
        let Ok(years) = std::fs::read_dir(studio) else { return None };
        for year in years.flatten() {
            let year_dir = year.path();
            if !year_dir.is_dir() {
                continue;
            }
            let Ok(editions) = std::fs::read_dir(&year_dir) else { continue };
            for edition in editions.flatten() {
                let tools = edition.path().join("VC").join("Tools").join("MSVC");
                let Some(version) = Self::highest_directory(&tools) else { continue };
                let dir = tools.join(version.clone()).join("lib").join("x64");
                if !dir.is_dir() {
                    continue;
                }
                let key = version_key(&version);
                if best.as_ref().is_none_or(|(held, _)| key > *held) {
                    best = Some((key, dir));
                }
            }
        }
        best.map(|(_, dir)| dir)
    }

    /// The name a library is known by: folded to lower case, without a
    /// trailing `.lib`, because `/DEFAULTLIB:libcmt` and a directive's
    /// `libcmt.lib` name one file.
    fn lib_key(name: &str) -> String {
        let name = name.trim();
        name.rsplit_once('.')
            .map_or(name, |(head, ext)| if ext.eq_ignore_ascii_case("lib") { head } else { name })
            .to_ascii_lowercase()
    }

    /// Records a name the link has to ask for. Asked once is enough: the same
    /// name forced twice would only pull a second definition of it.
    fn force(&mut self, name: &[u8]) {
        if name.is_empty() || self.forces.iter().any(|held| held == name) {
            return;
        }
        self.forces.push(name.to_vec());
    }

    /// Keeps a library from being opened, and drops it if it was already
    /// waiting to be opened.
    fn disallow(&mut self, name: &str) {
        let key = Self::lib_key(name);
        if key.is_empty() {
            return;
        }
        self.disallowed.insert(key.clone());
        self.queue.retain(|waiting| Self::lib_key(waiting) != key);
    }

    /// Records that a library was given as an input, so the search for a
    /// default library of the same name does not open the file a second time.
    /// `lld-link` reads a file once; opening it twice makes every symbol in it
    /// look like a duplicate -- measured with an explicit `libcmt.lib` plus the
    /// CRT's own `/DEFAULTLIB:libcmt`, where we reported one member as defining
    /// a symbol in conflict with itself (段階2).
    fn mark_given(&mut self, path: &Path) {
        let Some(name) = path.file_name() else {
            return;
        };
        let key = Self::lib_key(&name.to_string_lossy());
        if !key.is_empty() {
            self.seen.insert(key);
        }
    }

    /// Records one library to search for.
    fn ask(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let key = Self::lib_key(name);
        if self.disallowed.contains(&key) {
            return;
        }
        if self.seen.insert(key) {
            self.queue.push_back(name.to_owned());
        }
    }

    /// Promises one name where another is asked for. The first promise for a
    /// name wins, so the link does not depend on which file said it last.
    fn alias(&mut self, from: &[u8], to: &[u8]) {
        if from.is_empty() || to.is_empty() {
            return;
        }
        self.aliases.entry(from.to_vec()).or_insert_with(|| to.to_vec());
    }

    /// The names a request is pointed at, following chains of aliases. A
    /// chain that comes back to a name it has visited stops there: a
    /// directive that means nothing must not spin the link.
    fn aliases_for(&self, name: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        let mut seen: HashSet<&[u8]> = HashSet::new();
        seen.insert(name);
        let mut current = name;
        while let Some(target) = self.aliases.get(current) {
            if !seen.insert(target.as_slice()) {
                break;
            }
            out.push(target.as_slice());
            current = target;
        }
        out
    }

    /// Every name that has been promised an answer.
    fn alias_names(&self) -> Vec<&[u8]> {
        self.aliases.keys().map(Vec::as_slice).collect()
    }

    /// Reads a list of `link.exe` options written into a `.drectve` section
    /// or an archive's directive member. The libraries they ask for are
    /// honoured; anything else is named on stderr rather than dropped in
    /// silence, because a quietly ignored directive looks like a link that
    /// chose different libraries.
    fn note_options(&mut self, label: &str, text: &[u8]) {
        let Ok(text) = std::str::from_utf8(text) else {
            eprintln!("mold-link: {label}: its linker directives are not valid text");
            return;
        };
        for option in split_options(text) {
            let (name, value) = match option.split_once(':') {
                Some((name, value)) => (name.to_ascii_uppercase(), Some(value)),
                None => (option.to_ascii_uppercase(), None),
            };
            match name.as_str() {
                "/DEFAULTLIB" => {
                    if let Some(value) = value.filter(|_| self.from_objects) {
                        self.ask(unquote(value));
                    }
                }
                "/ALTERNATENAME" => {
                    // An alias is a promise about names, not a library chosen
                    // for the program, so `/NODEFAULTLIB` does not silence it.
                    // The pair can be quoted as one token, which is how a
                    // directive with spaces in a name is written.
                    if let Some(value) = value
                        && let Ok((from, to)) = parse_alias(unquote(value))
                    {
                        self.alias(from.as_bytes(), to.as_bytes());
                    }
                }
                "/NODEFAULTLIB" => self.from_objects = false,
                "/DISALLOWLIB" => {
                    // A refusal is about which libraries may be opened at all,
                    // not about who asked, so `/NODEFAULTLIB` does not switch
                    // it off: the static CRT uses it to keep the DLL runtime
                    // out of a static-CRT link.
                    if let Some(value) = value {
                        self.disallow(unquote(value));
                    }
                }
                "/INCLUDE" => {
                    // A forced reference is about what the link asks for, not
                    // about who chooses libraries, so `/NODEFAULTLIB` does not
                    // switch it off.
                    if let Some(value) = value {
                        self.force(unquote(value).as_bytes());
                    }
                }
                "/THROWINGNEW" => {
                    // `libcmt.lib(new_scalar.obj)` carries it. Measured on a
                    // pair of fixtures: the directive alone pulls no member,
                    // and `lld-link` writes the same 1,024-byte image with or
                    // without it, so reading and setting it aside matches what
                    // the reference linker does here. What it is meant to choose
                    // -- the throwing or non-throwing `operator new` -- is asked
                    // by name elsewhere in a real link, so it stays unconfirmed.
                    let _name = value.map(unquote);
                }
                "/GUARDSYM" => {
                    // `/GUARDSYM:<name>,S` names a function the control-flow
                    // guard table describes. The CRT uses it -- `libvcruntime.lib`
                    // carries six, `libucrt.lib` one -- and it is tempting to read
                    // it as a forced reference, but that was measured and is not
                    // what `lld-link` does: with `/GUARDSYM:guardfn,S` in an
                    // object's `.drectve` and a member defining `guardfn` in a
                    // library, lld leaves that member out (`link/tests/guardsym.rs`).
                    // The directive is therefore read and set aside; what the
                    // guard-support members in a real image are pulled by is an
                    // ordinary reference. Emitting the guard table itself is
                    // `/GUARD:CF`, which we do not implement yet.
                    let _name = value.map(unquote);
                }
                "/MERGE" => {
                    if let Some(value) = value {
                        match parse_merge(unquote(value)) {
                            Ok((from, to)) => {
                                self.merges.push((from.into_bytes(), to.into_bytes()))
                            }
                            Err(err) => eprintln!("mold-link: {label}: {err}"),
                        }
                    }
                }
                other => {
                    eprintln!("mold-link: {label}: {other} in a linker directive is ignored");
                }
            }
        }
    }

    /// The file a library name refers to: as given, and with `.lib` added
    /// when it has no extension, in the current directory and then in each
    /// `/LIBPATH:` in the order they were given.
    fn locate(&self, name: &str) -> Option<PathBuf> {
        let mut tried = vec![name.to_owned()];
        if Path::new(name).extension().is_none() {
            tried.push(format!("{name}.lib"));
        }
        for dir in std::iter::once(PathBuf::from(".")).chain(self.paths.iter().cloned()) {
            for candidate in &tried {
                let path = dir.join(candidate);
                if path.is_file() {
                    return Some(path);
                }
            }
        }
        None
    }
}

/// Splits a linker-directive string into options: separated by whitespace,
/// with a quoted argument kept together.
fn split_options(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == bytes.len() {
            break;
        }
        let start = i;
        let mut quoted = false;
        while i < bytes.len() && (!bytes[i].is_ascii_whitespace() || quoted) {
            if bytes[i] == b'"' {
                quoted = !quoted;
            }
            i += 1;
        }
        out.push(&text[start..i]);
    }
    out
}

/// The text inside the quotes `/DEFAULTLIB:"libcmt.lib"` puts around a name.
fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value)
}

/// Opens every library the link has been asked for and not opened yet, and
/// notes the directives they carry.
fn load_pending(
    defaults: &mut DefaultLibraries,
    inputs: &mut Vec<Input<'static>>,
    libraries: &mut Vec<Library<'static>>,
    timers: &Timers,
) {
    while let Some(name) = defaults.queue.pop_front() {
        let mut t_locate = timers.start("locate");
        let found = defaults.locate(&name);
        t_locate.stop();
        let Some(path) = found else {
            fatal!(
                "mold-link: {name}: no library of that name was found (searched the current \
                 directory and {} /LIBPATH: directories)",
                defaults.paths.len()
            );
        };
        // Two names, or the same name from two directories, can lead to one
        // file. Reading it twice would make each of its symbols a clash with
        // itself.
        if !defaults.opened.insert(path.display().to_string().to_ascii_lowercase()) {
            continue;
        }
        read_inputs(&[path], defaults, inputs, libraries, timers);
    }
}

/// Opens and parses each input. The format is decided by what is in the
/// file, not by its name: a `.lib` that is an archive is read as one, and an
/// input named `.obj` that turns out to be something else is refused by
/// `reader::parse`.
fn read_inputs(
    paths: &[PathBuf],
    defaults: &mut DefaultLibraries,
    inputs: &mut Vec<Input<'static>>,
    libraries: &mut Vec<Library<'static>>,
    timers: &Timers,
) {
    for path in paths {
        // A library named out loud counts as asked for: a directive asking for
        // the same name must not open it again.
        if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("lib")) {
            defaults.mark_given(path);
        }
        // A name given without a directory is a request to search for it, as
        // `lld-link` treats it (measured: the same input list written with a
        // bare `kernel32.lib` links when the search holds the file, and fails
        // when it does not). Anything with a path in it is opened where it
        // says, so a mistyped directory is never quietly replaced.
        let searched = path.components().count() == 1
            && path.extension().is_none_or(|ext| ext.eq_ignore_ascii_case("lib"));
        let resolved = match path.as_os_str().to_str() {
            Some(text) if searched => match defaults.locate(text) {
                Some(found) => found,
                None => path.clone(),
            },
            _ => path.clone(),
        };
        let name = resolved.display().to_string();
        let mut t_file = timers.start("arch_open");
        let Some(mf) = MappedFile::open(&resolved) else {
            if searched {
                fatal!(
                    "mold-link: cannot open {name}: it is not in the current directory, nor in the {} librar{} named by /LIBPATH: or LIB",
                    defaults.paths.len(),
                    if defaults.paths.len() == 1 { "y" } else { "ies" }
                );
            }
            fatal!("mold-link: cannot open {name}");
        };
        t_file.stop();
        if !archive::is_archive(mf.data()) {
            match reader::parse(&name, mf.data()) {
                Ok(object) => {
                    note_drectve(defaults, &name, &object);
                    note_weak_externals(defaults, &object);
                    inputs.push(Input { name, object });
                }
                Err(err) => fatal!("{err}"),
            }
            continue;
        }

        let mut t_arch = timers.start("arch_parse");
        let parsed = match archive::Archive::parse(&name, mf.data()) {
            Ok(parsed) => parsed,
            Err(err) => fatal!("{err}"),
        };
        t_arch.stop();
        let mut library =
            Library { name, members: Vec::new(), symbols: HashMap::new(), imports: HashMap::new() };
        let mut t_members = timers.start("arch_members");
        for member in parsed.objects() {
            library.members.push(Candidate {
                name: member.name.clone(),
                data: member.data,
                object: None,
                taken: false,
            });
        }
        t_members.stop();
        // The archive's own index says which member answers which name, so a
        // member is not read as an object until the link takes it (段階4-LAZYMEM).
        // A library written without a usable index still has to be scanned member
        // by member, which the fallback below does.
        let mut t_index = timers.start("arch_index");
        for (symbol, position) in parsed.symbols() {
            library.symbols.entry(symbol).or_insert(position);
        }
        t_index.stop();
        if library.symbols.is_empty() {
            if std::env::var_os("MOLD_TRACE_MEMBERS").is_some() {
                let heads: Vec<usize> = parsed.objects().map(|m| m.offset).collect();
                let raw = parsed.index.map_or_else(
                    || "none".to_owned(),
                    |b| {
                        let count = if b.len() >= 4 {
                            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
                        } else {
                            0
                        };
                        format!("length={} words={count}", b.len())
                    },
                );
                eprintln!(
                    "mold-link: {} has no usable symbol index ({}); reading every member of {}",
                    library.name,
                    raw,
                    heads.len(),
                );
            }
            let mut t_fallback = timers.start("arch_fallback");
            for (index, member) in parsed.objects().enumerate() {
                let label = format!("{}({})", library.name, display(&member.name));
                let object = match reader::parse(&label, member.data) {
                    Ok(object) => object,
                    Err(err) => fatal!("{err}"),
                };
                for sym in &object.symbols {
                    if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                        && reader::is_defined(sym)
                    {
                        library.symbols.entry(sym.name).or_insert(index);
                    }
                }
                note_drectve(defaults, &label, &object);
                note_weak_externals(defaults, &object);
                library.members[index].object = Some(object);
            }
            t_fallback.stop();
        }

        let mut t_imports = timers.start("arch_imports");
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

        t_imports.stop();
        // A member that is neither an object nor an import stub can be one of
        // the archive's directives: `/DEFAULTLIB:"libcmt.lib"` asks for a
        // library the command line never named.
        for member in parsed.members.iter().filter(|m| !m.is_object && !m.is_import) {
            if member.data.starts_with(b"/") {
                let label = format!("{}({})", library.name, display(&member.name));
                defaults.note_options(&label, member.data);
            }
        }

        libraries.push(library);
    }
}

/// The weak externals of an object: names it asks for that mean another name
/// when nothing else answers them. They go through the same promises
/// `/ALTERNATENAME:` makes, so a fallback is looked for in the same place as
/// a directive's, and is only used where nothing else defines the name.
fn note_weak_externals(defaults: &mut DefaultLibraries, object: &reader::Object<'static>) {
    for (name, alternate) in object.weak_externals() {
        defaults.alias(name, alternate);
    }
}

/// The libraries an object asks for in its `.drectve` section. The name is
/// matched by prefix because an assembler may split the section into
/// `.drectve$...` pieces, which a linker merges before reading.
fn note_drectve(defaults: &mut DefaultLibraries, label: &str, object: &reader::Object<'static>) {
    for section in &object.sections {
        if section.name.starts_with(b".drectve") {
            defaults.note_options(label, section.contents);
        }
    }
}

/// Whether any library can answer this name as it stands -- as code to place,
/// or as an import. An alias is only followed when nothing can.
fn offers(libraries: &[Library<'_>], name: &[u8]) -> bool {
    libraries.iter().any(|library| {
        library.symbols.contains_key(name) || library.imports.contains_key(import_name(name))
    })
}

/// The names an input answers.
fn defines_of<'i>(input: &'i Input<'static>) -> impl Iterator<Item = &'static [u8]> + 'i {
    input
        .object
        .symbols
        .iter()
        .filter(|s| {
            s.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                // A common is a definition: asking an archive for the name takes
                // a second definition of it, which is what pulled
                // `libcmt.lib(tlsdyn.obj)`, a member `lld-link` never reads.
                && (reader::is_defined(s) || reader::is_common(s))
        })
        .map(|s| s.name)
}

/// The names an input refers to without defining them, each with whether the
/// reference can be answered by a jump through the import address table. Such
/// a reference to an imported function is answered by a thunk; a reference
/// that needs the address itself is answered by the slot in the table, and
/// the difference decides whether a thunk is written.
fn references_of(input: &Input<'static>) -> Vec<(&'static [u8], bool)> {
    let mut out: Vec<(&'static [u8], bool)> = Vec::new();
    for sym in &input.object.symbols {
        if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
            && !reader::is_defined(sym)
            && !reader::is_common(sym)
        {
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
            let thunkable = relocate::is_thunkable(reloc.symbol_type.get());
            match out.iter_mut().find(|(name, _)| *name == sym.name) {
                Some(entry) => entry.1 |= thunkable,
                None => out.push((sym.name, thunkable)),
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
    libraries: &mut Vec<Library<'static>>,
    defaults: &mut DefaultLibraries,
    entry: &str,
    timers: &Timers,
) -> Vec<Imported> {
    // Keyed by the DLL's name folded to lower case, which is how the loader
    // matches it, then by the imported name: two objects importing the same
    // name from the same DLL share one entry, and the tables come out in the
    // same order every run. The value is how the DLL is spelled, the hint the
    // library gave, and whether a thunk is needed.
    type Taken = (Vec<u8>, u16, bool);
    let mut taken: BTreeMap<(Vec<u8>, Vec<u8>), Taken> = BTreeMap::new();

    // What the link defines and what it still needs, kept up to date as members
    // are taken instead of rebuilt on every pass. Re-walking the symbols and
    // relocations of every input for each pass cost more than the whole search
    // (段階4-LAZYMEM3: 24 ms of 13 passes). `relative` records whether a name was
    // asked for by a reference that can be answered with a thunk.
    let mut defined: HashSet<&'static [u8]> = inputs.iter().flat_map(defines_of).collect();
    let mut relative: HashMap<&'static [u8], bool> = HashMap::new();
    let mut wanted_set: HashSet<&'static [u8]> = HashSet::new();
    for input in inputs.iter() {
        for (name, thunkable) in references_of(input) {
            *relative.entry(name).or_insert(false) |= thunkable;
            if !defined.contains(name) {
                wanted_set.insert(name);
            }
        }
    }

    loop {
        // A library the inputs asked for is opened before anything is looked
        // for in it, and opening one can ask for another: the queue is
        // drained here, at the top of a pass, so the names it brings are part
        // of this pass' question rather than a later one's.
        {
            let _t_open = timers.start("open");
            load_pending(defaults, inputs, libraries, timers);
        }

        let mut t_collect = timers.start("collect");
        let mut wanted: Vec<&'static [u8]> = wanted_set.iter().copied().collect();
        wanted.retain(|name| !taken.keys().any(|(_, plain)| plain == import_name(name)));
        wanted.sort_unstable();
        // The entry symbol is asked of the libraries too, so a program that
        // starts inside a .lib is linked.
        let entry_needed = !entry.is_empty()
            && !defined.contains(entry.as_bytes())
            && !taken.keys().any(|(_, plain)| plain == import_name(entry.as_bytes()));
        // A name nothing here defines, and no library offers, may still be a
        // name the link was pointed at: `/ALTERNATENAME:A=B` says to ask for B
        // where the program says A. The alias is followed only when A would
        // otherwise go unanswered, so a real definition always wins.
        let mut asked: Vec<&[u8]> = wanted.to_vec();
        for name in &wanted {
            if offers(libraries, name) {
                continue;
            }
            asked.extend(defaults.aliases_for(name));
        }
        // A name the link was told to ask for (`/INCLUDE:`) is asked the same
        // way as a reference, unless something here already defines it: forcing
        // a reference to a name that is already present would only take a
        // second definition of it, which is the clash `lld-link` reports as
        // `duplicate symbol`.
        let forces: Vec<Vec<u8>> = defaults.forces.clone();
        for name in forces.iter() {
            if !defined.contains(name.as_slice()) {
                asked.push(name.as_slice());
            }
        }
        if asked.is_empty() && !entry_needed {
            break;
        }
        t_collect.stop();
        let mut t_search = timers.start("search");

        let mut took = false;
        // A name is asked of the libraries in command-line order and the
        // question stops at the first library that answers it. Asking it
        // again of a later library takes a second member for a need that is
        // already filled, and two members defining the same name is the
        // clash `lld-link` reports as `duplicate symbol` -- which is how the
        // CRT's two guard objects ended up both being pulled here.
        let mut satisfied: HashSet<&'static [u8]> = HashSet::new();
        if std::env::var_os("MOLD_TRACE_MEMBERS").is_some() {
            // 段階4-LAZYDEFECT: is this set rebuilt for every pass, and how large is
            // it when the search starts? The number of such lines is the number of
            // passes.
            eprintln!(
                "mold-link: pass starts: satisfied={} defined={} wanted={}",
                satisfied.len(),
                defined.len(),
                wanted_set.len()
            );
        }
        let first_new = inputs.len();
        for library in libraries.iter_mut() {
            // The indices are gathered before any member is taken, so the scan
            // of the symbol map is not mutated underneath it. Taking members
            // one name at a time (the order `lld-link` works in) was measured
            // with no effect on this input -- both `dyn_tls_dtor.obj` and
            // `tlsdtor.obj` answer *different* names -- so the batch form stays
            // (段階2-DUPLIB2).
            let mut chosen: Vec<usize> = Vec::new();
            let mut why: HashMap<usize, Vec<&[u8]>> = HashMap::new();
            let lookups = asked.iter().copied().chain(if entry_needed {
                Some(entry.as_bytes())
            } else {
                None
            });
            for name in lookups {
                // A need filled by a member taken in an earlier pass is still
                // filled: `satisfied` only covers this pass, so the names a
                // taken member defined -- kept in `defined` across passes --
                // count here too. Without that, the CRT's guard objects in
                // `libcmt.lib` and `libucrt.lib` were both pulled for
                // `_guard_dispatch_icall` (段階4-LAZYDEFECT).
                if satisfied.contains(name) || defined.contains(name) {
                    continue;
                }
                if let Some(&index) = library.symbols.get(name)
                    && !library.members[index].taken
                    && !chosen.contains(&index)
                {
                    chosen.push(index);
                    why.entry(index).or_default().push(name);
                }
            }
            for index in chosen {
                let member = &mut library.members[index];
                member.taken = true;
                if std::env::var_os("MOLD_TRACE_MEMBERS").is_some() {
                    let causes: Vec<String> = why
                        .get(&index)
                        .map(|names| {
                            names
                                .iter()
                                .take(4)
                                .map(|need| String::from_utf8_lossy(need).into_owned())
                                .collect()
                        })
                        .unwrap_or_default();
                    eprintln!(
                        "mold-link: adopt {} of {} for {causes:?}",
                        display(&member.name),
                        library.name,
                    );
                }
                let object = match member.object.take() {
                    Some(object) => object,
                    None => {
                        let label = format!("{}({})", library.name, display(&member.name));
                        match reader::parse(&label, member.data) {
                            Ok(object) => object,
                            Err(err) => fatal!("{err}"),
                        }
                    }
                };
                // Everything this member answers is answered: the libraries
                // after it are not asked for those names either.
                for sym in &object.symbols {
                    if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                        && reader::is_defined(sym)
                    {
                        satisfied.insert(sym.name);
                    }
                }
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
            asked.iter().copied().chain(if entry_needed { Some(entry.as_bytes()) } else { None })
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
        // The directives a taken member carries -- the libraries it asks for and
        // the weak externals it promises -- belong to the link only once the
        // member is part of it, which is how `lld-link` treats them. They are
        // read here rather than while searching, because reading them is what
        // may add libraries for the next round (段階4-TIMING).
        for input in &inputs[first_new..] {
            note_drectve(defaults, &input.name, &input.object);
            note_weak_externals(defaults, &input.object);
            // The member is part of the link now: what it defines is answered,
            // and what it refers to joins the question for the next pass.
            for name in defines_of(input) {
                defined.insert(name);
                wanted_set.remove(name);
            }
            for (name, thunkable) in references_of(input) {
                *relative.entry(name).or_insert(false) |= thunkable;
                if !defined.contains(name) {
                    wanted_set.insert(name);
                }
            }
        }
        t_search.stop();
        if !took {
            break;
        }
    }

    taken
        .into_iter()
        .map(|((_, name), (dll, hint, thunk))| Imported { dll, name, hint, thunk })
        .collect()
}

/// Gathers each input section into the image section it belongs to, then
/// places the pieces of each group.
///
/// An object may cut one image section into pieces and say where each belongs
/// by its name: `.text$mn`, `.data$r`, and the CRT's `.CRT$XIA` through
/// `.CRT$XIZ` are pieces of `.text`, `.data` and `.CRT`. A name longer than
/// eight bytes cannot be written in an image header, which is the other half
/// of the same fact. The name is also the order within the group: the CRT
/// reads its initializer arrays in that order, so pieces are sorted by their
/// `/OPT:REF`: drop the COMDAT groups no live code or data can reach.
///
/// The walk starts from the names the link was told to need -- the entry point
/// and every forced reference -- and follows the relocations of those sections,
/// and of the sections those reach. Only sections that head a COMDAT group are
/// candidates: measured against `lld-link`, a section that belongs to no group
/// is kept whether anything reaches it or not. A group's associative half (a
/// function's unwind data, say) goes with its head.
///
/// Nothing here depends on hash order: the roots are taken in the order they
/// were named, a name resolves to the first input that defines it, and the
/// candidates are visited in input order.
fn drop_unreachable<'a>(
    inputs: &[Input<'a>],
    comdats: &[Vec<Option<comdat::Comdat<'a>>>],
    dropped: &mut [Vec<bool>],
    roots: &[Vec<u8>],
    aliases: &HashMap<Vec<u8>, Vec<u8>>,
) {
    // A name the link does not define outright may be one `/ALTERNATENAME:`
    // renames. The static CRT is the case that shows this: `exe_main.obj` asks
    // for `_set_app_type`, which a directive in the same library turns into
    // `?set_app_type@__scrt_main_policy@@SAXXZ` -- defined in that very member.
    // Following the chain here is what keeps that member alive.
    fn lookup(
        name: &[u8],
        by_name: &HashMap<&'_ [u8], (usize, usize)>,
        aliases: &HashMap<Vec<u8>, Vec<u8>>,
    ) -> Option<(usize, usize)> {
        let mut name = name.to_vec();
        for _ in 0..8 {
            if let Some(&at) = by_name.get(name.as_slice()) {
                return Some(at);
            }
            name = aliases.get(&name)?.clone();
        }
        None
    }

    // Where each symbol of each object lives, by record index, and the first
    // input defining a name -- the copy the group rules keep.
    let mut lives_in: Vec<Vec<Option<(usize, usize)>>> = Vec::new();
    let mut by_name: HashMap<&'a [u8], (usize, usize)> = HashMap::new();
    for (oi, input) in inputs.iter().enumerate() {
        let last = input.object.symbols.last().map_or(0, |symbol| symbol.index + 1);
        let mut here = vec![None; last];
        for symbol in input.object.symbols.iter() {
            // A negative section number says "absolute" or "debug", not a
            // section of this object: measured here, `uuid.lib`'s members carry
            // -2 symbols, and subtracting one from that would index off the
            // end of the table.
            let section = symbol.record.section_number.get();
            if section <= 0 || symbol.name.is_empty() || symbol.index >= here.len() {
                continue;
            }
            let at = section as usize - 1;
            // A copy the group rules already threw away cannot answer a name:
            // marking it would keep a section that is not in the image and let
            // the copy that is go. Measured on the static CRT, where
            // `exe_main.obj` asks for `_set_app_type` and two members define it.
            if dropped[oi][at] {
                continue;
            }
            here[symbol.index] = Some((oi, at));
            by_name.entry(symbol.name).or_insert((oi, at));
        }
        lives_in.push(here);
    }

    // Which sections follow a given head. A half is never a root of its own:
    // it is in the image because its head is, and its references count from the
    // moment the head is kept. Seeding halves directly was measured to keep a
    // group `lld-link` throws away: `tmpfile.obj(.xdata)` names the static
    // `?common_tmpfile_nolock@@YAHQEAPEAU_iobuf@@H@Z`, whose head nothing else
    // reaches, so the half alone dragged the whole chain -- and through it
    // `strdup.obj` -- into the image.
    let mut children: std::collections::BTreeMap<(usize, usize), Vec<usize>> =
        std::collections::BTreeMap::new();
    for (oi, groups_of_input) in comdats.iter().enumerate() {
        for (si, group) in groups_of_input.iter().enumerate() {
            if let Some(parent) = group.as_ref().and_then(|g| g.parent) {
                children.entry((oi, parent)).or_default().push(si);
            }
        }
    }

    let mut kept: Vec<Vec<bool>> =
        inputs.iter().map(|input| vec![false; input.object.sections.len()]).collect();
    let mut queue: std::collections::VecDeque<(usize, usize)> = std::collections::VecDeque::new();

    /// Mark a section, and with it the halves that belong to its group.
    fn keep(
        at: (usize, usize),
        kept: &mut [Vec<bool>],
        dropped: &[Vec<bool>],
        children: &std::collections::BTreeMap<(usize, usize), Vec<usize>>,
        queue: &mut std::collections::VecDeque<(usize, usize)>,
    ) {
        let (oi, si) = at;
        if !kept[oi][si] {
            kept[oi][si] = true;
            queue.push_back(at);
        }
        for &half in children.get(&(oi, si)).map(Vec::as_slice).unwrap_or(&[]) {
            if !dropped[oi][half] && !kept[oi][half] {
                kept[oi][half] = true;
                queue.push_back((oi, half));
            }
        }
    }

    // A section that belongs to no group is in the image whatever happens, so
    // what it reaches is in the image too: measured on the static CRT, the
    // non-group `.text$mn` of `exe_main.obj` reaches `_set_app_type`, and a
    // walk that started only at the entry point threw that definition away
    // while leaving the referencing section behind -- `undefined symbol:
    // _set_app_type`. A group head is not a seed: it decides by whether it is
    // reached. Sections the image never holds (`drectve`, `LNK_REMOVE`, and the
    // CodeView we do not emit yet) are not seeds either: their references are
    // not requirements.
    for (oi, input) in inputs.iter().enumerate() {
        for (si, sec) in input.object.sections.iter().enumerate() {
            if dropped[oi][si] || comdats[oi][si].is_some() {
                continue;
            }
            let ch = sec.record.characteristics.get();
            if sec.name.starts_with(b".drectve")
                || sec.name.starts_with(b".debug$")
                || ch & IMAGE_SCN_LNK_REMOVE != 0
            {
                continue;
            }
            keep((oi, si), &mut kept, dropped, &children, &mut queue);
        }
    }
    for name in roots {
        if let Some(at) = lookup(name, &by_name, aliases) {
            keep(at, &mut kept, dropped, &children, &mut queue);
        }
    }
    while let Some((oi, si)) = queue.pop_front() {
        for reloc in inputs[oi].object.sections[si].relocations {
            let record = reloc.symbol_table_index.get() as usize;
            let target = match lives_in[oi].get(record).and_then(|at| *at) {
                Some(at) => at,
                // A reference to a name this object does not define: follow it
                // to whichever object the group rules kept.
                None => match inputs[oi].object.symbol_at(record) {
                    Some(symbol) => match lookup(symbol.name, &by_name, aliases) {
                        Some(at) => at,
                        // The name is one the image answers somewhere else --
                        // an import slot, a linker-supplied symbol -- or nowhere
                        // yet; either way it asks nothing of the sections here.
                        None => continue,
                    },
                    None => continue,
                },
            };
            keep(target, &mut kept, dropped, &children, &mut queue);
        }
    }

    for (oi, groups_of_input) in comdats.iter().enumerate() {
        for (si, group) in groups_of_input.iter().enumerate() {
            if dropped[oi][si] {
                continue;
            }
            let Some(group) = group.as_ref() else { continue };
            if group.parent.is_some() {
                continue; // goes with its head, decided just below
            }
            if !kept[oi][si] {
                dropped[oi][si] = true;
            }
        }
        for (si, group) in comdats[oi].iter().enumerate() {
            let Some(parent) = group.as_ref().and_then(|g| g.parent) else { continue };
            if dropped[oi][parent] {
                dropped[oi][si] = true;
            }
        }
    }
}

/// What names a section inside its group: the part before the `$` that COFF
/// tacks the group key onto (`.text$?twin@@YAHXZ` is a `.text`).
fn name_base(name: &[u8]) -> &[u8] {
    name.split(|&byte| byte == b'$').next().unwrap_or(name)
}

/// The sections whose identity the program may notice, input by input, the
/// way `lld-link`'s `findKeepUniqueSections` decides it.
///
/// Each `.llvm_addrsig` entry is a ULEB128 naming one symbol of the object --
/// counted the way the symbol *iterator* counts, skipping auxiliary records:
/// measured on an object whose table holds `?twin@@YAHXZ` at raw record 10
/// and `use_a` at the tenth non-aux entry, `lld-link` folded the twin, so the
/// number can only mean `use_a`. `lld-link` stops the link on an index past
/// the table; here such an entry is ignored and the read carries on, and the
/// survivor of a malformed byte ends the list.
///
/// An object without the table is taken as address-significant throughout, as
/// it is by `lld-link`: "conservatively mark all of its symbols". That is
/// what kept the MSVC CRT objects -- they carry no table at all -- out of the
/// folds that corrupted the first version of this pass.
fn address_significant(input: &Input<'_>) -> Vec<bool> {
    let mut marks = vec![true; input.object.sections.len()];
    let Some(section) =
        input.object.sections.iter().find(|s| name_base(s.name) == b".llvm_addrsig")
    else {
        return marks;
    };
    for slot in marks.iter_mut() {
        *slot = false;
    }
    let bytes = section.contents;
    let mut at = 0;
    while at < bytes.len() {
        let mut value: usize = 0;
        let mut shift = 0;
        loop {
            let Some(&byte) = bytes.get(at) else { return marks };
            at += 1;
            let Some(bits) = usize::from(byte & 0x7f).checked_shl(shift) else {
                return marks;
            };
            value |= bits;
            if byte & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift > 28 {
                return marks; // an index past any real table
            }
        }
        if let Some(sym) = input.object.symbols.get(value) {
            let sec = sym.record.section_number.get();
            if sec > 0
                && let Some(slot) = marks.get_mut(sec as usize - 1)
            {
                *slot = true;
            }
        }
    }
    marks
}

/// `/OPT:ICF`: the copies of a COMDAT group that are exact twins of a group
/// that came earlier, in the order the groups were seen.
///
/// Measured against `lld-link` on inline functions shared by two objects
/// (段階4-ICF1): `?twin@@YAHXZ` and `?mirror@@YAHXZ`, each six bytes of
/// `mov eax,42; ret`, fold onto the earlier address and both names answer it
/// -- the reference linker's own map lists the folded name at the survivor's
/// address, and the program still returns the sum of both calls. Two bodies
/// that call *different* definitions (one through `?g@@`, one through `?k@@`)
/// do not fold; the same two bodies calling the *same* `?g@@` do; and three
/// identical bytes of a plain, non-group function are never folded, however
/// equal they are.
///
/// Who may fold follows `lld-link`'s `ICF::isEligible`: only a COMDAT of the
/// `ANY` kind, and never a writable one -- the CRT's zero-filled variables
/// (`_OptionsStorage` and friends) are `ANY` groups of identical bytes, and
/// folding them made one variable answer where another was stored, crashing
/// the static-CRT image (measured the hard way, exit 0xC0000005). A group
/// that names a member an address-significance table lists keeps its
/// identity too, and the comparison ignores what `lld-link` ignores: debug
/// bytes and the control-flow-guard metadata, which name their own function.
///
/// A group's identity is its sections together -- the head and its halves,
/// each called by what stands before the `$` -- and two groups are twins when
/// every section matches another in name, characteristics, bytes, and
/// relocations one for one: same kind, same place, and the same answer where
/// the relocation points. "The same answer" is a role inside the group (the
/// unwind half of this very function), the same name as the link resolves it
/// -- after the folds found so far, which is how two groups become twins when
/// the separate definitions their bodies call have themselves folded
/// together, the walk `lld-link` does through representatives
/// (`replaceWithRepresentative`) -- the same section of the same input for
/// anything file-local, or the same name no object defines. The split runs
/// until it stops finding twins; eight rounds bound it for good measure.
fn fold_comdat_twins<'a>(
    inputs: &[Input<'a>],
    comdats: &[Vec<Option<comdat::Comdat<'a>>>],
    dropped: &[Vec<bool>],
    keep_unique: &[Vec<bool>],
) -> Vec<((usize, usize), (usize, usize))> {
    // Halves that say nothing about what the group is. `lld-link`'s
    // `considerForICF` ignores the same three metadata names and the debug
    // bytes; they go with the group when it folds, they just do not decide it.
    fn counts_for_icf(name: &[u8]) -> bool {
        !name.starts_with(b".debug")
            && !name.starts_with(b".gfids$")
            && !name.starts_with(b".giats$")
            && !name.starts_with(b".gljmp$")
    }
    let mut heads: Vec<(usize, usize)> = (0..inputs.len())
        .flat_map(|oi| {
            (0..comdats[oi].len()).filter_map(move |si| {
                let group = comdats[oi][si].as_ref()?;
                // Only the `ANY` kind is a candidate.
                let any = u16::from(IMAGE_COMDAT_SELECT_ANY);
                if group.parent.is_some() || group.selection != any || dropped[oi][si] {
                    return None;
                }
                let sections = (0..comdats[oi].len()).filter(|&s| {
                    s == si || comdats[oi][s].as_ref().and_then(|g| g.parent) == Some(si)
                });
                for si in sections {
                    // Writable storage, or storage an address-significance
                    // table says the program may recognise.
                    if inputs[oi].object.sections[si].record.characteristics.get()
                        & IMAGE_SCN_MEM_WRITE
                        != 0
                        || keep_unique[oi][si]
                    {
                        return None;
                    }
                }
                Some((oi, si))
            })
        })
        .collect();
    heads.sort();
    if heads.len() < 2 {
        return Vec::new();
    }
    let sections_of = |oi: usize, head: usize| -> Vec<usize> {
        let mut sections = vec![head];
        sections.extend((0..comdats[oi].len()).filter(|&si| {
            comdats[oi][si].as_ref().and_then(|g| g.parent) == Some(head)
                && !dropped[oi][si]
                && counts_for_icf(inputs[oi].object.sections[si].name)
        }));
        sections
    };
    // Where each group key answers after the folds found so far; references
    // to a name that folded away resolve through it.
    let mut rep: HashMap<&'a [u8], &'a [u8]> = HashMap::new();
    let mut fold_of: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
    for _round in 0..8 {
        let resolve = |name: &'a [u8]| -> &'a [u8] {
            let mut at = name;
            for _ in 0..8 {
                match rep.get(at) {
                    Some(&next) if next != at => at = next,
                    _ => break,
                }
            }
            at
        };
        let mut first: HashMap<Vec<u8>, (usize, usize)> = HashMap::new();
        let mut next_fold: HashMap<(usize, usize), (usize, usize)> = HashMap::new();
        for &(oi, head) in &heads {
            let sections = sections_of(oi, head);
            let mut signature: Vec<u8> = Vec::new();
            for &si in &sections {
                let sec = &inputs[oi].object.sections[si];
                signature.extend_from_slice(name_base(sec.name));
                signature.extend_from_slice(&sec.record.characteristics.get().to_le_bytes());
                signature.push(0);
                signature.extend_from_slice(sec.contents);
                signature.push(1);
                signature.extend_from_slice(&(sec.relocations.len() as u32).to_le_bytes());
                for reloc in sec.relocations {
                    signature.extend_from_slice(&reloc.symbol_type.get().to_le_bytes());
                    signature.extend_from_slice(&reloc.virtual_address.get().to_le_bytes());
                    let sym = inputs[oi].object.symbol_at(reloc.symbol_table_index.get() as usize);
                    match sym {
                        None => {
                            // Nothing this link can read answers that record:
                            // such a group cannot be anyone's twin.
                            signature.push(9);
                            signature
                                .extend_from_slice(&reloc.symbol_table_index.get().to_le_bytes());
                        }
                        Some(sym) => {
                            let at = sym.record.section_number.get();
                            let value = sym.record.value.get().to_le_bytes();
                            if at > 0 && sections.contains(&(at as usize - 1)) {
                                signature.push(3);
                                signature.extend_from_slice(name_base(
                                    inputs[oi].object.sections[at as usize - 1].name,
                                ));
                                signature.push(0);
                                signature.extend_from_slice(&value);
                            } else if at > 0 && comdats[oi][at as usize - 1].is_some() {
                                signature.push(4);
                                let owner = comdats[oi][at as usize - 1].as_ref().unwrap();
                                let head_of = owner.parent.unwrap_or(at as usize - 1);
                                let key = comdats[oi][head_of]
                                    .as_ref()
                                    .map(|g| g.key)
                                    .unwrap_or(sym.name);
                                signature.extend_from_slice(resolve(key));
                                signature.push(0);
                            } else if at > 0 {
                                signature.push(5);
                                signature.extend_from_slice(&(oi as u32).to_le_bytes());
                                signature.extend_from_slice(&at.to_le_bytes());
                                signature.extend_from_slice(&value);
                            } else {
                                signature.push(6);
                                signature.extend_from_slice(resolve(sym.name));
                                signature.push(0);
                            }
                        }
                    }
                }
                signature.push(2);
            }
            if let Some(survivor) = first.insert(signature, (oi, head)) {
                next_fold.insert((oi, head), survivor);
            }
        }
        if next_fold == fold_of {
            break;
        }
        fold_of = next_fold;
        rep = fold_of
            .iter()
            .map(|(&folded_at, &survivor_at)| {
                (
                    comdats[folded_at.0][folded_at.1].as_ref().unwrap().key,
                    comdats[survivor_at.0][survivor_at.1].as_ref().unwrap().key,
                )
            })
            .collect();
    }
    let mut twins = Vec::new();
    for &head in &heads {
        let Some(&first) = fold_of.get(&head) else { continue };
        let mut survivor = first;
        while let Some(&next) = fold_of.get(&survivor) {
            if next == survivor {
                break;
            }
            survivor = next;
        }
        if survivor != head {
            twins.push((head, survivor));
        }
    }
    twins
}

/// own name, and pieces sharing a name stay in command-line order.
/// Where a group sits in the order `lld-link` builds its output sections: the
/// built-in names in the sequence `createSections` creates them, and anything
/// else after them, by name.
fn section_rank(name: &[u8]) -> u8 {
    const BUILT_IN: [&[u8]; 8] = [
        b".text".as_slice(),
        b".bss",
        b".rdata",
        b".data",
        b".pdata",
        b".idata",
        b".edata",
        b".rsrc",
    ];
    BUILT_IN.iter().position(|known| *known == name).map_or(BUILT_IN.len() as u8, |rank| rank as u8)
}

fn layout<'a>(
    inputs: Vec<Input<'a>>,
    merges: &[(Vec<u8>, Vec<u8>)],
    discard_unreferenced: bool,
    fold_identical: bool,
    roots: &[Vec<u8>],
    aliases: &HashMap<Vec<u8>, Vec<u8>>,
    misc_chunk: &[u8],
) -> Link<'a> {
    /// One object section waiting to be placed.
    #[derive(Clone)]
    struct Piece {
        /// The name the object gave this piece, which says where it sits in
        /// the group.
        full: Vec<u8>,
        input: usize,
        section: usize,
        /// The section's characteristics without its object-side alignment.
        characteristics: u32,
        /// How much room it needs. For uninitialized storage this is not
        /// something the file carries.
        extent: usize,
        /// Where a `/MERGE:` left this piece relative to the destination's own
        /// pieces: `link.exe` and `lld-link` keep the destination's own pieces
        /// first, but a `.tls` fold has to come to the front, because the
        /// loader takes the TLS template from the start of the section that
        /// holds it (段階4-B-xxxv). 0 = before the destination's own,
        /// 1 = the destination's own, 2 = merged in behind them.
        place: u8,
    }
    struct Group {
        name: Vec<u8>,
        pieces: Vec<Piece>,
        /// The uninitialized pieces, which come after the file-backed part of
        /// the section: the loader zeroes them, which is the whole meaning of
        /// a virtual size larger than the size of the raw data.
        uninit: Vec<Piece>,
        /// Set when a `/MERGE:` moved pieces into this group. The merged
        /// section keeps the characteristics the destination had on its own:
        /// measured against `lld-link`, `/MERGE:.data=.text` leaves `.text`
        /// with `0x60000020` -- code, execute, read -- and the data bytes are
        /// placed inside it without making it writable.
        merged_chars: Option<u32>,
    }

    // The COMDAT groups already seen: the name a group is chosen by, and
    // which input owns the copy that was kept. The first input in
    // command-line order wins, so the choice cannot depend on the order
    // threads finish.
    let mut chosen: HashMap<&'a [u8], (usize, usize)> = HashMap::new();
    let mut groups: Vec<Group> = Vec::new();
    let mut placed: Vec<Vec<Option<(usize, usize)>>> =
        inputs.iter().map(|i| vec![None; i.object.sections.len()]).collect();
    // Groups are decided before anything is placed, because the halves that go
    // with a group -- the unwind data of a function, say -- follow the head's
    // decision rather than making one of their own.
    let comdats: Vec<Vec<Option<comdat::Comdat<'a>>>> = inputs
        .iter()
        .map(|input| {
            (0..input.object.sections.len()).map(|si| comdat::of(&input.object, si, 8)).collect()
        })
        .collect();
    let mut dropped: Vec<Vec<bool>> = comdats.iter().map(|c| vec![false; c.len()]).collect();
    for (oi, groups_of_input) in comdats.iter().enumerate() {
        for (si, group) in groups_of_input.iter().enumerate() {
            let Some(group) = group.as_ref().filter(|g| g.parent.is_none()) else { continue };
            match chosen.get(group.key) {
                Some(&(owner, kept)) if owner != oi => {
                    let previous = comdats[owner][kept].as_ref().unwrap();
                    let same_size = u16::from(IMAGE_COMDAT_SELECT_SAME_SIZE);
                    if previous.selection == same_size || group.selection == same_size {
                        let key = display(group.key);
                        let first = &inputs[owner];
                        let second = &inputs[oi];
                        if previous.selection != group.selection {
                            fatal!(
                                "mold-link: duplicate symbol: {key}: incompatible SAME_SIZE selection in {} and {}",
                                first.name,
                                second.name
                            );
                        }
                        let size = first.object.sections[kept].record.size_of_raw_data.get();
                        let other = second.object.sections[si].record.size_of_raw_data.get();
                        if size != other {
                            fatal!(
                                "mold-link: duplicate symbol: {key}: SAME_SIZE sections have different sizes in {} ({size}) and {} ({other})",
                                first.name,
                                second.name
                            );
                        }
                    }
                    dropped[oi][si] = true;
                }
                None => {
                    chosen.insert(group.key, (oi, si));
                }
                Some(_) => {}
            }
        }
        for (si, group) in groups_of_input.iter().enumerate() {
            let Some(parent) = group.as_ref().and_then(|g| g.parent) else { continue };
            let head_lost = dropped[oi][parent];
            let foreign = group
                .as_ref()
                .and_then(|g| chosen.get(g.key))
                .is_some_and(|&(owner, _)| owner != oi);
            // An associative half describes a section that is not in the
            // image if its head was dropped, or if the head was never
            // placed at all: either way it goes with it.
            dropped[oi][si] =
                head_lost || foreign || inputs[oi].object.sections[parent].contents.is_empty();
        }
    }

    // `/OPT:REF`: leave out the groups nothing can reach. Measured against
    // `lld-link` on `tests/coff/fixtures/optref`: an unreferenced COMDAT group
    // goes, a section belonging to no group stays even when nothing reaches it,
    // and a name the link was forced to ask for survives however little uses it.
    if discard_unreferenced {
        drop_unreachable(&inputs, &comdats, &mut dropped, roots, aliases);
    }

    // `/OPT:ICF`: fold the twin groups onto the copy that came first. The
    // survivor keeps its bytes; the twin's head and halves leave the image,
    // and their group keys answer at the survivor from here on.
    let mut folded: HashMap<&'a [u8], (usize, usize)> = HashMap::new();
    if fold_identical {
        let keep_unique: Vec<Vec<bool>> = inputs.iter().map(address_significant).collect();
        for ((foi, fsi), (soi, ssi)) in fold_comdat_twins(&inputs, &comdats, &dropped, &keep_unique)
        {
            if std::env::var_os("MOLD_DEBUG_ICF").is_some() {
                eprintln!(
                    "icf: {}({}) folded onto {}({})",
                    inputs[foi].name,
                    display(comdats[foi][fsi].as_ref().unwrap().key),
                    inputs[soi].name,
                    display(comdats[soi][ssi].as_ref().unwrap().key)
                );
            }
            dropped[foi][fsi] = true;
            for si in 0..comdats[foi].len() {
                if comdats[foi][si].as_ref().and_then(|g| g.parent) == Some(fsi) {
                    dropped[foi][si] = true;
                }
            }
            folded.insert(comdats[foi][fsi].as_ref().unwrap().key, (soi, ssi));
        }
    }

    for (oi, input) in inputs.iter().enumerate() {
        for (si, sec) in input.object.sections.iter().enumerate() {
            let ch = sec.record.characteristics.get();

            // A second copy of something already in the image, or a group
            // nothing can reach: the symbols it defines are left out of the
            // name table, so a reference to that name reaches the copy that
            // was kept.
            if dropped[oi][si] {
                continue;
            }
            // A `.drectve` section is instructions to the linker, not data
            // for the image: it was read when the object was, and nothing of
            // it belongs in the output.
            if sec.name.starts_with(b".drectve") {
                continue;
            }
            // A section marked REMOVE is a message to the linker about the
            // object, not something the image holds: `.llvm_addrsig`, which
            // says which symbols make an address significant for `/OPT:ICF`,
            // arrives that way.
            if ch & IMAGE_SCN_LNK_REMOVE != 0 {
                continue;
            }
            if ch & IMAGE_SCN_CNT_UNINITIALIZED_DATA != 0 {
                // How much room uninitialized storage needs is written in
                // whichever size field the assembler uses: `clang` and
                // `cl.exe` put it in `SizeOfRawData` of an object section and
                // leave `VirtualSize` zero, with no position in the file.
                let extent =
                    sec.record.virtual_size.get().max(sec.record.size_of_raw_data.get()) as usize;
                if extent == 0 {
                    continue;
                }
                let base = sec.name.split(|&byte| byte == b'$').next().unwrap_or(sec.name);
                let gi = match groups.iter().position(|g| g.name == base) {
                    Some(gi) => gi,
                    None => {
                        groups.push(Group {
                            name: base.to_vec(),
                            pieces: Vec::new(),
                            uninit: Vec::new(),
                            merged_chars: None,
                        });
                        groups.len() - 1
                    }
                };
                groups[gi].uninit.push(Piece {
                    full: sec.name.to_vec(),
                    input: oi,
                    section: si,
                    characteristics: ch & !IMAGE_SCN_ALIGN_MASK,
                    extent,
                    place: 1,
                });
                continue;
            }
            // A section with none of the three content-type bits says what it
            // holds only to the linker. MSVC's control-flow guard metadata
            // (`_guard_check_icall_$fo_bdd$`, `..._$fo_rvas$`) is that shape:
            // the bytes are an input to `/GUARD:CF`, not something the image
            // can execute or read, and `lld-link` leaves them out of its
            // images too. Their names are also too long for an image header,
            // which is the same fact from the other side.
            if ch & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA) == 0 {
                continue;
            }
            // CodeView debug sections are left out of the image until the
            // stage that writes a PDB: `lld-link` does not put `.debug$S` or
            // `.debug$T` in its images either (measured: the same six
            // sections with and without `-gcodeview` in the objects), and
            // their relocations are the section-relative kinds that stage 2
            // has not implemented. Reading them happens in stage 4.
            if sec.name.starts_with(b".debug") {
                continue;
            }
            if sec.contents.is_empty() {
                continue;
            }

            let base = sec.name.split(|&byte| byte == b'$').next().unwrap_or(sec.name);
            let gi = match groups.iter().position(|g| g.name == base) {
                Some(gi) => gi,
                None => {
                    groups.push(Group {
                        name: base.to_vec(),
                        pieces: Vec::new(),
                        uninit: Vec::new(),
                        merged_chars: None,
                    });
                    groups.len() - 1
                }
            };
            groups[gi].pieces.push(Piece {
                full: sec.name.to_vec(),
                input: oi,
                section: si,
                characteristics: ch & !IMAGE_SCN_ALIGN_MASK,
                extent: sec.contents.len(),
                place: 1,
            });
        }
    }

    // A merge asked for by `/MERGE:` or by an input's directives: the bytes of
    // one output section go into another. The CRT asks for this itself --
    // `/MERGE:.rtc=.rdata` in `initsect.obj` and `/merge:.CRT=.rdata` in
    // `initializers.obj` -- and the specs are applied in the order they were
    // asked for, so the result does not depend on a map's ordering. A merge
    // whose subject the link does not have is nothing to do.
    // `lld-link` applies every merge except the `.bss` one first, so the
    // uninitialized bytes land at the end of whichever section takes them
    // (`mergeSections` in LLVM's `Writer.cpp`).
    let mut order: Vec<&(Vec<u8>, Vec<u8>)> =
        merges.iter().filter(|(from, _)| from != b".bss").collect();
    order.extend(merges.iter().filter(|(from, _)| from == b".bss"));
    for (from, to) in order {
        let Some(at) = groups.iter().position(|group| &group.name == from) else { continue };
        let moving = groups.remove(at);
        match groups.iter_mut().find(|group| &group.name == to) {
            Some(dest) => {
                // What the destination holds on its own decides the merged
                // section's characteristics; the moved pieces bring bytes, not
                // permissions.
                let own = dest.pieces.iter().fold(0u32, |acc, piece| acc | piece.characteristics);
                dest.merged_chars = Some(dest.merged_chars.unwrap_or(own));
                let mut moved = moving.pieces;
                // A `.tls` fold goes to the front of the destination: the TLS
                // template has to begin at the start of the section that ends
                // up holding it (段階4-B-xxxv).
                let rank = if from.as_slice() == b".tls" { 0 } else { 2 };
                moved.iter_mut().for_each(|piece| piece.place = rank);
                dest.pieces.extend(moved);
                let mut moved_tail = moving.uninit;
                moved_tail.iter_mut().for_each(|piece| piece.place = rank);
                dest.uninit.extend(moved_tail);
            }
            None => {
                // Nothing of the target's own is in the image: the pieces keep
                // their bytes and take the name the merge asked for. Only
                // uninitialized pieces can arrive this way (a `.bss` into a
                // `.data` nobody wrote), so their permissions count too.
                let own = moving
                    .pieces
                    .iter()
                    .chain(moving.uninit.iter())
                    .fold(0u32, |acc, piece| acc | piece.characteristics);
                groups.push(Group {
                    name: to.clone(),
                    pieces: moving.pieces,
                    uninit: moving.uninit,
                    merged_chars: Some(own),
                });
            }
        }
    }

    // `lld-link` creates its built-in sections in the order `link.exe` uses --
    // .text, .bss, .rdata, .data, .pdata, .idata, .edata, then the rest -- and
    // the image's section table follows that order (`createSections` in LLVM's
    // `Writer.cpp`, "try to match the section order used by link.exe"). Sorting
    // before placement means the section indices, the relocations and the PDB's
    // section map all speak the same numbering (段階4-B-xxxv).
    // The linker's own chunk needs a section to sit at the front of, even when
    // no input brought one: `lld-link` creates `.rdata` for it in that case.
    if !misc_chunk.is_empty() && !groups.iter().any(|group| group.name == b".rdata") {
        groups.push(Group {
            name: b".rdata".to_vec(),
            pieces: Vec::new(),
            uninit: Vec::new(),
            merged_chars: Some(IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ),
        });
    }
    groups.sort_by_key(|group| (section_rank(&group.name), group.name.clone()));

    let mut sections: Vec<writer::OutputSection> = Vec::new();
    let mut misc_at: Option<(usize, usize)> = None;
    for (gi, group) in groups.iter().enumerate() {
        let mut pieces = group.pieces.clone();
        pieces.sort_by_key(|piece| (piece.place, piece.full.clone()));
        // `.pdata` is the exception table: the loader finds a function's record
        // by binary-searching it in order of the function's address, so this
        // group cannot keep the name order every other group uses. Measured:
        // with the table in name order -- 56 of 2023 records out of place -- a
        // Rust panic escaped its handler and the process died with 0xE06D7363,
        // where `lld-link`'s sorted table (0 records out of place) exits 101.
        if group.name == b".pdata" {
            pieces.sort_by_key(|piece| {
                let (group, offset) = unwind_record_key(&inputs, &placed, piece);
                (group, offset, piece.full.clone())
            });
        }

        let mut out =
            writer::OutputSection::new(group.name.clone(), group.merged_chars.unwrap_or(0));
        // The linker's debug bytes come first, so every piece after them is
        // aligned against the bytes already in the section -- which is what
        // `lld-link`'s layout does (段階4-B-MISC).
        if !misc_chunk.is_empty() && group.name == b".rdata" && misc_at.is_none() {
            out.contents.extend_from_slice(misc_chunk);
            misc_at = Some((gi, 0));
        }
        // A merged section's permissions were decided above, so the pieces
        // that came over do not add their own, and a code section may
        // legitimately hold data bytes because the link was asked for that.
        let merged = group.merged_chars.is_some();
        for piece in pieces {
            let input = &inputs[piece.input];
            let sec = &input.object.sections[piece.section];
            let label = format!("{}({})", input.name, display(sec.name));
            let kind =
                piece.characteristics & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA);
            let have = out.characteristics & (IMAGE_SCN_CNT_CODE | IMAGE_SCN_CNT_INITIALIZED_DATA);
            if !merged && have != 0 && kind != 0 && have != kind {
                fatal!(
                    "{label}: a section of this name is already {}, so it cannot hold {}",
                    if have & IMAGE_SCN_CNT_CODE != 0 { "code" } else { "data" },
                    if kind & IMAGE_SCN_CNT_CODE != 0 { "code" } else { "data" }
                );
            }
            // Each piece sits where the object asked for it to sit: a COFF
            // section carries its own alignment in its characteristics, and
            // `lld-link` honours it rather than rounding every piece to 16.
            // Forcing 16 here cost up to 15 bytes of `int3` padding per piece
            // (measured against lld on the static CRT: 4-A-xviii).
            let align = sec.alignment().max(1);
            let offset = align_to(out.contents.len() as u64, align as u64) as usize;
            out.contents.resize(offset, if kind & IMAGE_SCN_CNT_CODE != 0 { 0xcc } else { 0 });
            out.contents.extend_from_slice(sec.contents);
            if !merged {
                out.characteristics |= piece.characteristics;
            }
            placed[piece.input][piece.section] = Some((gi, offset));
        }

        // The uninitialized pieces follow the file-backed part, in the order
        // their names give: the section's extent runs past the bytes and the
        // loader leaves that much zero, which is what a virtual size larger
        // than the raw size means.
        let mut tail = group.uninit.clone();
        tail.sort_by_key(|piece| (piece.place, piece.full.clone()));
        let mut cursor = out.contents.len();
        for piece in tail {
            let sec = &inputs[piece.input].object.sections[piece.section];
            let align = sec.alignment().max(1);
            let offset = align_to(cursor as u64, align as u64) as usize;
            cursor = offset + piece.extent;
            if !merged {
                out.characteristics |= piece.characteristics;
            }
            placed[piece.input][piece.section] = Some((gi, offset));
        }
        out.virtual_extra = (cursor - out.contents.len()) as u32;
        sections.push(out);
    }

    /// Where a `.pdata` record's function will sit: the record's first field
    /// (`BeginAddress`) is a section-relative relocation to the function, and
    /// that function's output section is already placed by the time this group
    /// is reached. A record that cannot be answered sorts last, by name, so the
    /// order stays a property of the input and never of a hash or a thread.
    fn unwind_record_key(
        inputs: &[Input<'_>],
        placed: &[Vec<Option<(usize, usize)>>],
        piece: &Piece,
    ) -> (usize, usize) {
        const UNANSWERED: usize = usize::MAX;
        let input = &inputs[piece.input];
        let section = &input.object.sections[piece.section];
        for reloc in section.relocations {
            if reloc.virtual_address.get() != 0 {
                continue;
            }
            // `rustc` writes the record's first field as `ADDR32NB` against the
            // `.text` section symbol; clang's objects use `SECREL` against the
            // function's own section. Both are seen in real inputs.
            let kind = reloc.symbol_type.get();
            if kind != IMAGE_REL_AMD64_SECREL && kind != IMAGE_REL_AMD64_ADDR32NB {
                continue;
            }
            let Some(symbol) = input.object.symbol_at(reloc.symbol_table_index.get() as usize)
            else {
                continue;
            };
            let index = symbol.record.section_number.get();
            if index == 0 {
                continue;
            }
            if let Some(Some((group, offset))) =
                placed[piece.input].get(index as usize - 1).copied()
            {
                // `(section, offset)` orders the same way as the RVA the record
                // will hold, because sections are placed in table order.
                return (group, offset + symbol.record.value.get() as usize);
            }
        }
        (UNANSWERED, 0)
    }

    // A common definition occupies memory and stores no bytes: C's tentative
    // definitions (`int x;`) and the CRT's `__dyn_tls_init_callback` are written
    // that way. One name takes the largest size asked for anywhere, as
    // `lld-link` does, and the room goes at the end of the image's `.data`, in
    // the part that occupies memory and stores no bytes in the file: `lld-link`
    // puts them there rather than in a `.bss` of their own, which is why its
    // image carries four sections fewer (段階2-BSSSEC).
    let mut common_sizes: HashMap<&'a [u8], u32> = HashMap::new();
    for input in inputs.iter() {
        for sym in &input.object.symbols {
            if !reader::is_common(sym) {
                continue;
            }
            let size = sym.record.value.get();
            let room = common_sizes.entry(sym.name).or_insert(0);
            *room = (*room).max(size);
        }
    }
    let mut commons: HashMap<&'a [u8], Definition> = HashMap::new();
    if !common_sizes.is_empty() {
        let gi = sections.iter().position(|s| s.name == b".data").unwrap_or_else(|| {
            sections.push(writer::OutputSection::new(
                b".data".to_vec(),
                mold_coff::coff::IMAGE_SCN_CNT_INITIALIZED_DATA
                    | mold_coff::coff::IMAGE_SCN_MEM_READ
                    | mold_coff::coff::IMAGE_SCN_MEM_WRITE,
            ));
            sections.len() - 1
        });
        // Sorted so the layout does not depend on the map's ordering.
        let mut names: Vec<&'a [u8]> = common_sizes.keys().copied().collect();
        names.sort_unstable();
        let mut at = sections[gi].virtual_len();
        for name in names {
            at = align_to(at as u64, 8) as usize;
            commons.insert(
                name,
                Definition { section: gi, offset: at as u32, file: usize::MAX, public_type: None },
            );
            at += common_sizes[name] as usize;
        }
        sections[gi].virtual_extra += (at - sections[gi].virtual_len()) as u32;
    }

    // The header counts the room the image leaves zero in the section the loader
    // treats as uninitialized, which is the one named `.bss`. `lld-link` folds an
    // input `.bss` into `.data`, leaves the `CNT_UNINITIALIZED_DATA` bit on that
    // section, and still reports `SizeOfUninitializedData: 0` for it: measured on
    // a four-byte `.bss`, lld says 0 while counting by the bit said 4, and the
    // `bss` fixture shows the bit set on lld's `.data` too (段階2-BSSSEC).
    let uninitialized_data =
        sections.iter().filter(|s| s.name == b".bss").map(|s| s.virtual_len() as u32).sum();

    Link { inputs, sections, placed, uninitialized_data, commons, misc_chunk: misc_at, folded }
}

/// Stage 1D applies relocations. A symbol that no input defines is reported
/// with the file that asked for it, because "undefined symbol" without the
/// asker sends the user looking in the wrong place.
fn apply_relocations<'a>(
    link: &Link<'a>,
    definitions: &HashMap<&'a [u8], Definition>,
    provided: &HashMap<Vec<u8>, Definition>,
    sections: &mut [writer::OutputSection],
    image_base: u64,
) -> Vec<(u32, u16)> {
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
                let target = match definition_of(link, definitions, provided, oi, sym) {
                    Some(target) => target,
                    None => fatal!(
                        "{}({}): undefined symbol: {}",
                        input.name,
                        display(sec.name),
                        display(sym.name)
                    ),
                };
                let kind = reloc.symbol_type.get();
                if !relocate::is_supported(kind) {
                    let kind = match relocate::type_name(kind) {
                        Some(name) => format!("{name} ({kind:#x})"),
                        None => format!("{kind:#x}"),
                    };
                    fatal!(
                        "{}({}): the relocation type {kind} at {:#x}, for {}, is not applied yet: \
                         the absolute and section-relative types for unwind, CFG and debug info \
                         come in stage 2",
                        input.name,
                        display(sec.name),
                        reloc.virtual_address.get(),
                        display(sym.name)
                    );
                }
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

    if let Err(err) = relocate::apply(sections, &sites, image_base) {
        fatal!("mold-link: {err}");
    }

    // A field that was written as an address, or as a relative virtual address,
    // is wrong once the loader moves the image. Report where those fields are
    // so the link can write the base relocations that fix them; a relative
    // field needs nothing and is left out.
    let mut moved = Vec::new();
    for (site, _) in &sites {
        if let Some(kind) = relocate::base_reloc_type(site.kind) {
            moved.push((sections[site.section].rva + site.offset, kind));
        }
    }
    moved
}

/// Where a symbol referenced by a relocation lives: in its own object, or
/// in whichever object defines the name.
fn definition_of<'a>(
    link: &Link<'a>,
    definitions: &HashMap<&'a [u8], Definition>,
    provided: &HashMap<Vec<u8>, Definition>,
    object: usize,
    sym: &reader::Symbol<'_>,
) -> Option<relocate::Target> {
    if reader::is_defined(sym) {
        let sec = sym.record.section_number.get();
        match link.placed[object].get(sec as usize - 1).copied().flatten() {
            Some((gi, offset)) => {
                return Some(relocate::Target {
                    section: gi,
                    offset: offset as u32 + sym.record.value.get(),
                });
            }
            None => {
                // The section it was defined in is not in the image: a COMDAT
                // copy that lost the choice, or a section holding no bytes.
                // The other case of a COMDAT is answered by the copy that was
                // kept, which has the same name and the same value.
                if let Some(d) = definitions.get(sym.name) {
                    return Some(relocate::Target { section: d.section, offset: d.offset });
                }
                // `/OPT:ICF` may have folded this copy onto an identical one
                // that came first: the survivor's matching section, by the
                // name the group gives it, answers at the same distance into
                // the very bytes this one held (段階4-ICF1).
                if let Some(group) = comdat::of(&link.inputs[object].object, sec as usize - 1, 8)
                    && let Some(&(soi, ssi)) = link.folded.get(group.key)
                    && let Some(s) = (0..link.placed[soi].len()).find(|&s| {
                        link.placed[soi][s].is_some()
                            && (s == ssi
                                || comdat::of(&link.inputs[soi].object, s, 8)
                                    .is_some_and(|g| g.parent == Some(ssi)))
                            && name_base(link.inputs[soi].object.sections[s].name)
                                == name_base(
                                    link.inputs[object].object.sections[sec as usize - 1].name,
                                )
                    })
                    && let Some((gi, offset)) = link.placed[soi][s]
                {
                    return Some(relocate::Target {
                        section: gi,
                        offset: offset as u32 + sym.record.value.get(),
                    });
                }
                // Say which group swallowed the section, so a wrong group
                // identity can be seen in the message itself: the name asked
                // for, and the key the losing section was filed under.
                let group = comdat::of(&link.inputs[object].object, sec as usize - 1, 8);
                fatal!(
                    "mold-link: a relocation refers to {}, which is defined in {}({}) that holds \
                     no bytes{}",
                    display(sym.name),
                    link.inputs[object].name,
                    display(link.inputs[object].object.sections[sec as usize - 1].name),
                    match group {
                        Some(group) => format!(", filed under the group {}", display(group.key)),
                        None => " (no group)".to_string(),
                    }
                );
            }
        }
    }
    if let Some(d) = definitions.get(sym.name) {
        return Some(relocate::Target { section: d.section, offset: d.offset });
    }
    // Or a name the import tables answer: the slot in the import address
    // table, or the thunk that jumps through it.
    provided.get(sym.name).map(|d| relocate::Target { section: d.section, offset: d.offset })
}

/// Gives an aliased name the answer its target has. The program asks for
/// `wanted`, the code is placed under `real`, and the difference is a name
/// only the directive knows about -- so after the placement, wherever `real`
/// answers, `wanted` answers the same place.
fn add_alias_definitions(
    provided: &mut HashMap<Vec<u8>, Definition>,
    definitions: &HashMap<&[u8], Definition>,
    defaults: &DefaultLibraries,
) {
    for name in defaults.alias_names() {
        if provided.contains_key(name) || definitions.get(name).is_some() {
            continue;
        }
        // The end of the chain, not the next step: a chain of aliases is
        // written by different files and need not be walked twice.
        let Some(target) = defaults.aliases_for(name).pop() else { continue };
        let found = provided.get(target).copied().or_else(|| definitions.get(target).copied());
        if let Some(definition) = found {
            provided.insert(name.to_vec(), definition);
        }
    }
}

/// A name another object can be pointed at: where it came to rest, and who
/// defined it, so a clash can name both files.
#[derive(Clone, Copy, Debug)]
struct Definition {
    section: usize,
    offset: u32,
    file: usize,
    /// COFF type for an external input definition. Synthetic and private
    /// COMDAT keys are available for resolution but do not name COFF publics.
    public_type: Option<u16>,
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
                public_type: Some(sym.record.symbol_type.get()),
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

    // A common is a definition too, with its room in the uninitialized section.
    // It goes in here and only where nothing else answered the name: a real
    // definition of the same name wins, and C lets the tentative ones repeat.
    for (name, definition) in &link.commons {
        definitions.entry(*name).or_insert_with(|| *definition);
    }

    // A group's identity is not always an external symbol: `rustc` defines the
    // functions of a codegen unit with a *static* record of the mangled name,
    // and `cl.exe` names its `.text$mn` sections by a static symbol as well.
    // When a reference asks for that name and this object's copy lost the
    // choice, the answer is the copy the group rules kept -- so the identity of
    // every placed group head is recorded here too. These entries never
    // duplicate: one copy per group survives.
    for (oi, input) in link.inputs.iter().enumerate() {
        for (si, placed_at) in link.placed[oi].iter().enumerate() {
            let Some((gi, offset)) = placed_at else { continue };
            let Some(group) = comdat::of(&input.object, si, 8).filter(|g| g.parent.is_none())
            else {
                continue;
            };
            let Some(symbol) =
                input.object.symbols.iter().find(|s| {
                    s.name == group.key && s.record.section_number.get() as usize == si + 1
                })
            else {
                continue;
            };
            definitions.entry(group.key).or_insert(Definition {
                section: *gi,
                offset: *offset as u32 + symbol.record.value.get(),
                file: oi,
                public_type: None,
            });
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
    /// The import address tables inside the block, as one range: what the
    /// image's `IMAGE_DIRECTORY_ENTRY_IMPORT` names.
    iat: (usize, usize),
    /// A thunk: the section and offset of a `jmp` through a slot, and the
    /// section and offset of that slot.
    thunks: Vec<(usize, usize, usize, usize)>,
    /// What the PDB's `Import:<dll>` modules need: the dll, the imported name,
    /// and where its six-byte jump sits in the image (段階4-IMPORT7).
    compilands: Vec<(Vec<u8>, Vec<u8>, usize, u32)>,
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

/// The data directories the header should name, in index order so the list
/// does not depend on a map's ordering. An entry whose subject the image does
/// not contain is left out: the format reads a zeroed entry as "there is none
/// of these", which is true and is what `lld-link` writes too.
fn named_directories(
    sections: &[writer::OutputSection],
    definitions: &HashMap<&[u8], Definition>,
    provided: &HashMap<Vec<u8>, Definition>,
    plan: Option<&ImportPlan>,
) -> Vec<(u32, writer::DirectoryRef)> {
    use mold_coff::coff::{
        IMAGE_DIRECTORY_ENTRY_EXCEPTION, IMAGE_DIRECTORY_ENTRY_IAT,
        IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG, IMAGE_DIRECTORY_ENTRY_TLS,
    };
    let mut out: Vec<(u32, writer::DirectoryRef)> = Vec::new();

    // [12]: the address tables the loader overwrites. `import::plan` puts the
    // tables of every DLL next to each other so this can be one range.
    if let Some(plan) = plan {
        out.push((
            IMAGE_DIRECTORY_ENTRY_IAT,
            writer::DirectoryRef {
                section: plan.section,
                offset: (plan.base + plan.iat.0) as u32,
                size: plan.iat.1 as u32,
            },
        ));
    }

    // [3]: `.pdata` is the runtime function table, whole. A link of plain C
    // with no unwind info has no such section, and the entry stays out.
    if let Some((index, section)) =
        sections.iter().enumerate().find(|(_, section)| section.name == b".pdata")
        && !section.contents.is_empty()
    {
        out.push((
            IMAGE_DIRECTORY_ENTRY_EXCEPTION,
            writer::DirectoryRef { section: index, offset: 0, size: section.contents.len() as u32 },
        ));
    }

    // [10] and [9] name structures the CRT provides, found by their well-known
    // names. The name COFF carries is `_load_config_used` -- one underscore,
    // as measured in `libcmt.lib(loadcfg.obj)`, where it sits in a `.rdata`
    // COMDAT whose auxiliary record says 0x140 bytes -- while C source writes
    // the double-underscore form, so both are asked. The configuration says
    // how long it is in its own first field, which is what lets a linker
    // follow the version the object was built for rather than guess one. The
    // TLS directory has no length of its own: it is four address fields plus
    // two four-byte ones, which is 40 bytes in PE32+ as well -- measured
    // against the CRT, where `_tls_used` sits at 0x180 of a `.rdata` that
    // holds exactly 40 bytes from there to its end.
    for (index, names, fallback) in [
        (
            IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG,
            [b"_load_config_used".as_slice(), b"__load_config_used".as_slice()].as_slice(),
            0u32,
        ),
        (IMAGE_DIRECTORY_ENTRY_TLS, [b"_tls_used".as_slice()].as_slice(), 40),
    ] {
        let found = names
            .iter()
            .filter_map(|name| provided.get(*name).or_else(|| definitions.get(*name)))
            .next();
        let Some(definition) = found else { continue };
        let Some(section) = sections.get(definition.section) else { continue };
        let start = definition.offset as usize;
        let Some(declared) = section.contents.get(start..start + 4) else { continue };
        let size = if index == IMAGE_DIRECTORY_ENTRY_LOAD_CONFIG {
            u32::from_le_bytes([declared[0], declared[1], declared[2], declared[3]])
        } else {
            fallback
        };
        if size == 0 || start + size as usize > section.contents.len() {
            fatal!(
                "mold-link: a load configuration or TLS directory at offset {:#x} of {} declares \
                 {} bytes, which the section's {} bytes do not hold",
                definition.offset,
                String::from_utf8_lossy(&section.name),
                size,
                section.contents.len()
            );
        }
        out.push((
            index,
            writer::DirectoryRef { section: definition.section, offset: definition.offset, size },
        ));
    }

    out.sort_unstable_by_key(|(index, _)| *index);
    out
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
    let mut compilands = Vec::new();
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
            Definition {
                section: rdata,
                offset: (base + slot) as u32,
                file: usize::MAX,
                public_type: None,
            },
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
                Definition {
                    section: text,
                    offset: at as u32,
                    file: usize::MAX,
                    public_type: None,
                },
            );
            thunks.push((text, at, rdata, base + slot));
            compilands.push((imported.dll.clone(), imported.name.clone(), text, at as u32));
        } else {
            // Every import the link took gets a PDB compiland, not only the ones
            // the plain spelling needed a jump for: `lld-link` writes one per
            // import of the dll, and this corpus reaches kernel32 through
            // `__imp_` slots with no jump ✓ where the record cites the slot
            // itself (段階4-IMPORT7).
            compilands.push((
                imported.dll.clone(),
                imported.name.clone(),
                rdata,
                (base + slot) as u32,
            ));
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
        iat: plan.iat,
        thunks,
        compilands,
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
    provided: &HashMap<Vec<u8>, Definition>,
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
    if let Some(definition) = provided.get(entry.as_bytes()) {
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
            Ok(Command::Link(args)) => *args,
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
    fn libraries_can_be_asked_for_without_being_inputs() {
        let a = link_args(&[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:answer",
            "/FIXED",
            "/DEFAULTLIB:libcmt",
            "/DEFAULTLIB:\"oldnames.lib\"",
            "/LIBPATH:C:\\Kits\\Lib\\um\\x64",
            "/LIBPATH:C:\\VC\\lib\\x64",
            "/OUT:a.exe",
            "a.obj",
        ]);
        // The quotes are part of the option's spelling, not of the name.
        assert_eq!(a.default_libs, ["libcmt", "oldnames.lib"]);
        assert_eq!(
            a.library_paths,
            [PathBuf::from("C:\\Kits\\Lib\\um\\x64"), PathBuf::from("C:\\VC\\lib\\x64")]
        );
        assert!(!a.no_default_libs);

        let a = link_args(&[
            "/MACHINE:X64",
            "/ENTRY:answer",
            "/FIXED",
            "/NODEFAULTLIB",
            "/OUT:a.exe",
            "a.obj",
        ]);
        assert!(a.no_default_libs);

        // `/DEFAULTLIB` without a name is a mistake, not an empty search.
        assert!(parse(&["/DEFAULTLIB", "/OUT:a.exe", "a.obj"]).is_err());
    }

    #[test]
    fn linker_directives_are_split_the_way_the_format_writes_them() {
        // A `.drectve` section is one string holding several options, with a
        // quoted name kept together even when it has a space in it.
        assert_eq!(
            split_options(r#"/DEFAULTLIB:"my libcmt.lib" /NODEFAULTLIB /EXPORT:foo"#),
            [r#"/DEFAULTLIB:"my libcmt.lib""#, "/NODEFAULTLIB", "/EXPORT:foo"]
        );
        assert_eq!(unquote(r#""libcmt.lib""#), "libcmt.lib");
        assert_eq!(unquote("libcmt.lib"), "libcmt.lib");

        // A name asked for twice is opened once, whatever the case of the
        // spelling, so a library that hints at itself cannot loop. The `.lib`
        // a directive spells out is not part of the name: `/DEFAULTLIB:libcmt`
        // and a CRT member's `libcmt.lib` are one library, and reading it
        // twice makes every symbol in it clash with itself.
        let args = link_args(&["/ENTRY:x", "/FIXED", "/OUT:x.exe", "x.obj"]);
        let mut defaults = DefaultLibraries::new(&args);
        defaults.ask("libcmt");
        defaults.ask("LIBCMT".to_ascii_lowercase().as_str());
        defaults.ask("libcmt.lib");
        defaults.ask("LIBCMT.LIB");
        assert_eq!(defaults.queue.len(), 1, "{:?}", defaults.queue);
        assert_eq!(defaults.queue.back().map(String::as_str), Some("libcmt"));

        // A library handed over as an input counts as asked for: a directive
        // naming the same library must not open the file a second time.
        defaults.mark_given(Path::new("C:/msvc/lib/oldnames.lib"));
        defaults.ask("oldnames");
        defaults.ask("oldnames.lib");
        assert_eq!(defaults.queue.len(), 1, "{:?}", defaults.queue);

        // `/NODEFAULTLIB` stops a hint from a file being taken, and an
        // option the directive does not understand is reported, not obeyed.
        fn asking(no_default_libs: bool, default_libs: &[&str]) -> Args {
            Args {
                output: PathBuf::from("x.exe"),
                entry: None,
                subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
                is_fixed: true,
                nx_compat: true,
                debug: false,
                map: None,
                pdb: None,
                opt_ref: None,
                opt_icf: None,
                inputs: vec![PathBuf::from("x.obj")],
                default_libs: default_libs.iter().map(|s| (*s).to_owned()).collect(),
                aliases: Vec::new(),
                merge: Vec::new(),
                disallow_libs: Vec::new(),
                include: Vec::new(),
                library_paths: Vec::new(),
                no_default_libs,
            }
        }
        let directive = r#"/DEFAULTLIB:"from_object" /MANIFEST:EMBED"#;

        let mut defaults = DefaultLibraries::new(&asking(true, &["explicit.lib"]));
        assert_eq!(defaults.queue.len(), 1, "a command-line library was suppressed");
        defaults.note_options("x.obj", directive.as_bytes());
        assert_eq!(defaults.queue.len(), 1, "an object hint was honoured under /NODEFAULTLIB");

        let mut defaults = DefaultLibraries::new(&asking(false, &[]));
        defaults.note_options("x.obj", directive.as_bytes());
        assert_eq!(defaults.queue.back().map(String::as_str), Some("from_object"));

        // A name is looked for as given and with `.lib` added, in the current
        // directory first and then in each /LIBPATH:.
        let mut args = asking(false, &[]);
        args.library_paths = vec![PathBuf::from(env!("CARGO_MANIFEST_DIR"))];
        let defaults = DefaultLibraries::new(&args);
        let found = defaults.locate("main.rs").expect("the crate's own file is in a /LIBPATH:");
        assert!(found.ends_with("main.rs"), "{found:?}");
        assert!(defaults.locate("no_such_library_anywhere").is_none());
    }

    #[test]
    fn the_environment_and_the_named_paths_make_one_search() {
        let named = [PathBuf::from("C:\\Kits\\um\\x64"), PathBuf::from("C:\\VC\\lib\\x64")];
        // Nothing in the environment: only what was said.
        assert_eq!(DefaultLibraries::search_dirs(&named, None, &[]), named.to_vec());
        // `LIB` joins after them, and a directory written twice is searched
        // once -- where a name is found must not depend on how the same
        // directory was spelled twice. An empty entry adds nothing.
        let lib = std::ffi::OsString::from("C:\\VC\\lib\\x64;C:\\Kits\\ucrt\\x64;;");
        assert_eq!(
            DefaultLibraries::search_dirs(&named, Some(&lib), &[]),
            vec![
                PathBuf::from("C:\\Kits\\um\\x64"),
                PathBuf::from("C:\\VC\\lib\\x64"),
                PathBuf::from("C:\\Kits\\ucrt\\x64"),
            ]
        );
        assert_eq!(
            DefaultLibraries::search_dirs(&[], Some(std::ffi::OsStr::new("")), &[]),
            Vec::<PathBuf>::new()
        );
    }

    #[test]
    fn fixed_no_is_a_moveable_image() {
        // `/FIXED:NO` asks for an image the loader may move, which means the
        // link writes base relocations. Saying nothing keeps the base fixed,
        // and `/FIXED:YES` says so out loud.
        let a = link_args(&[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:answer",
            "/NODEFAULTLIB",
            "/FIXED:NO",
            "/OUT:a.exe",
            "a.obj",
        ]);
        assert!(!a.is_fixed, "/FIXED:NO was taken as a fixed base");

        let a = link_args(&["/FIXED:YES", "/ENTRY:a", "/OUT:x.exe", "x.obj"]);
        assert!(a.is_fixed);
        let a = link_args(&["/ENTRY:a", "/OUT:x.exe", "x.obj"]);
        assert!(!a.is_fixed, "an unsaid choice fixed the base");
        let err = parse(&["/FIXED:MAYBE", "/ENTRY:a", "/OUT:x.exe", "x.obj"])
            .expect_err("an unset value was accepted");
        assert!(err.contains("YES or NO only"), "{err}");
    }

    #[test]
    fn a_name_promised_for_another_is_kept_to_one_answer() {
        let a = link_args(&[
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:answer",
            "/FIXED",
            "/OUT:a.exe",
            "/ALTERNATENAME:wanted=real",
            "a.obj",
        ]);
        assert_eq!(a.aliases, [("wanted".to_owned(), "real".to_owned())]);

        let mut defaults = DefaultLibraries::new(&a);
        assert_eq!(defaults.aliases_for(b"wanted"), [b"real".as_slice()]);
        assert_eq!(defaults.aliases_for(b"nothing"), Vec::<&[u8]>::new());

        // A second promise for the same name does not move the first: which
        // file said it last cannot change the link.
        defaults.alias(b"wanted", b"other");
        assert_eq!(defaults.aliases_for(b"wanted"), [b"real".as_slice()]);

        // A chain is walked to its end, and a ring stops rather than spinning.
        defaults.alias(b"real", b"final");
        assert_eq!(defaults.aliases_for(b"wanted"), [b"real".as_slice(), b"final".as_slice()]);
        defaults.alias(b"loop1", b"loop2");
        defaults.alias(b"loop2", b"loop1");
        assert_eq!(defaults.aliases_for(b"loop1"), [b"loop2".as_slice()]);

        // An object's own directives carry the same promise, in the same
        // spelling `cl.exe` writes: lower case, and quoted where the name
        // needs it.
        defaults.note_options(
            "a.obj(.drectve)",
            r#"/DEFAULTLIB:"libcmt.lib" /alternatename:"from=directive""#.as_bytes(),
        );
        assert_eq!(defaults.aliases_for(b"from"), [b"directive".as_slice()]);

        // Malformed promises are named rather than guessed at.
        assert!(parse(&["/MACHINE:X64", "/ALTERNATENAME:nobody", "/OUT:a.exe", "a.obj"]).is_err());
        assert!(parse(&["/MACHINE:X64", "/ALTERNATENAME:=x", "/OUT:a.exe", "a.obj"]).is_err());
    }

    #[test]
    fn what_stage1_cannot_do_is_named() {
        // Options that are still to come are refused by name. `/DEFAULTLIB:`
        // and `/LIBPATH:` left this list in stage 2, when libraries could be
        // searched for; what remains is what the linker still cannot do.
        for option in ["/EXPORT:foo", "/LTCG", "/BASE:0x10000"] {
            let err =
                parse(&[option, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).unwrap_err();
            assert!(err.contains("this option is not supported yet"), "{option}: {err}");
            assert!(err.contains(option.split(':').next().unwrap()), "{option}: {err}");
        }

        // `/INCREMENTAL:NO` asks for the plain link we already produce, and a
        // bare `/INCREMENTAL` is answered with a warning rather than a refusal:
        // `lld-link` accepts both and exits 0.
        for option in ["/INCREMENTAL:NO", "/INCREMENTAL", "/INCREMENTAL:YES"] {
            assert!(
                parse(&[option, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).is_ok(),
                "{option}: should be accepted"
            );
        }
        let err = parse(&["/INCREMENTAL:MAYBE", "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"])
            .unwrap_err();
        assert!(err.contains("YES or NO only"), "{err}");

        // `/DEBUG:NONE` says there is none, so no PDB follows; the other
        // spellings ask for the debug information.
        for (option, wanted) in [("/DEBUG", true), ("/DEBUG:FULL", true), ("/DEBUG:NONE", false)] {
            let parsed =
                parse(&[option, "/ENTRY:answer", "/FIXED", "/OUT:a.exe", "a.obj"]).unwrap();
            let Command::Link(args) = parsed else {
                panic!("{option}: expected a link, not a report");
            };
            assert_eq!(args.debug, wanted, "{option}");
        }

        let err = parse(&["@missing.rsp", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("could not be read"), "{err}");
        assert!(err.contains("@missing.rsp"), "{err}");

        let err = parse(&["/MACHINE:ARM64", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("only X64"), "{err}");

        let err = parse(&["/SUBSYSTEM:POSIX", "/OUT:a.exe", "a.obj"]).unwrap_err();
        assert!(err.contains("CONSOLE and WINDOWS"), "{err}");

        let err = parse(&["/ENTRY:answer", "/FIXED", "/OUT:a.exe"]).unwrap_err();
        assert!(err.contains("no input files"), "{err}");

        let err = parse(&["a.obj"]).unwrap_err();
        assert!(err.contains("/OUT:<file> is required"), "{err}");

        let a = link_args(&["/FIXED", "/OUT:a.exe", "a.obj"]);
        assert_eq!(a.entry.as_deref(), Some("mainCRTStartup"));
        let a = link_args(&["/SUBSYSTEM:WINDOWS", "/OUT:a.exe", "a.obj"]);
        assert_eq!(a.entry.as_deref(), Some("WinMainCRTStartup"));

        let a = link_args(&["/ENTRY:answer", "/OUT:a.exe", "a.obj"]);
        assert!(!a.is_fixed, "an unsaid choice was not the moveable default");

        let err = parse(&["/OUT", "/ENTRY:answer", "/FIXED", "a.obj"]).unwrap_err();
        assert!(err.contains("an argument is required"), "{err}");
    }

    #[test]
    fn a_refused_library_stays_refused_however_it_was_asked_for() {
        fn asking() -> Args {
            Args {
                output: PathBuf::from("x.exe"),
                entry: None,
                subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
                is_fixed: true,
                inputs: vec![PathBuf::from("x.obj")],
                default_libs: Vec::new(),
                aliases: Vec::new(),
                merge: Vec::new(),
                disallow_libs: Vec::new(),
                include: Vec::new(),
                library_paths: Vec::new(),
                no_default_libs: false,
                nx_compat: true,
                debug: false,
                map: None,
                pdb: None,
                opt_ref: None,
                opt_icf: None,
            }
        }
        // The static CRT's directives say `/disallowlib:msvcrt.lib` and
        // `/defaultlib:libcmt.lib` in the same section; a DLL runtime and a
        // static one in one image is the mistake that line prevents, so the
        // refusal has to win whatever the order of asking is.
        let mut defaults = DefaultLibraries::new(&asking());
        defaults.disallow("msvcrt.lib");
        defaults.ask("msvcrt.lib");
        assert!(defaults.queue.is_empty(), "a refused library was queued anyway");

        // Asking first, refusing second, drops it from what is waiting.
        let mut defaults = DefaultLibraries::new(&asking());
        defaults.ask("msvcrt");
        defaults.disallow("msvcrt.lib");
        assert!(defaults.queue.is_empty(), "a refusal did not clear the queue");

        // A directive carries both, in the order the CRT wrote them.
        let mut defaults = DefaultLibraries::new(&asking());
        let directive = "/defaultlib:kernel32.lib /disallowlib:msvcrt.lib /merge:.rtc=.rdata";
        defaults.note_options("libcmt.lib(initializers.obj)", directive.as_bytes());
        assert_eq!(defaults.queue.back().map(String::as_str), Some("kernel32.lib"));
        assert!(!defaults.queue.iter().any(|name| name == "msvcrt.lib"));
        // The option name arrives in lower case from a directive and is still
        // understood; the merge is remembered for the layout to apply, after the
        // fold of `.xdata` into `.rdata` that `link.exe` and `lld-link` do on
        // their own, and the `.bss` fold into `.data` that the layout applies
        // last, whichever order it was asked in (段階4-B-xxxv).
        assert_eq!(
            defaults.merges,
            vec![
                (b".xdata".to_vec(), b".rdata".to_vec()),
                (b".bss".to_vec(), b".data".to_vec()),
                (b".tls".to_vec(), b".data".to_vec()),
                (b".rtc".to_vec(), b".rdata".to_vec()),
            ],
            "a directive's /merge: was not understood"
        );
    }

    #[test]
    fn the_output_sections_follow_the_reference_order() {
        // `lld-link` builds .text, then .bss, .rdata, .data, .pdata, .idata,
        // .edata, .rsrc, and anything else after them (段階4-B-xxxv, from
        // `createSections` in LLVM's Writer.cpp). The names a Rust or C link
        // actually produces are in that order even when the inputs listed them
        // differently.
        for (name, rank) in [
            (".text", 0u8),
            (".bss", 1),
            (".rdata", 2),
            (".data", 3),
            (".pdata", 4),
            (".mydata", 8),
        ] {
            assert_eq!(section_rank(name.as_bytes()), rank, "{name} ranks wrong");
        }
        assert!(section_rank(b".rdata") < section_rank(b".data"), "read-only data comes first");
        assert!(section_rank(b".text") < section_rank(b".bss"), "code comes first");
    }

    #[test]
    fn an_exception_table_that_is_not_a_run_of_records_is_refused() {
        // The loader binary-searches `.pdata` in units of 12 bytes, so a table
        // that does not divide by 12 is refused with the words `lld-link` uses.
        let mut sections = vec![writer::OutputSection::new(b".pdata".to_vec(), 0x4000_0040)];
        sections[0].contents = vec![0u8; 8];
        assert_eq!(
            check_pdata(&sections).unwrap_err(),
            "unexpected .pdata size: 8 is not a multiple of 12"
        );
        sections[0].contents = vec![0u8; 24];
        assert!(check_pdata(&sections).is_ok(), "two records must be accepted");
        let text = vec![writer::OutputSection::new(b".text".to_vec(), 0x20)];
        assert!(check_pdata(&text).is_ok(), "a link without .pdata is fine");
    }

    #[test]
    fn the_argument_log_keeps_each_argument_on_its_own_line() {
        let args = [std::ffi::OsString::from("/OUT:a b.exe"), std::ffi::OsString::from("one.obj")];
        let text = argv_log_text(&args);
        assert_eq!(text, "/OUT:a b.exe\none.obj\n\n", "the log lost an argument or a break");
        // Two arguments, plus the blank line that ends one call's record.
        assert_eq!(text.lines().count(), 3, "the record is not one line per argument");
    }

    #[test]
    fn a_merge_needs_both_section_names() {
        assert_eq!(parse_merge(".data=.text"), Ok((".data".to_owned(), ".text".to_owned())));
        assert!(parse_merge(".data").is_err(), "a merge with no target was accepted");
        assert!(parse_merge("=.text").is_err(), "a merge with no source was accepted");
        // A quoted pair is how a directive writes a name with a space in it.
        assert_eq!(
            parse_merge("\".text$mn\"=.text"),
            Ok((".text$mn".to_owned(), ".text".to_owned()))
        );
    }

    #[test]
    fn a_forced_name_is_asked_once_however_it_was_promised() {
        fn asking(default_libs: &[&str]) -> Args {
            Args {
                output: PathBuf::from("x.exe"),
                entry: None,
                subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
                is_fixed: true,
                inputs: vec![PathBuf::from("x.obj")],
                default_libs: default_libs.iter().map(|s| (*s).to_owned()).collect(),
                aliases: Vec::new(),
                merge: Vec::new(),
                disallow_libs: Vec::new(),
                include: Vec::new(),
                library_paths: Vec::new(),
                no_default_libs: false,
                nx_compat: true,
                debug: false,
                map: None,
                pdb: None,
                opt_ref: None,
                opt_icf: None,
            }
        }
        let mut args = asking(&[]);
        args.include.push("from_command".to_owned());
        let mut defaults = DefaultLibraries::new(&args);
        // The CRT writes it in a member's directives, and `/NODEFAULTLIB` is a
        // word about libraries, not about what the link asks for.
        let directive = "/include:_tls_used /defaultlib:libvcruntime.lib";
        defaults.note_options("libvcruntime.lib(threads.obj)", directive.as_bytes());
        assert_eq!(
            defaults.forces,
            vec![b"from_command".to_vec(), b"_tls_used".to_vec()],
            "a forced name was lost or reordered"
        );
        // The same name promised twice is asked for once: asking again would
        // take a second definition and call it a duplicate.
        defaults.force(b"_tls_used");
        assert_eq!(defaults.forces.len(), 2, "a forced name was recorded twice");
    }

    #[test]
    fn a_response_file_becomes_the_arguments_it_holds() {
        let dir = std::env::temp_dir().join(format!("mold-link-rsp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temporary directory");
        let inner = dir.join("inner.rsp");
        // Whitespace, newlines, and a quoted name with a space in it: what a
        // build system writes when it hands the linker a long command line.
        std::fs::write(&inner, "/ENTRY:answer  /OUT:\"my out.exe\"\n  a.obj\tb.obj\n/FIXED")
            .expect("a response file");
        let outer = dir.join("outer.rsp");
        std::fs::write(&outer, format!("\u{feff}@{}\nextra.obj", inner.to_string_lossy()))
            .expect("a nested response file");

        let a = link_args(&[&format!("@{}", outer.to_string_lossy())]);
        assert_eq!(a.entry.as_deref(), Some("answer"));
        assert_eq!(a.output, PathBuf::from("my out.exe"));
        assert!(a.is_fixed);
        assert_eq!(
            a.inputs,
            [PathBuf::from("a.obj"), PathBuf::from("b.obj"), PathBuf::from("extra.obj")],
            "a response file's arguments came out of order"
        );

        // A file naming itself is refused rather than followed around.
        let looped = dir.join("loop.rsp");
        std::fs::write(&looped, format!("@{}", looped.to_string_lossy())).expect("a file");
        let err = parse(&[&format!("@{}", looped.to_string_lossy())]).unwrap_err();
        assert!(err.contains("too deeply"), "{err}");
    }

    #[test]
    fn quotes_hold_a_name_with_spaces_together() {
        assert_eq!(
            split_response(" /OUT:\"a b.exe\" \t x.obj \n"),
            vec!["/OUT:a b.exe".to_owned(), "x.obj".to_owned()]
        );
        // An empty file, and a file of nothing but whitespace, add nothing.
        assert!(split_response("").is_empty());
        assert!(split_response("  \n\t ").is_empty());
    }

    #[test]
    fn an_installed_toolchain_is_found_by_its_highest_version() {
        // A plain shell has no `LIB`, no `WindowsSdkDir` and no `VCINSTALLDIR`,
        // so the published layout has to be walked. This is that layout,
        // written in a temporary directory, with two of each version to check
        // the comparison is numeric: `14.16` is newer than `14.9`, and
        // `10.0.26100.0` newer than `10.0.9`.
        let root = std::env::temp_dir().join(format!("mold-link-install-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let mut made = Vec::new();
        for dir in [
            "Windows Kits\\10\\Lib\\10.0.9\\um\\x64",
            "Windows Kits\\10\\Lib\\10.0.9\\ucrt\\x64",
            "Windows Kits\\10\\Lib\\10.0.26100.0\\um\\x64",
            "Windows Kits\\10\\Lib\\10.0.26100.0\\ucrt\\x64",
            "Microsoft Visual Studio\\18\\Community\\VC\\Tools\\MSVC\\14.9.0\\lib\\x64",
            "Microsoft Visual Studio\\18\\Community\\VC\\Tools\\MSVC\\14.16.27023\\lib\\x64",
            "Microsoft Visual Studio\\2022\\BuildTools\\VC\\Tools\\MSVC\\14.5.0\\lib\\x64",
        ] {
            let path = root.join(dir);
            std::fs::create_dir_all(&path).expect("a directory");
            made.push(path);
        }
        // Something that is not a version at all must not be chosen.
        std::fs::create_dir_all(root.join("Windows Kits\\10\\Lib\\latest\\um\\x64"))
            .expect("a dir");

        let dirs = DefaultLibraries::installed_library_dirs(std::slice::from_ref(&root));
        let found: Vec<String> = dirs.iter().map(|p| p.display().to_string()).collect();
        assert!(
            found.iter().any(|p| p.contains("10.0.26100.0") && p.ends_with("ucrt\\x64")),
            "the newest SDK ucrt was not found: {found:?}"
        );
        assert!(
            found.iter().any(|p| p.contains("10.0.26100.0") && p.ends_with("um\\x64")),
            "the newest SDK um was not found: {found:?}"
        );
        assert!(
            !found.iter().any(|p| p.contains("latest")),
            "a non-version directory was chosen: {found:?}"
        );
        assert!(
            found.iter().any(|p| p.contains("14.16.27023")),
            "the newest toolchain was not found: {found:?}"
        );
        assert!(
            !found.iter().any(|p| p.contains("14.9.0") || p.contains("14.5.0")),
            "an older toolchain was chosen: {found:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_version_number_sorts_as_numbers() {
        assert!(version_key("14.16.27023") > version_key("14.9.0"));
        assert!(version_key("10.0.26100.0") > version_key("10.0.9"));
        assert_eq!(version_key("latest"), Vec::<u64>::new());
        assert_eq!(version_key("10.0.beta"), Vec::<u64>::new());
    }

    #[test]
    fn an_installed_toolchain_is_skipped_when_lib_names_one() {
        // Measured against `lld-link`: setting `LIB` to a directory that holds
        // nothing makes it fail to find the CRT, so an environment that speaks
        // for itself wins and the installed locations stay out.
        let named = [PathBuf::from("C:\\Kits\\um\\x64")];
        let installed = [PathBuf::from("C:\\Program Files\\VC\\lib\\x64")];
        let lib = std::ffi::OsString::from("C:\\elsewhere");
        assert_eq!(
            DefaultLibraries::search_dirs(&named, Some(&lib), &installed),
            vec![PathBuf::from("C:\\Kits\\um\\x64"), PathBuf::from("C:\\elsewhere")]
        );
        assert_eq!(
            DefaultLibraries::search_dirs(&named, None, &installed),
            vec![
                PathBuf::from("C:\\Kits\\um\\x64"),
                PathBuf::from("C:\\Program Files\\VC\\lib\\x64")
            ]
        );
    }

    #[test]
    fn an_argument_file_written_in_utf16_still_reads() {
        // `rustc` hands the linker an argument file when the command line gets
        // long, and writes it in UTF-16 with a byte-order mark (measured: it
        // begins `ff fe`, one quoted argument per line). A hand-written `.rsp`
        // is plain text, so both have to read.
        let dir = std::env::temp_dir().join(format!("mold-link-utf16-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temporary directory");
        let wide = dir.join("wide.rsp");
        let mut bytes = vec![0xff, 0xfe];
        for unit in "/ENTRY:answer\n/OUT:\"wide out.exe\"\na.obj".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
        std::fs::write(&wide, &bytes).expect("a UTF-16 response file");

        let a = link_args(&[&format!("@{}", wide.to_string_lossy())]);
        assert_eq!(a.entry.as_deref(), Some("answer"));
        assert_eq!(a.output, PathBuf::from("wide out.exe"));
        assert_eq!(a.inputs, [PathBuf::from("a.obj")]);
        let _ = std::fs::remove_dir_all(&dir);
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
