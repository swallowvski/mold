//! Command-line entry point and link pipeline.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use mold_common::perf::Timers;
use mold_common::{fatal, out};
use xxhash_rust::xxh3;

use crate::archive_selection::{select_cached_members, select_members};
use crate::cache::{DaemonState, RequestInputs};
use crate::cmdline::{Command, IcfMode, parse_args, warn_print, warn_result};
use crate::coff::*;
use crate::debug::{
    DebugRecord, debug_chunk_bytes, expand_pdb_alt_path, image_section_table, patch_debug_record,
    pdb_groups, pdb_modules, report_type_reach, type_streams,
};
use crate::directives::DefaultLibraries;
use crate::exports::{ExportTarget, build_export_table, import_library_path};
use crate::file_io::{FastOutput, FileStamp};
use crate::fork_exit::fast_exit;
use crate::guard::{build_guard_tables, patch_guard_tables};
use crate::hash::{FastMap, FastSet, fast_hash_bytes};
use crate::import_tables::{
    import_name, patch_delay_imports, patch_imports, place_delay_imports, place_imports,
    prune_unreferenced_imports,
};
use crate::incremental::CachedPeLayout;
use crate::input_files::{defines_of, read_inputs, whole_archive_matches};
use crate::layout::{
    append_tail, check_pdata, find_or_add, layout, named_directories, section_bytes,
    section_bytes_mut,
};
use crate::mapfile::write_map;
use crate::parallel::{configured_threads, parallel_map, parallel_sort_by};
use crate::passes::{collect_base_relocs, copy_and_relocate_into, resolve_targets};
use crate::resource::{self, ResourceEntry, ResourceId};
use crate::symbols::{
    Definition, SymId, add_alias_definitions, collect_definitions, display, entry_ref, find_entry,
};
use crate::{implib, pdb, relocate, writer};

#[derive(Clone, Copy)]
enum LocalImpTarget {
    Constant(u32),
    Absolute(u32),
    Section { gi: usize, offset: u32 },
}

impl LocalImpTarget {
    fn from_definition(def: &Definition, section_count: usize) -> Option<Self> {
        let offset = def.offset;
        match def.section {
            relocate::CONSTANT => Some(Self::Constant(offset)),
            relocate::ABSOLUTE => Some(Self::Absolute(offset)),
            gi if gi < section_count => Some(Self::Section { gi, offset }),
            _ => None,
        }
    }
}

/// Runs the linker with the current process's command line.
pub fn main() {
    let mut args = std::env::args_os();
    let argv0 = args.next().unwrap_or_else(|| OsString::from("mold-link"));
    let args: Vec<_> = args.collect();
    mold_common::error::install_panic_hook();
    #[cfg(windows)]
    let args = {
        let mut args = args;
        if let Some(status) = crate::daemon::dispatch(&argv0, &mut args) {
            std::process::exit(status);
        }
        crate::fork_exit::maybe_spawn_worker();
        args
    };
    fast_exit(run_link_inner(&args, &argv0, None));
}

pub(crate) fn run_link_inner(
    req_args: &[OsString],
    argv0: &OsStr,
    mut daemon: Option<&mut DaemonState>,
) -> i32 {
    let storage = daemon.is_some().then(RequestInputs::default);
    let status = link_request(req_args, argv0, storage.as_ref(), daemon.as_deref_mut());
    if let (Some(daemon), Some(storage)) = (daemon, storage) {
        daemon.defer_drop(storage);
    }
    status
}

fn link_request(
    req_args: &[OsString],
    argv0: &OsStr,
    storage: Option<&RequestInputs>,
    mut daemon: Option<&mut DaemonState>,
) -> i32 {
    record_argv_with_args(req_args);
    // `MOLD_TIME=1` measures the passes the link is made of, so a comparison
    // with `lld-link` can say which part costs what (段階4-TIMING). Without it
    // the timers are disabled and cost nothing.
    let timers =
        if std::env::var_os("MOLD_TIME").is_some() { Timers::new() } else { Timers::disabled() };
    let mut t_all = timers.start("all");
    let mut t_args = timers.start("parse_args");
    let mut args = match parse_args(req_args.iter().cloned()) {
        Ok(Command::Report(text)) => {
            out!("{text}");
            return 0;
        }
        Ok(Command::Link(args)) => *args,
        Err(err) => fatal!("{err}"),
    };
    t_args.stop();
    let (mut inputs, mut libraries) = (Vec::new(), Vec::new());
    let mut defaults = DefaultLibraries::with_daemon(&args, daemon.as_deref_mut());
    let mut timer = timers.start("read_inputs");
    read_inputs(
        storage,
        daemon.as_deref_mut(),
        &args.inputs,
        &mut defaults,
        &mut inputs,
        &mut libraries,
        &timers,
    );
    timer.stop();
    // A `/INCLUDE:` that says no name is the mistake `link.exe` calls
    // LNK1146: the forced member went missing, and letting it pass silently
    // loses the pull -- the CRT's `_tls_used` shape of accident (`COFF-TEST
    // undefined.sh`; `lld-link` crashes on this input, so it answers
    // nothing). The refusal waits until the inputs have been opened, so the
    // split spelling `/INCLUDE: wanted` still says which file it could not
    // open -- the reading both references share (`inclchain.rs` condition 8).
    if args.include.iter().any(|name| name.is_empty()) {
        fatal!("mold-link: /INCLUDE: an argument is required");
    }
    // `/WHOLEARCHIVE` reaches the link from both sides: the archives written
    // as inputs are marked, and the archives only the option names are read
    // as though they had been written too -- searched the way a bare input
    // name is, so `/LIBPATH:` answers a library the command line left unsaid,
    // and a name nothing holds fails with the reason the search gives
    // (`COFF-TEST whole-archive.sh`, conditions 1, 4 and 5).
    let mut timer = timers.start("whole_read");
    if args.whole_all || !args.whole_archive.is_empty() {
        let mut matched_asked = vec![false; args.whole_archive.len()];
        for library in libraries.iter_mut() {
            if args.whole_all {
                library.whole = true;
            }
            for (asked, matched) in args.whole_archive.iter().zip(&mut matched_asked) {
                if whole_archive_matches(&library.name, asked) {
                    library.whole = true;
                    *matched = true;
                }
            }
        }
        let unsaid: Vec<PathBuf> = args
            .whole_archive
            .iter()
            .zip(matched_asked)
            .filter(|&(_, matched)| !matched)
            .map(|(asked, _)| PathBuf::from(asked))
            .collect();
        if !unsaid.is_empty() {
            let first_new = libraries.len();
            read_inputs(
                storage,
                daemon.as_deref_mut(),
                &unsaid,
                &mut defaults,
                &mut inputs,
                &mut libraries,
                &timers,
            );
            for library in libraries[first_new..].iter_mut() {
                library.whole = true;
            }
        }
    }
    timer.stop();
    // A section that asks for a wider bed than `/ALIGN:` offers cannot be
    // placed anywhere in the image. MSVC refuses this (LNK1164) while
    // `lld-link` writes an image the loader will not start, and the report
    // asks for the refusing side -- name the section, its request, and the
    // value (`COFF-TEST coff-options-align.sh`, condition 5).
    if let Some(want) = args.align {
        for input in inputs.iter() {
            for section in &input.object.sections {
                let need = section_alignment(section.record.characteristics.get());
                if need as u32 > want {
                    fatal!(
                        "mold-link: /ALIGN:{want}: section {} of {} requires alignment {need}",
                        String::from_utf8_lossy(section.name),
                        input.name
                    );
                }
            }
        }
    }
    // A `/DLL` whose entry was not named still asks the libraries for the
    // CRT's library startup, which is where `lld-link` looks: measured on a
    // proc-macro DLL, its entry is `_DllMainCRTStartup` from
    // `msvcrt.lib(dll_dllmain.obj)`, and taking that object is what carries
    // the CRT's own directives on -- that member's chain reaches
    // `initializers.obj`, whose `/DEFAULTLIB:` lines open `vcruntime.lib`
    // and `ucrt.lib`, and those answer `__CxxFrameHandler3` and the
    // `api-ms-win-crt-*` imports every CRT-linked DLL needs. Unlike a
    // program, a library whose startup nothing defines still links, at a
    // zero entry (段階 FIELD-1A).
    // When `/ENTRY:` was not specified for an executable, infer the Unicode
    // CRT startup (`wWinMainCRTStartup` / `wmainCRTStartup`) if the inputs
    // define `wWinMain` / `wmain` rather than `WinMain` / `main`, matching
    // `lld-link` and `link.exe`.
    if !args.entry_given && !args.dll {
        let (primary, unicode) = if args.subsystem == IMAGE_SUBSYSTEM_WINDOWS_GUI {
            (b"WinMain".as_slice(), b"wWinMain".as_slice())
        } else {
            (b"main".as_slice(), b"wmain".as_slice())
        };
        let (mut has_primary, mut has_unicode) = (false, false);
        if inputs.len() >= 32 {
            let found = parallel_map(&inputs, |input| {
                let mut p = false;
                let mut u = false;
                for name in defines_of(input) {
                    if name == primary {
                        p = true;
                        break;
                    } else if name == unicode {
                        u = true;
                    }
                }
                (p, u)
            });
            has_primary = found.iter().any(|&(p, _)| p);
            has_unicode = found.iter().any(|&(_, u)| u);
        } else {
            for input in &inputs {
                for name in defines_of(input) {
                    if name == primary {
                        has_primary = true;
                        break;
                    } else if name == unicode {
                        has_unicode = true;
                    }
                }
                if has_primary {
                    break;
                }
            }
        }
        if !has_primary {
            let primary_h = fast_hash_bytes(primary);
            let unicode_h = fast_hash_bytes(unicode);
            for lib in &libraries {
                for &(h, s, _) in lib.symbols.iter() {
                    if h == primary_h && s == primary {
                        has_primary = true;
                        break;
                    } else if !has_unicode && h == unicode_h && s == unicode {
                        has_unicode = true;
                    }
                }
                if has_primary {
                    break;
                }
            }
        }
        if !has_primary && has_unicode {
            args.entry = Some(
                if args.subsystem == IMAGE_SUBSYSTEM_WINDOWS_GUI {
                    "wWinMainCRTStartup"
                } else {
                    "wmainCRTStartup"
                }
                .to_owned(),
            );
        }
    }
    let entry_name = args
        .entry
        .clone()
        .unwrap_or_else(|| if args.dll { "_DllMainCRTStartup".to_owned() } else { String::new() });
    let target_key = daemon.as_deref_mut().map(|daemon| {
        let key = args.target_key(&defaults);
        daemon.touch_target(&key);
        key
    });
    let mut timer = timers.start("select_members");
    let selection_enabled = daemon.is_some()
        && std::env::var_os("MOLD_NO_SEL_CACHE").is_none()
        && std::env::var_os("MOLD_TRACE_MEMBERS").is_none();
    let (imports, selection_hit) = match (storage, daemon.as_deref_mut(), &target_key) {
        (Some(storage), Some(daemon), Some(key)) if selection_enabled => select_cached_members(
            storage,
            daemon,
            key,
            &args,
            &mut inputs,
            &mut libraries,
            &mut defaults,
            &entry_name,
            &timers,
        ),
        (_, daemon, _) => (
            select_members(
                storage,
                daemon,
                &mut inputs,
                &mut libraries,
                &mut defaults,
                &entry_name,
                &args.delay_loads,
                args.guard.cf_enabled(),
                &timers,
                None,
            ),
            false,
        ),
    };
    timer.stop();
    // A name the link was told to ask for has to be answered even though no
    // object refers to it. `lld-link` reports `undefined symbol` for it, and a
    // silently dropped directive would leave, say, the CRT's thread-local
    // support out of the image while the link claims to have worked.
    if !defaults.forces.is_empty() {
        let mut needed: FastSet<&[u8]> = FastSet::default();
        for name in &defaults.forces {
            needed.insert(name.as_slice());
            if let Some(plain) = name.strip_prefix(b"__imp_") {
                needed.insert(plain);
            }
            for alias in defaults.aliases_for(name) {
                needed.insert(alias);
                if let Some(plain) = alias.strip_prefix(b"__imp_") {
                    needed.insert(plain);
                }
            }
        }
        let found_per_input = parallel_map(&inputs, |input| {
            let mut hits = Vec::new();
            for sym in defines_of(input) {
                if needed.contains(sym) {
                    hits.push(sym);
                }
            }
            hits
        });
        let mut defined: FastSet<&[u8]> = FastSet::default();
        for hits in found_per_input {
            defined.extend(hits);
        }
        let import_set: FastSet<&[u8]> = imports.iter().map(|i| i.name.as_slice()).collect();
        let is_answered = |candidate: &[u8]| {
            defined.contains(candidate)
                || candidate.strip_prefix(b"__imp_").is_some_and(|plain| defined.contains(plain))
                || import_set.contains(candidate)
                || import_set.contains(import_name(candidate))
        };
        for name in defaults.forces.clone() {
            let answered =
                is_answered(&name) || defaults.aliases_for(&name).into_iter().any(is_answered);
            if !answered && args.force_unresolved {
                warn_print(
                    args.wx,
                    &format!(
                        "mold-link: warning: undefined symbol: {}, asked for by /INCLUDE",
                        String::from_utf8_lossy(&name)
                    ),
                );
            } else if !answered {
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
    if args.guard.cf_enabled() {
        roots.push(b"_load_config_used".to_vec());
    }
    if imports.iter().any(|i| i.delay) {
        roots.push(b"__delayLoadHelper2".to_vec());
    }
    // The names the image promises to hand out are roots too: whatever the
    // loader is to answer `GetProcAddress` with has to be in the image,
    // however little of the link refers to it -- measured against
    // `lld-link`, which keeps the exported COMDAT under `/OPT:REF`. The
    // startup a `/DLL` enters by default is a root under that name already:
    // when the link holds one it is not unreferenced rubbish, and when it
    // holds none nothing is pulled for the name (段階 FIELD-1A).
    let mut export_specs = args.exports.clone();
    export_specs.extend_from_slice(&defaults.exports);
    roots.extend(export_specs.iter().map(|spec| spec.target().to_vec()));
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
    let icf_mode = match args.opt_icf {
        Some(explicit) => explicit,
        None if discard_unreferenced => IcfMode::All,
        None => IcfMode::None,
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
    let debug_pdb = args.debug.then(|| {
        // `/PDB:` says where the file goes and what the record names. Without
        // it, the name is the output's with the extension replaced -- `lld-link`
        // and `link.exe` do that, and appending `.pdb` to the whole path left
        // Cargo looking for `hello.pdb` beside `hello.exe` and finding nothing
        // (段階4-B-PDBNAME). The derived path is made absolute: a build system
        // may hand a bare `/OUT:name.exe`, and a relative debug file would land
        // in whatever directory the linker happens to run from.
        match args.pdb.as_deref().filter(|name| !name.is_empty()) {
            Some(name) => name.to_owned(),
            None => {
                let out = args.output.with_extension("pdb");
                std::path::absolute(&out).unwrap_or(out).to_string_lossy().into_owned()
            }
        }
    });
    let debug_chunk = (debug_pdb.is_some() || args.cet_compat).then(|| {
        let cv_path = debug_pdb.as_deref().map(|pdb| {
            args.pdb_alt_path
                .as_deref()
                .map(|alt| expand_pdb_alt_path(alt, pdb))
                .unwrap_or_else(|| pdb.to_owned())
        });
        debug_chunk_bytes(cv_path.as_deref(), args.cet_compat)
    });
    // A `/DLL` -- and, the same way, an executable that promises exports --
    // hands out the names collected above as a directory table the loader
    // searches. Its size follows from the names alone, so its bytes can ride
    // at the front of the linker's own chunk, the debug directory behind
    // them, and the addresses they hold wait for the placement like every
    // other number (段階 FIELD-1A).
    let export_table = (!export_specs.is_empty()).then(|| {
        // What the table calls the image: `/NAME:` or the `LIBRARY`/`NAME`
        // line of a `.def` file, and failing both the output file's own
        // name -- measured on `lld-link`'s proc-macro DLL, which names
        // itself after the `/OUT:` it was given.
        let dll_name = args.dll_name.clone().unwrap_or_else(|| {
            args.output.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
        });
        build_export_table(&export_specs, dll_name.as_bytes(), args.wx)
            .unwrap_or_else(|err| fatal!("mold-link: {err}"))
    });
    let export_at = 0usize;
    let mut misc_bytes: Vec<u8> = Vec::new();
    if let Some(table) = &export_table {
        misc_bytes.extend_from_slice(&table.bytes);
        // The debug directory wants to start on a 4-byte boundary.
        misc_bytes.resize(misc_bytes.len().div_ceil(4) * 4, 0);
    }
    let debug_at = misc_bytes.len();
    if let Some(chunk) = &debug_chunk {
        misc_bytes.extend_from_slice(&chunk.bytes);
    }
    let delta_enabled = daemon.is_some()
        && !args.debug
        && args.map.is_none()
        && !args.force_unresolved
        && !args.force_duplicates
        && args.output != Path::new("-")
        && std::env::var_os("MOLD_NO_DELTA_PE").is_none()
        && std::env::var_os("MOLD_DEBUG_ICF").is_none();
    let mut manifest_hash = None;
    if args.manifest && !args.manifest_inputs.is_empty() {
        let mut files = Vec::new();
        for path in &args.manifest_inputs {
            match std::fs::read(path) {
                Ok(bytes) => files.push(bytes),
                Err(err) => fatal!("mold-link: /MANIFESTINPUT: cannot read {path}: {err}"),
            }
        }
        let xml = merge_manifest_xml(&files);
        if xml.is_empty() {
            fatal!("mold-link: /MANIFESTINPUT: the given manifest files hold no bytes");
        }
        let id = if args.dll {
            crate::coff::IMAGE_MANIFEST_RESOURCE_ID_DLL
        } else {
            crate::coff::IMAGE_MANIFEST_RESOURCE_ID
        };
        if delta_enabled {
            manifest_hash = Some(xxh3::xxh3_64(&xml));
        }
        defaults.resources.push(ResourceEntry {
            res_type: ResourceId::Id(IMAGE_RT_MANIFEST),
            name: ResourceId::Id(id),
            language: 0,
            data: xml,
        });
    }
    let implib_path = import_library_path(&args);
    if let (Some(daemon), Some(key)) = (daemon.as_deref_mut(), &target_key) {
        if delta_enabled && selection_hit {
            let mut timer = timers.start("delta_pe");
            let target = daemon.target_cache.get_mut(key).unwrap();
            if let Some(pe) = &mut target.pe
                && pe.patch(&args, &inputs, manifest_hash, discard_unreferenced)
            {
                pe.last_used_epoch = daemon.epoch;
                daemon.stats.delta_pe_patches += 1;
                timer.stop();
                t_all.stop();
                print_link_timers(&timers, true);
                return 0;
            }
        }
        // A failed full link must leave no layout associated with a different
        // selection or with a partially written side output.
        if let Some(stale) = daemon.target_cache.get_mut(key).unwrap().pe.take() {
            daemon.defer_drop(stale);
        }
    }

    let mut timer = timers.start("layout");
    let mut link = layout(
        inputs,
        &defaults.merges,
        discard_unreferenced,
        icf_mode,
        args.map.is_some(),
        &roots,
        &defaults.aliases,
        &misc_bytes,
        &timers,
    );
    timer.stop();
    let mut directories = Vec::new();
    for attrs in defaults.section_attributes.iter().chain(&args.section_attributes) {
        for section in link.sections.iter_mut().filter(|section| section.name == attrs.name) {
            section.characteristics =
                (section.characteristics & !attrs.clear_mask) | attrs.set_mask;
        }
    }
    if let Some(table) = &export_table {
        let Some((section, at)) = link.misc_chunk else {
            unreachable!("layout places the chunk it was given");
        };
        directories.push((
            crate::coff::IMAGE_DIRECTORY_ENTRY_EXPORT,
            writer::DirectoryRef {
                section,
                offset: (at + export_at) as u32,
                size: table.bytes.len() as u32,
            },
        ));
    }
    let debug = debug_chunk.map(|chunk| {
        let Some((section, at)) = link.misc_chunk else {
            unreachable!("layout places the chunk it was given");
        };
        let entry = at + debug_at;
        directories.push((
            crate::coff::IMAGE_DIRECTORY_ENTRY_DEBUG,
            writer::DirectoryRef { section, offset: entry as u32, size: chunk.dir_size as u32 },
        ));
        DebugRecord {
            section,
            entry,
            dir_size: chunk.dir_size,
            codeview: chunk.codeview.map(|(rel, size)| (entry + rel, size)),
            cet_compat: chunk.cet_compat.map(|rel| entry + rel),
        }
    });
    let resource_patches = if defaults.resources.is_empty() {
        None
    } else {
        let built = resource::try_build_rsrc(&defaults.resources)
            .unwrap_or_else(|err| fatal!("mold-link: .rsrc: {err}"));
        let section =
            find_or_add(&mut link, b".rsrc", IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ);
        let sec = &mut link.sections[section];
        let base = append_tail(sec, 4, 0);
        let size = built.bytes.len() as u32;
        let offset = u32::try_from(base)
            .unwrap_or_else(|_| fatal!("mold-link: .rsrc: section offset exceeds 32 bits"));
        sec.contents.extend(built.bytes);
        directories
            .push((IMAGE_DIRECTORY_ENTRY_RESOURCE, writer::DirectoryRef { section, offset, size }));
        Some((section, offset, built.data_rva_offsets))
    };

    // What every input defines, as the section and the offset inside it. The
    // relocation pass reads this, and the offsets already count the linker's
    // chunk because it was placed with the sections (段階4-B-MISC).
    let mut timer = timers.start("definitions");
    let definitions = collect_definitions(&link, args.force_duplicates, args.wx);
    timer.stop();

    // The import tables and the thunks that answer a plain name are part of
    // the image's sections, so they are appended before anything is placed.
    let mut timer = timers.start("imports");
    let imports = if discard_unreferenced && !imports.is_empty() {
        prune_unreferenced_imports(imports, &link, &definitions, &defaults, &roots)
    } else {
        imports
    };
    let regular_imports: Vec<_> = imports.iter().filter(|i| !i.delay).cloned().collect();
    let delay_imports: Vec<_> = imports.iter().filter(|i| i.delay).cloned().collect();
    let placed = place_imports(&mut link, &regular_imports);
    let delay_placed = place_delay_imports(&mut link, &delay_imports);
    if let Some(plan) = &delay_placed {
        directories.push((IMAGE_DIRECTORY_ENTRY_DELAY_IMPORT, plan.directory));
    }
    timer.stop();
    // The names the linker supplies for itself: the slots and thunks of the
    // import tables, and `__ImageBase`, which names the first byte of the
    // image -- before the first section, so it cannot belong to one.
    let mut provided = placed.as_ref().map(|p| p.definitions.clone()).unwrap_or_default();
    if let Some(plan) = &delay_placed {
        provided.extend(plan.definitions.clone());
    }
    provided.insert(
        b"__ImageBase".to_vec(),
        Definition { section: relocate::ABSOLUTE, offset: 0, file: usize::MAX, public_type: None },
    );
    // A name that folded away under `/OPT:ICF` answers wherever its survivor
    // came to rest -- so does the entry point if the link names one, and so
    // does every table that asks by name rather than by relocation.
    if !link.folded_sections.is_empty() {
        let mut by_file: FastMap<usize, FastMap<usize, (usize, u32, usize)>> = FastMap::default();
        for (&(foi, fsi), &(soi, ssi)) in &link.folded_sections {
            if let Some((gi, offset)) = link.placed[soi].get(ssi).copied().flatten() {
                by_file.entry(foi).or_default().insert(fsi, (gi, offset as u32, soi));
            }
        }
        for (foi, secs) in by_file {
            for sym in &link.inputs[foi].object.symbols {
                if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL && !sym.name.is_empty() {
                    let sec = sym.record.section_number.get();
                    if sec > 0
                        && let Some(&(gi, offset, soi)) = secs.get(&(sec as usize - 1))
                    {
                        provided.entry(sym.name.to_vec()).or_insert(Definition {
                            section: gi,
                            offset: offset + sym.record.value.get(),
                            file: soi,
                            public_type: None,
                        });
                    }
                }
            }
        }
    }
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
    for name in [b"__AbsoluteZero".as_slice(), b"__enclave_config"] {
        provided.entry(name.to_vec()).or_insert(Definition {
            section: relocate::CONSTANT,
            offset: 0,
            file: usize::MAX,
            public_type: None,
        });
    }
    add_alias_definitions(&mut provided, &definitions, &defaults);
    // Locally defined symbol imported (LNK4217): when a live section, root, or
    // export references `__imp_<sym>` via `__declspec(dllimport)` but `<sym>`
    // is defined in this same image (common in monolithic DLL builds like
    // TensorFlow), synthesize an 8-byte pointer slot in `.rdata` pointing to
    // `<sym>` (with a DIR64 base relocation unless `<sym>` is a constant),
    // matching `link.exe` and `lld-link`.
    let mut local_imp_slots: Vec<(usize, u32, LocalImpTarget)> = Vec::new();
    {
        let mut candidates: FastMap<SymId, (&[u8], LocalImpTarget)> = FastMap::default();
        for (id, &name) in link.sym_table.names.iter().enumerate() {
            let Some(plain) = name.strip_prefix(b"__imp_") else { continue };
            if definitions.get(name).is_some() || provided.contains_key(name) {
                continue;
            }
            if let Some(def) = definitions.get(plain).or_else(|| provided.get(plain))
                && let Some(target) = LocalImpTarget::from_definition(def, link.sections.len())
            {
                candidates.insert(id as SymId, (name, target));
            }
        }
        if !candidates.is_empty() {
            let mut live_ids: FastSet<SymId> = FastSet::default();
            for root in &roots {
                if let Some(id) = link.sym_table.lookup(root)
                    && candidates.contains_key(&id)
                {
                    live_ids.insert(id);
                }
                for alias in defaults.aliases_for(root) {
                    if let Some(id) = link.sym_table.lookup(alias)
                        && candidates.contains_key(&id)
                    {
                        live_ids.insert(id);
                    }
                }
            }
            let obj_indices: Vec<usize> = (0..link.inputs.len()).collect();
            let per_obj = parallel_map(&obj_indices, |&oi| {
                let obj = &link.inputs[oi].object;
                let sym_ids = &link.sym_table.obj_sym_ids[oi];
                let mut hits = Vec::new();
                if !sym_ids.iter().any(|id| candidates.contains_key(id)) {
                    return hits;
                }
                for (si, placed) in link.placed[oi].iter().enumerate() {
                    if placed.is_none() {
                        continue;
                    }
                    for reloc in obj.sections[si].relocations {
                        let record = reloc.symbol_table_index.get() as usize;
                        let Some(pos) = obj
                            .sym_index_to_pos
                            .get(record)
                            .copied()
                            .filter(|&p| p != u32::MAX)
                        else {
                            continue;
                        };
                        let id = sym_ids[pos as usize];
                        if candidates.contains_key(&id) {
                            hits.push(id);
                        }
                    }
                }
                hits
            });
            for hits in per_obj {
                live_ids.extend(hits);
            }
            if !live_ids.is_empty() {
                let mut sorted_ids: Vec<SymId> = live_ids.into_iter().collect();
                sorted_ids.sort_unstable();
                let rdata = find_or_add(
                    &mut link,
                    b".rdata",
                    IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ,
                );
                let base = append_tail(&mut link.sections[rdata], 8, 0);
                let new_len = link.sections[rdata].contents.len() + sorted_ids.len() * 8;
                link.sections[rdata].contents.resize(new_len, 0);
                local_imp_slots.reserve(sorted_ids.len());
                for (idx, id) in sorted_ids.into_iter().enumerate() {
                    let (imp_name, target) = candidates[&id];
                    let slot_off = (base + idx * 8) as u32;
                    provided.insert(
                        imp_name.to_vec(),
                        Definition {
                            section: rdata,
                            offset: slot_off,
                            file: usize::MAX,
                            public_type: None,
                        },
                    );
                    local_imp_slots.push((rdata, slot_off, target));
                }
                add_alias_definitions(&mut provided, &definitions, &defaults);
            }
        }
    }
    // A `/DLL` whose entry was not named asks the libraries for the CRT's
    // library startup, the name `lld-link` defaults to, underscore and all
    // (measured: stop with `undefined symbol: _DllMainCRTStartup` when
    // nothing can answer it, and take `msvcrt.lib(dll_dllmain.obj)` from a
    // 0x186D0 entry when the search holds it). This linker asks the same and
    // links anyway at a zero entry when nothing answers -- the loader reads
    // that as "nothing to start", which is what a startup-free library
    // needs (段階 FIELD-1A).
    let entry = if args.force_unresolved {
        let entry = find_entry(&link, &definitions, &provided, &entry_name);
        if entry.is_none() {
            warn_print(
                args.wx,
                &format!(
                    "mold-link: warning: /ENTRY:{entry_name}: no input object or import defines it"
                ),
            );
        }
        entry
    } else if args.dll && args.entry.is_none() {
        find_entry(&link, &definitions, &provided, &entry_name)
    } else {
        Some(entry_ref(&link, &definitions, &provided, &entry_name))
    };

    let guard_cf = args.guard.cf_enabled();
    let mut timer = timers.start("guard_tables");
    let guard_tables = build_guard_tables(
        &mut link,
        &definitions,
        &mut provided,
        entry,
        &export_specs,
        args.guard,
        delay_placed.as_ref(),
    );
    timer.stop();

    // The header names more than the imports when the image holds the things
    // that need naming: the unwind tables, the load configuration, the TLS
    // directory, and the range the loader writes function addresses into.
    // Without them a linker can produce an image that the loader runs into a
    // wall -- measured with the CRT, where every one of these was missing.
    directories.extend(named_directories(
        &link,
        &misc_bytes,
        &definitions,
        &provided,
        placed.as_ref(),
    ));

    // The stack and heap the header advertises: what the last mention asked
    // for, or the defaults a link that says nothing keeps.
    let (stack_reserve, stack_commit) =
        args.stack.unwrap_or((DEFAULT_STACK_RESERVE, DEFAULT_COMMIT));
    let (heap_reserve, heap_commit) = args.heap.unwrap_or((DEFAULT_STACK_RESERVE, DEFAULT_COMMIT));
    let options = writer::Options {
        machine: IMAGE_FILE_MACHINE_AMD64,
        entry,
        subsystem: args.subsystem,
        is_dll: args.dll,
        is_fixed: args.is_fixed,
        up_system_only: args.driver_uponly,
        wdm_driver: args.driver_wdm,
        timestamp: args.timestamp,
        dynamic_base: args.dynamic_base,
        nx_compat: args.nx_compat,
        guard_cf,
        uninitialized_data: link.uninitialized_data,
        image_base: args.base.unwrap_or(if args.dll {
            DEFAULT_DLL_IMAGE_BASE
        } else {
            DEFAULT_IMAGE_BASE
        }),
        stack_reserve,
        stack_commit,
        heap_reserve,
        heap_commit,
        section_alignment: args.align.unwrap_or(DEFAULT_SECTION_ALIGNMENT),
        file_alignment: DEFAULT_FILE_ALIGNMENT,
        operating_system_version: args.operating_system_version(),
        subsystem_version: args.subsystem_version(),
        imports: placed.as_ref().map(|p| p.directory),
        directories,
    };
    let mut sections = std::mem::take(&mut link.sections);

    if let Err(err) = check_pdata(&sections) {
        fatal!("mold-link: {err}");
    }

    let mut options = options;
    let mut timer = timers.start("place");
    let resolved_by_id = resolve_targets(&link.sym_table, &definitions, &provided);
    if !args.is_fixed {
        let _t_rel_base = timer.handle().child("rel_base");
        let reloc_idx = sections.len();
        let mut reloc = writer::OutputSection::new(
            b".reloc".to_vec(),
            IMAGE_SCN_CNT_INITIALIZED_DATA | IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_DISCARDABLE,
        );
        // Reserve a row in the section table for the prospective .reloc.
        // The writer omits sections whose virtual and raw sizes are both zero.
        reloc.virtual_extra = 1;
        sections.push(reloc);
        writer::place(&options, &mut sections).unwrap_or_else(|err| fatal!("mold-link: {err}"));
        let sec_rvas: Vec<_> = sections.iter().map(|sec| sec.rva).collect();
        let mut moved =
            collect_base_relocs(&link, &definitions, &provided, &resolved_by_id, &sec_rvas);
        if let Some(plan) = &delay_placed {
            for entry in plan.dlls.iter().flat_map(|dll| &dll.entries) {
                moved.push((
                    sections[entry.slot.0].rva + entry.slot.1,
                    relocate::IMAGE_REL_BASED_DIR64,
                ));
            }
        }
        for &(gi, slot_off, target) in &local_imp_slots {
            if !matches!(target, LocalImpTarget::Constant(_)) {
                moved.push((sections[gi].rva + slot_off, relocate::IMAGE_REL_BASED_DIR64));
            }
        }
        if moved.is_empty() {
            sections.pop();
        } else {
            parallel_sort_by(&mut moved, 8192, |a, b| a.cmp(b));
            let reloc = &mut sections[reloc_idx];
            reloc.contents = relocate::base_relocations_from_sorted(&moved);
            reloc.virtual_extra = 0;
            options.directories.push((
                crate::coff::IMAGE_DIRECTORY_ENTRY_BASERELOC,
                writer::DirectoryRef {
                    section: reloc_idx,
                    offset: 0,
                    size: reloc.raw_len() as u32,
                },
            ));
        }
    }
    let placement =
        writer::place(&options, &mut sections).unwrap_or_else(|err| fatal!("mold-link: {err}"));
    timer.stop();

    let delay_helper = if delay_placed.is_some() {
        let name = b"__delayLoadHelper2".as_slice();
        match definitions.get(name).or_else(|| provided.get(name)) {
            Some(def) => {
                sections.get(def.section).map(|section| section.rva + def.offset).unwrap_or_else(
                    || fatal!("mold-link: __delayLoadHelper2 sits outside every section"),
                )
            }
            None if args.force_unresolved => {
                warn_print(args.wx, "mold-link: warning: undefined symbol: __delayLoadHelper2");
                0
            }
            None => fatal!("mold-link: undefined symbol: __delayLoadHelper2"),
        }
    } else {
        0
    };
    // The export table's addresses: written into the linker's chunk once the
    // placement fixed them. Its fields are relative, so the loader's rebasing
    // finds them right wherever the image lands, and this one table needs no
    // base relocations of its own -- unlike the fields the pass above walked,
    // which hold addresses outright (段階 FIELD-1A).
    let mut pe_diagnostics = false;
    let mut export_patches = Vec::new();
    if let (Some(table), Some((gi, at))) = (&export_table, link.misc_chunk) {
        let base = sections[gi].rva + (at + export_at) as u32;
        for (offset, target) in &table.patches {
            let rva = match target {
                ExportTarget::Inside(off) => base + off,
                ExportTarget::Symbol(name, from_def) => {
                    match definitions.get(name.as_slice()).or_else(|| provided.get(name.as_slice()))
                    {
                        Some(definition) if definition.section < sections.len() => {
                            sections[definition.section].rva + definition.offset
                        }
                        Some(_) => fatal!(
                            "mold-link: export {}: it sits outside every section, so the table cannot hold its address",
                            display(name)
                        ),
                        None if args.force_unresolved => {
                            warn_print(
                                args.wx,
                                &format!(
                                    "mold-link: warning: export {}: no input object or import defines it; its slot stays empty",
                                    display(name)
                                ),
                            );
                            0
                        }
                        None if *from_def => {
                            // A module definition file may describe a name a
                            // later build will supply; leaving its slot empty
                            // and saying so keeps today's link honest.
                            pe_diagnostics = true;
                            mold_common::notice!(
                                "mold-link: export {}: no input object defines it; its slot stays empty",
                                display(name)
                            );
                            0
                        }
                        None => fatal!(
                            "mold-link: export {}: no input object or import defines it",
                            display(name)
                        ),
                    }
                }
            };
            let pos = at + export_at + offset;
            export_patches.push((gi, pos, rva));
        }
    }
    // Only the resource data entries contain RVAs. Directory offsets remain
    // relative to the tree, including when another input contributes to .rsrc.
    let mut resource_rvas = Vec::new();
    if let Some((section, base, patches)) = resource_patches {
        let rsrc = &sections[section];
        let tree_rva = rsrc
            .rva
            .checked_add(base)
            .unwrap_or_else(|| fatal!("mold-link: .rsrc: resource tree RVA exceeds 32 bits"));
        for (entry, data) in patches {
            let at = base as usize + entry;
            let rva = tree_rva
                .checked_add(data)
                .unwrap_or_else(|| fatal!("mold-link: .rsrc: resource data RVA exceeds 32 bits"));
            resource_rvas.push((section, at, rva));
        }
    }

    let mut timer = timers.start("image");
    let mut out = FastOutput::open(&args.output, placement.file_len);
    writer::write_into(&options, &placement, &sections, out.buf());
    if let Some((gi, at)) = link.misc_chunk {
        section_bytes_mut(out.buf(), &sections[gi])[at..at + misc_bytes.len()]
            .copy_from_slice(&misc_bytes);
    }
    timer.stop();

    let mut timer = timers.start("relocate");
    let result = (|| {
        let image = out.buf();
        let mut t_rel_apply = timer.handle().child("rel_apply");
        copy_and_relocate_into(
            &link,
            &definitions,
            &provided,
            &resolved_by_id,
            &sections,
            image,
            options.image_base,
            args.force_unresolved,
            args.wx,
        )?;
        t_rel_apply.stop();
        if let Some(plan) = &placed {
            patch_imports(image, &sections, plan)?;
        }
        patch_guard_tables(image, &sections, &guard_tables);
        if let Some(plan) = &delay_placed {
            patch_delay_imports(image, &sections, plan, delay_helper, options.image_base)?;
        }
        for &(gi, slot_off, target) in &local_imp_slots {
            let va = match target {
                LocalImpTarget::Constant(value) => u64::from(value),
                LocalImpTarget::Absolute(rva) => options.image_base + u64::from(rva),
                LocalImpTarget::Section { gi, offset } => {
                    options.image_base + u64::from(sections[gi].rva + offset)
                }
            };
            let at = slot_off as usize;
            section_bytes_mut(image, &sections[gi])[at..at + 8].copy_from_slice(&va.to_le_bytes());
        }
        if guard_cf {
            let config = ["_load_config_used", "__load_config_used"].iter().find_map(|name| {
                provided.get(name.as_bytes()).or_else(|| definitions.get(name.as_bytes()))
            });
            let declared = config.and_then(|def| {
                let at = def.offset as usize;
                let bytes = section_bytes(image, sections.get(def.section)?).get(at..at + 4)?;
                Some(u32::from_le_bytes(bytes.try_into().ok()?))
            });
            match declared {
                None | Some(0) => {
                    pe_diagnostics = true;
                    warn_result(
                        args.wx,
                        "mold-link: warning: Control Flow Guard is enabled but '_load_config_used' is missing",
                    )?;
                }
                Some(size) => {
                    let flags = config
                        .filter(|_| size >= 0x94)
                        .and_then(|def| {
                            let at = def.offset as usize + 0x90;
                            let bytes =
                                section_bytes(image, sections.get(def.section)?).get(at..at + 4)?;
                            Some(u32::from_le_bytes(bytes.try_into().ok()?))
                        })
                        .unwrap_or(0);
                    if flags & 0x100 == 0 {
                        pe_diagnostics = true;
                        warn_result(
                            args.wx,
                            "mold-link: warning: GuardFlags not set correctly in '_load_config_used'",
                        )?;
                    }
                }
            }
        }
        for (gi, at, rva) in export_patches.into_iter().chain(resource_rvas) {
            section_bytes_mut(image, &sections[gi])[at..at + 4].copy_from_slice(&rva.to_le_bytes());
        }
        if let Some(record) = &debug {
            patch_debug_record(image, &sections, record);
        }
        Ok::<(), String>(())
    })();
    if let Err(msg) = result {
        drop(out);
        fatal!("{msg}");
    }
    timer.stop();

    let mut t_pdb = timers.start("pdb");
    if let (Some(pdb), Some(record)) = (&debug_pdb, &debug) {
        let (cv_record, cv_record_size) =
            record.codeview.expect("CodeView debug record present when /DEBUG is active");
        // The synthetic `* Linker *` module names where the link ran, which
        // `lld-link` records the same way (段階4-B-xxv). The command line is the
        // argv this process was given, response file and all.
        let cwd =
            std::env::current_dir().map(|path| path.display().to_string()).unwrap_or_default();
        let exe =
            std::env::current_exe().map(|path| path.display().to_string()).unwrap_or_default();
        let cmd = std::iter::once(argv0)
            .chain(req_args.iter().map(OsString::as_os_str))
            .map(OsStr::to_string_lossy)
            .collect::<Vec<_>>()
            .join(" ");
        let provenance =
            pdb::Provenance { producer: "mold-link", cwd: &cwd, exe: &exe, pdb, cmd: &cmd };
        // The ranges the linker wrote itself, as contribution rows.
        let section = &sections[record.section];
        let mut linker_rows = vec![
            pdb::Contribution {
                section: (record.section + 1) as u16,
                offset: record.entry as u32,
                length: record.dir_size as u32,
                characteristics: section.characteristics,
                data_crc: 0,
            },
            pdb::Contribution {
                section: (record.section + 1) as u16,
                offset: cv_record as u32,
                length: cv_record_size as u32,
                characteristics: section.characteristics,
                data_crc: 0,
            },
        ];
        if let Some(cet_offset) = record.cet_compat {
            linker_rows.push(pdb::Contribution {
                section: (record.section + 1) as u16,
                offset: cet_offset as u32,
                length: 4,
                characteristics: section.characteristics,
                data_crc: 0,
            });
        }
        let types = {
            let _t_types = t_pdb.handle().child("pdb_types");
            type_streams(&link, target_key.as_ref(), daemon.as_deref_mut())
        };
        let mut t_publics = t_pdb.handle().child("pdb_publics");
        let n_defs = definitions.by_id.len();
        let mut publics: Vec<_> = if n_defs >= 8192 {
            let chunk = (n_defs / (configured_threads() * 4)).clamp(1024, 8192);
            let ranges: Vec<(usize, usize)> =
                (0..n_defs).step_by(chunk).map(|s| (s, (s + chunk).min(n_defs))).collect();
            let chunks = parallel_map(&ranges, |&(lo, hi)| {
                let mut local = Vec::new();
                for (&name, def) in
                    definitions.sym_table.names[lo..hi].iter().zip(&definitions.by_id[lo..hi])
                {
                    if let Some(def) = def.as_ref()
                        && let Some(public_type) = def.public_type
                    {
                        local.push(pdb::PublicSymbol {
                            name,
                            section: (def.section + 1) as u16,
                            offset: def.offset,
                            is_function: public_type & 0x30 == 0x20,
                        });
                    }
                }
                local
            });
            let total: usize = chunks.iter().map(Vec::len).sum();
            let mut merged = Vec::with_capacity(total);
            for chunk in chunks {
                merged.extend(chunk);
            }
            merged
        } else {
            definitions
                .iter()
                .filter_map(|(name, def)| {
                    Some(pdb::PublicSymbol {
                        name,
                        section: (def.section + 1) as u16,
                        offset: def.offset,
                        is_function: def.public_type? & 0x30 == 0x20,
                    })
                })
                .collect()
        };
        parallel_sort_by(&mut publics, 8192, |a, b| a.name.cmp(b.name));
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
                    let body = pdb::import_compilands(&dll, &records);
                    (dll.clone(), format!("Import:{dll}"), body)
                })
                .collect()
        };
        let mut mods = {
            let _t_modules = t_pdb.handle().child("pdb_modules");
            pdb_modules(&link, &types, &sections)
        };
        for (dll, import_name, records) in &import_modules {
            mods.push(pdb::Module {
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
            mods.push(pdb::Module {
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
        report_type_reach(types.streams(), &mods);
        let secs = {
            let _t_sections = t_pdb.handle().child("pdb_sections");
            image_section_table(out.buf())
        };
        let groups = {
            let _t_groups = t_pdb.handle().child("pdb_groups");
            pdb_groups(&link, &sections)
        };
        let guid = {
            let mut t_build = t_pdb.handle().child("pdb_build");
            let image_bytes: &[u8] = out.buf();
            let streaming = pdb::prepare_streaming_pdb_with_block_size(
                image_bytes,
                1,
                0,
                pdb,
                &mut mods,
                &secs,
                &provenance,
                types.streams(),
                &linker_rows,
                &groups,
                &publics,
                Some(&t_pdb.handle()),
                args.pdb_page_size as usize,
            );
            t_build.stop();
            let mut t_write = t_pdb.handle().child("pdb_write");
            let reuse_pdb = std::env::var_os("MOLD_NO_PDB_REUSE").is_none();
            let msf_len = streaming.msf_len();
            #[cfg(windows)]
            let write_res: Option<Result<[u8; 16], std::io::Error>> =
                match crate::file_io::MmapOutput::open(Path::new(pdb), msf_len, false, reuse_pdb) {
                    Ok(mut pdb_out) => {
                        let g = streaming.write_msf_and_finalize(pdb_out.buf());
                        Some(pdb_out.close().map(|()| g))
                    }
                    Err(_) => None,
                };
            #[cfg(not(windows))]
            let write_res: Option<Result<[u8; 16], std::io::Error>> = None;
            let res = match write_res {
                Some(r) => r,
                None => {
                    let mut pdb_bytes = vec![0u8; msf_len];
                    let g = streaming.write_msf_and_finalize(&mut pdb_bytes);
                    std::fs::write(pdb, pdb_bytes).map(|()| g)
                }
            };
            t_write.stop();
            // Skip synchronous Vec teardowns on exit and release the immutable borrow of `out`.
            if daemon.is_none() {
                std::mem::forget(streaming);
            } else {
                drop(streaming);
            }
            match res {
                Ok(g) => g,
                Err(err) => {
                    drop(out);
                    fatal!("mold-link: {pdb}: the PDB could not be written: {err}");
                }
            }
        };
        let guid_offset = section.file_offset as usize + cv_record + 4;
        out.buf()[guid_offset..guid_offset + 16].copy_from_slice(&guid);

        // The PDB buffers owned here (mods/types/publics/import_modules/groups/secs)
        // are skipped by std::mem::forget so the OS reclaims them at exit_after_cleanup(0)
        // instead of the main thread doing synchronous heap deallocation on exit.
        if let Some(daemon) = daemon.as_deref_mut() {
            drop(mods);
            drop(publics);
            daemon.defer_drop((types, import_modules, groups, secs));
        } else {
            std::mem::forget(mods);
            std::mem::forget(types);
            std::mem::forget(publics);
            std::mem::forget(import_modules);
            std::mem::forget(groups);
            std::mem::forget(secs);
        }
    }
    if args.map.is_some()
        && let Err(msg) = write_map(&args, &link, &sections, &definitions)
    {
        drop(out);
        fatal!("{msg}");
    }

    t_pdb.stop();

    // `/IMPLIB:` names the file a later link reads instead of this DLL. The
    // bytes are the shape `lld-link` writes for the same names and ordinals,
    // measured member by member, and they answer every exported name with an
    // import from the DLL rather than with code of its own (段階 FIELD-1B).
    // A DLL with exports and no said name is written to under the name the
    // build system expects to read (item 2). The library is written before
    // the image is published, so a path that cannot be written leaves no
    // half-current DLL behind (item 3; `lld-link` measuredly writes nothing).
    let mut implib_stamp = None;
    if let (Some(table), Some(path)) = (&export_table, &implib_path) {
        // The names come from the table itself: same rows, same numbers, in
        // the order the table lists them -- including the first-wins drop of
        // a duplicated name (`COFF-TEST coff-exportspec.sh` item 6).
        let entries: Vec<implib::Export> = table
            .named
            .iter()
            .map(|row| implib::Export {
                name: &row.name,
                ordinal: row.ordinal as u16,
                pinned: row.pinned,
                data: row.data,
            })
            .collect();
        let bytes = implib::build(&table.dll_name, &entries);
        if let Err(err) = std::fs::write(path, bytes) {
            drop(out);
            fatal!("mold-link: /IMPLIB: cannot write {}: {err}", path.display());
        }
        if delta_enabled {
            implib_stamp = FileStamp::read(path).ok();
        }
    }

    // Publish the executable only after the requested debug, map, and
    // library files succeed.
    let mut timer = timers.start("write");
    out.close(&args.output);
    timer.stop();

    if delta_enabled
        && selection_enabled
        && !pe_diagnostics
        && local_imp_slots.is_empty()
        && let (Some(daemon), Some(key)) = (daemon.as_deref_mut(), &target_key)
        && daemon.target_cache[key].selection.is_some()
    {
        let refreshed =
            daemon.target_cache.get_mut(key).and_then(|target| target.pe.as_mut()).is_some_and(
                |existing| {
                    existing.refresh_unchanged(
                        &args,
                        &link.inputs,
                        options.image_base,
                        &implib_path,
                        implib_stamp,
                        manifest_hash,
                        daemon.epoch,
                    )
                },
            );
        if !refreshed
            && let Some(layout) = CachedPeLayout::new(
                &args,
                &link,
                &sections,
                &definitions,
                &provided,
                options.image_base,
                implib_path,
                implib_stamp,
                manifest_hash,
                discard_unreferenced,
                daemon.epoch,
            )
        {
            daemon.store_pe_layout(key, layout);
        }
    }

    if std::env::var_os("MOLD_PDB_KINDS").is_some() {
        let mut counts = pdb::kind_counts();
        counts.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        for (kind, count) in counts.iter().take(24) {
            mold_common::notice!("mold-link: kind {kind:#06x}: {count}");
        }
    }
    t_all.stop();
    print_link_timers(&timers, daemon.is_some());
    // Skip tearing down thousands of mapped files and arena vectors after the
    // output files have been flushed and atomically published, matching `mold`
    // and `lld-link`.
    if daemon.is_none() {
        fast_exit(0);
    }
    0
}

/// `MOLD_ARGV_LOG=<path>` records the arguments this process was handed, one
/// per line, before anything is read. A build system's link -- Cargo's, for
/// instance -- can then be replayed with another build of this linker, which is
/// how the `.tls` fold is being bisected (段階4-B-xxxv). Recording is best
/// effort: a log that cannot be written is reported, and the link goes ahead.
fn record_argv_with_args(args: &[OsString]) {
    let Some(path) = std::env::var_os("MOLD_ARGV_LOG") else { return };
    let text = argv_log_text(args);
    use std::io::Write;
    match std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        Ok(mut file) => {
            if let Err(err) = file.write_all(text.as_bytes()) {
                mold_common::notice!("mold-link: could not write to the argument log: {err}");
            }
        }
        Err(err) => {
            mold_common::notice!("mold-link: could not open {}: {err}", path.to_string_lossy())
        }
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

fn print_link_timers(timers: &Timers, daemon: bool) {
    if std::env::var_os("MOLD_TIME").is_some() {
        if daemon {
            let mut buf = Vec::new();
            timers.print(&mut buf);
            mold_common::error::write_stderr(&buf);
        } else {
            timers.print(&mut std::io::stderr());
        }
    }
}

fn merge_manifest_xml(files: &[Vec<u8>]) -> Vec<u8> {
    if files.len() == 1 {
        return files[0].clone();
    }
    let mut opening = None;
    let mut contents = Vec::new();
    for file in files {
        let text = String::from_utf8_lossy(file);
        let mut text = text.trim_start_matches('\u{feff}').trim();
        if text.starts_with("<?xml")
            && let Some(end) = text.find("?>")
        {
            text = text[end + 2..].trim();
        }
        if let Some(start) = text.find("<assembly")
            && let Some(end) = text[start..].find('>')
        {
            let end = start + end + 1;
            opening.get_or_insert_with(|| text[start..end].to_owned());
            if let Some(close) = text.rfind("</assembly>")
                && close >= end
            {
                contents.push(text[end..close].trim().to_owned());
                continue;
            }
        }
        if !text.is_empty() {
            contents.push(text.to_owned());
        }
    }
    let opening = opening.unwrap_or_else(|| {
        "<assembly xmlns=\"urn:schemas-microsoft-com:asm.v1\" manifestVersion=\"1.0\">".to_owned()
    });
    format!("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n{opening}\n{}\n</assembly>\n", contents.into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n")).into_bytes()
}

#[cfg(test)]
#[path = "driver_tests.rs"]
mod tests;
