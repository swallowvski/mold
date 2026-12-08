//! Reading COFF inputs, archives, and their symbol metadata.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mold_common::fatal;
use mold_common::perf::Timers;

use crate::archive_selection::SelectionTrace;
use crate::cache::{
    ArchiveSymbols, CacheOutcome, CachedArchive, CachedFile, CachedMember, CachedObject,
    DaemonState, DefinedExternals, ObjectReferences, ParsedFileCache, RequestInputs, WeakExternals,
    cache_view,
};
use crate::coff::*;
use crate::directives::{DefaultLibraries, locate_in_paths};
use crate::file_io::{FileStamp, open_input_bytes};
use crate::hash::{FastMap, fast_hash_bytes};
use crate::import_tables::ImportOffer;
use crate::parallel::parallel_map;
use crate::resource::{self, ResourceEntry};
use crate::symbols::display;
use crate::{archive, import, reader, relocate};

/// One input object, with the name to quote in diagnostics.
pub(crate) struct Input<'a> {
    pub(crate) name: String,
    pub(crate) object: Arc<reader::Object<'a>>,
    pub(crate) cached: Option<Arc<CachedObject>>,
}

/// A `.lib` named on the command line. Its members are candidates: a member
/// joins the link only when it defines a name the link still needs, which is
/// what separates a library from a list of objects.
pub(crate) struct Library<'a> {
    pub(crate) name: String,
    pub(crate) members: Vec<Candidate<'a>>,
    /// Pre-hashed `(hash, symbol_name, member_index)` pairs in archive order.
    /// Deduplicated per-library when indexed into the sharded symbol
    /// table so `read_inputs` avoids allocating a hash map per `.lib`.
    pub(crate) symbols: Arc<ArchiveSymbols<'a>>,
    /// What an import library offers, keyed by the plain name: a program may
    /// ask for `Sleep` or `__imp_Sleep` and both name the same import. They
    /// are kept so that needing one says which DLL answers it.
    pub(crate) imports: Arc<FastMap<&'a [u8], ImportOffer<'a>>>,
    /// `/WHOLEARCHIVE:` chose this library: every member joins the image
    /// whether or not a name asks for it (`COFF-TEST whole-archive.sh`).
    pub(crate) whole: bool,
    pub(crate) cache_source: Option<(PathBuf, FileStamp)>,
    pub(crate) cached_archive: Option<Arc<CachedArchive>>,
}

/// One member of a library, with its object until the member is taken.
pub(crate) struct Candidate<'a> {
    pub(crate) name: &'a [u8],
    /// The member's bytes, kept so the object is read only when the link takes
    /// the member (段階4-TIMING: opening every member of every library cost more
    /// than the whole search that follows it).
    pub(crate) data: &'a [u8],
    pub(crate) external: Option<PathBuf>,
    pub(crate) object: Option<Arc<reader::Object<'a>>>,
    pub(crate) cached: Option<Arc<CachedObject>>,
    pub(crate) taken: bool,
}

fn thin_member_path(archive_path: &Path, member_name: &[u8]) -> PathBuf {
    let base_dir = archive_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let rel = String::from_utf8_lossy(member_name);
    let rel_path = Path::new(rel.as_ref());
    if rel_path.is_absolute() { rel_path.to_path_buf() } else { base_dir.join(rel_path) }
}
pub(crate) fn candidate_bytes<'a>(
    label: &str,
    data: &'a [u8],
    external: Option<&Path>,
) -> Result<&'a [u8], String> {
    if let Some(path) = external {
        open_input_bytes(path)
            .map_err(|err| format!("mold-link: cannot open {} for {label}: {err}", path.display()))
    } else {
        Ok(data)
    }
}

pub(crate) struct MemberJob<'a> {
    pub(crate) label: String,
    pub(crate) data: &'a [u8],
    pub(crate) external: Option<PathBuf>,
    pub(crate) embedded: Option<(Arc<CachedArchive>, usize)>,
}

pub(crate) enum MemberMetadata<'a> {
    Cached(&'a CachedObject),
    Parsed {
        drectves: Vec<&'a [u8]>,
        weaks: Vec<(&'a [u8], &'a [u8])>,
        weak_nolibs: Vec<&'a [u8]>,
        defs: Vec<(u64, &'a [u8])>,
        refs: Vec<(u64, &'a [u8], bool)>,
    },
}

impl<'a> MemberMetadata<'a> {
    pub(crate) fn parse(object: &reader::Object<'a>) -> Self {
        Self::Parsed {
            drectves: extract_drectves(object),
            weaks: object.weak_externals(),
            weak_nolibs: object.weak_nolib_externals(),
            defs: defines_of_object(object).map(|n| (fast_hash_bytes(n), n)).collect(),
            refs: references_of_object(object)
                .into_iter()
                .map(|(n, t)| (fast_hash_bytes(n), n, t))
                .collect(),
        }
    }

    pub(crate) fn directives(&self) -> (&[&'a [u8]], &WeakExternals<'a>) {
        match self {
            Self::Cached(object) => (&object.drectves, &object.weaks),
            Self::Parsed { drectves, weaks, .. } => (drectves, weaks),
        }
    }

    pub(crate) fn weak_nolibs(&self) -> &[&'a [u8]] {
        match self {
            Self::Cached(object) => &object.weak_nolibs,
            Self::Parsed { weak_nolibs, .. } => weak_nolibs,
        }
    }

    pub(crate) fn symbols(&self) -> (&DefinedExternals<'a>, &ObjectReferences<'a>) {
        match self {
            Self::Cached(object) => (&object.defined_exts, &object.refs),
            Self::Parsed { defs, refs, .. } => (defs, refs),
        }
    }
}

pub(crate) fn lookup_thin_member(
    cache: &ParsedFileCache,
    path: &Path,
    label: &str,
) -> Result<CacheOutcome, String> {
    CacheOutcome::lookup(
        cache,
        &normalize_input_key(path),
        path,
        |err| format!("mold-link: cannot open {} for {label}: {err}", path.display()),
        |backing| cache_object(label, backing),
    )
}

pub(crate) fn thin_member_interface(outcome: &CacheOutcome) -> Option<u64> {
    match outcome {
        CacheOutcome::Hit(_, CachedFile::Object(object))
        | CacheOutcome::Miss(_, _, _, CachedFile::Object(object)) => Some(object.interface_hash),
        _ => None,
    }
}

type PreparedMember<'a> = (Arc<reader::Object<'a>>, Option<Arc<CachedObject>>, MemberMetadata<'a>);

pub(crate) fn prepare_members<'a>(
    storage: Option<&'a RequestInputs>,
    daemon: Option<&mut DaemonState>,
    jobs: &[MemberJob<'a>],
) -> Vec<Result<PreparedMember<'a>, String>> {
    let parse = |job: &MemberJob<'a>| {
        let data = candidate_bytes(&job.label, job.data, job.external.as_deref())?;
        let object = reader::parse(&job.label, data).map_err(|err| err.to_string())?;
        let metadata = MemberMetadata::parse(&object);
        Ok((Arc::new(object), None, metadata))
    };
    let (Some(storage), Some(daemon)) = (storage, daemon) else {
        return parallel_map(jobs, parse);
    };
    enum Prepared<'a> {
        External(CacheOutcome),
        Embedded(Arc<CachedObject>),
        Uncached(PreparedMember<'a>),
    }
    let cache = &daemon.file_cache;
    let parsed = parallel_map(jobs, |job| {
        let Some(path) = &job.external else {
            if let Some((archive, index)) = &job.embedded {
                let object = reader::parse(&job.label, archive.members[*index].data)
                    .map_err(|err| err.to_string())?;
                return Ok(Prepared::Embedded(Arc::new(CachedObject::new(
                    Arc::new(object),
                    archive._backing.clone(),
                ))));
            }
            return parse(job).map(Prepared::Uncached);
        };
        lookup_thin_member(cache, path, &job.label).and_then(|outcome| match &outcome {
            CacheOutcome::Hit(_, CachedFile::Object(_))
            | CacheOutcome::Miss(_, _, _, CachedFile::Object(_)) => Ok(Prepared::External(outcome)),
            _ => Err(format!("{}: thin archive member is not a COFF object", job.label)),
        })
    });
    parsed
        .into_iter()
        .map(|result| match result? {
            Prepared::Uncached(member) => Ok(member),
            prepared => {
                let owner = match prepared {
                    Prepared::Embedded(owner) => owner,
                    Prepared::External(outcome) => {
                        let CachedFile::Object(owner) = daemon.record_file(outcome) else {
                            unreachable!()
                        };
                        owner
                    }
                    Prepared::Uncached(_) => unreachable!(),
                };
                let object = storage.hold_object(owner.clone());
                Ok((object.object.clone(), Some(owner), MemberMetadata::Cached(object)))
            }
        })
        .collect()
}

pub(crate) fn prepare_fallback<'a>(
    storage: Option<&'a RequestInputs>,
    object: Arc<reader::Object<'a>>,
    cached: Option<Arc<CachedObject>>,
) -> PreparedMember<'a> {
    let metadata = if let (Some(storage), Some(owner)) = (storage, &cached) {
        MemberMetadata::Cached(storage.hold_object(owner.clone()))
    } else {
        MemberMetadata::parse(&object)
    };
    (object, cached, metadata)
}

impl Library<'_> {
    pub(crate) fn unindexed_thin_members(&self) -> impl Iterator<Item = (&Path, u64)> {
        self.members.iter().filter_map(|member| {
            // Only fallback thin archives build an index from the current
            // member objects, including members that are never selected.
            Some((member.external.as_deref()?, member.cached.as_ref()?.interface_hash))
        })
    }
}

/// Opens every library the link has been asked for and not opened yet, and
/// notes the directives they carry.
#[allow(clippy::too_many_arguments)]
pub(crate) fn load_pending<'a>(
    storage: Option<&'a RequestInputs>,
    mut daemon: Option<&mut DaemonState>,
    defaults: &mut DefaultLibraries,
    inputs: &mut Vec<Input<'a>>,
    libraries: &mut Vec<Library<'a>>,
    timers: &Timers,
    mut trace: Option<&mut SelectionTrace>,
) {
    while !defaults.queue.is_empty() {
        let mut batch = Vec::new();
        for name in std::mem::take(&mut defaults.queue) {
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
            let key = normalize_input_key(&path);
            if let Some(trace) = &mut trace {
                trace.default_libraries.push((name, key.clone()));
            }
            if defaults.opened.insert(key) {
                batch.push(path);
            }
        }
        read_inputs(storage, daemon.as_deref_mut(), &batch, defaults, inputs, libraries, timers);
    }
}

/// Inputs classified by their contents.
enum LoadedInput<'a> {
    Object {
        input: Input<'a>,
        drectves: Vec<&'a [u8]>,
        weaks: Vec<(&'a [u8], &'a [u8])>,
    },
    Resources(Vec<ResourceEntry>),
    Library {
        library: Library<'a>,
        thin: bool,
        fallback_objects: Vec<(String, usize)>,
        directives: Vec<(&'a [u8], &'a [u8])>,
        trace_msg: Option<String>,
    },
}
pub(crate) fn extract_drectves<'a>(object: &reader::Object<'a>) -> Vec<&'a [u8]> {
    object.sections.iter().filter(|s| s.name.starts_with(b".drectve")).map(|s| s.contents).collect()
}

fn input_open_error(name: &str, searched: bool, libpath_count: usize, err: io::Error) -> String {
    if searched {
        format!(
            "mold-link: cannot open {name}: it is not in the current directory, nor in the {libpath_count} librar{} named by /LIBPATH: or LIB",
            if libpath_count == 1 { "y" } else { "ies" }
        )
    } else {
        format!("mold-link: cannot open {name}: {err}")
    }
}

fn load_one_input(
    resolved: &Path,
    searched: bool,
    name: String,
    libpath_count: usize,
    trace_members: bool,
) -> Result<LoadedInput<'static>, String> {
    let data = open_input_bytes(resolved)
        .map_err(|err| input_open_error(&name, searched, libpath_count, err))?;
    if resource::is_res_file(data) {
        return resource::parse_res(&name, data).map(LoadedInput::Resources);
    }
    if !archive::is_archive(data) {
        let object = reader::parse(&name, data).map_err(|err| err.to_string())?;
        let drectves = extract_drectves(&object);
        let weaks = object.weak_externals();
        let input = Input { name, object: Arc::new(object), cached: None };
        return Ok(LoadedInput::Object { input, drectves, weaks });
    }
    load_archive(resolved, name, data, trace_members, true)
}

fn load_archive<'a>(
    resolved: &Path,
    name: String,
    data: &'a [u8],
    trace_members: bool,
    load_thin_fallback: bool,
) -> Result<LoadedInput<'a>, String> {
    let parsed = match archive::Archive::parse(&name, data) {
        Ok(parsed) => parsed,
        Err(err) => return Err(err.to_string()),
    };
    let mut members = Vec::with_capacity(parsed.members.len());
    for member in parsed.objects() {
        members.push(Candidate {
            name: member.name,
            data: member.data,
            external: (parsed.thin && load_thin_fallback)
                .then(|| thin_member_path(resolved, member.name)),
            object: None,
            cached: None,
            taken: false,
        });
    }
    // The archive's own index says which member answers which name, so a
    // member is not read as an object until the link takes it (段階4-LAZYMEM).
    // A library written without a usable index still has to be scanned member
    // by member, which the fallback below does.
    let raw_syms = parsed.symbols();
    let mut symbols = Vec::with_capacity(raw_syms.len());
    for (symbol, position) in raw_syms {
        symbols.push((fast_hash_bytes(symbol), symbol, position));
    }
    let mut trace_msg = None;
    let mut fallback_objects = Vec::new();
    if symbols.is_empty() {
        if trace_members {
            let raw = parsed.index.map_or_else(
                || "none".to_owned(),
                |b| {
                    let count =
                        if b.len() >= 4 { u32::from_be_bytes([b[0], b[1], b[2], b[3]]) } else { 0 };
                    format!("length={} words={count}", b.len())
                },
            );
            trace_msg = Some(format!("({raw}); reading every member of {}", members.len()));
        }
        for (index, member) in members
            .iter_mut()
            .enumerate()
            .take(if !parsed.thin || load_thin_fallback { usize::MAX } else { 0 })
        {
            let label = format!("{}({})", name, display(&member.name));
            let object = match candidate_bytes(&label, member.data, member.external.as_deref())
                .and_then(|data| reader::parse(&label, data).map_err(|err| err.to_string()))
            {
                Ok(object) => object,
                Err(err) => return Err(err.to_string()),
            };
            for sym in &object.symbols {
                if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL && reader::is_defined(sym) {
                    symbols.push((fast_hash_bytes(sym.name), sym.name, index));
                }
            }
            for (weak, _) in object.weak_externals() {
                symbols.push((fast_hash_bytes(weak), weak, index));
            }
            fallback_objects.push((label, index));
            member.object = Some(Arc::new(object));
        }
    }

    // An import library's members name imported symbols but hold no
    // code to place. Their names and DLLs are recorded so the link can
    // answer a need with an entry in its import tables.
    let mut imports = FastMap::default();
    for member in parsed.members.iter().filter(|m| m.is_import) {
        if let Ok(entry) = import::parse("", member.data)
            && !entry.by_ordinal
            && !entry.name.is_empty()
        {
            imports.insert(
                entry.name,
                ImportOffer { dll: entry.dll, name: entry.name, hint: entry.hint },
            );
        }
    }

    // A member that is neither an object nor an import stub can be one of
    // the archive's directives: `/DEFAULTLIB:"libcmt.lib"` asks for a
    // library the command line never named.
    let mut directives = Vec::new();
    for member in parsed.members.iter().filter(|m| !m.is_object && !m.is_import) {
        if member.data.starts_with(b"/") {
            directives.push((member.name, member.data));
        }
    }

    let library = Library {
        name,
        members,
        symbols: Arc::new(symbols),
        imports: Arc::new(imports),
        whole: false,
        cache_source: None,
        cached_archive: None,
    };
    Ok(LoadedInput::Library { library, thin: parsed.thin, fallback_objects, directives, trace_msg })
}

fn note_cached_object(defaults: &mut DefaultLibraries, label: &str, object: &CachedObject) {
    for &data in &object.drectves {
        defaults.note_options(label, data);
    }
    for &(name, alternate) in object.weaks.as_ref() {
        defaults.alias(name, alternate);
    }
}

fn report_archive_fallback(name: &str, description: &str) {
    mold_common::notice!("mold-link: {name} has no usable symbol index {description}");
}

pub(crate) fn cache_object(name: &str, backing: Arc<[u8]>) -> Result<CachedFile, String> {
    // SAFETY: CachedObject retains the allocation and drops it last.
    let object =
        reader::parse(name, unsafe { cache_view(&backing) }).map_err(|err| err.to_string())?;
    Ok(CachedFile::Object(Arc::new(CachedObject::new(Arc::new(object), backing))))
}

fn cache_input(path: &Path, name: &str, backing: Arc<[u8]>) -> Result<CachedFile, String> {
    if resource::is_res_file(&backing) {
        return resource::parse_res(name, &backing)
            .map(|entries| CachedFile::Resources(Arc::new(entries)));
    }
    if !archive::is_archive(&backing) {
        return cache_object(name, backing);
    }
    // SAFETY: CachedArchive and each fallback CachedObject retain the
    // allocation and drop it last.
    let data = unsafe { cache_view(&backing) };
    let LoadedInput::Library { library, thin, directives, trace_msg, .. } =
        load_archive(path, name.to_owned(), data, true, false)?
    else {
        unreachable!();
    };
    let members = library
        .members
        .into_iter()
        .map(|member| CachedMember {
            name: member.name,
            data: member.data,
            fallback: member
                .object
                .map(|object| Arc::new(CachedObject::new(object, backing.clone()))),
        })
        .collect();
    Ok(CachedFile::Archive(Arc::new(CachedArchive {
        thin,
        members,
        symbols: library.symbols,
        imports: library.imports,
        directives,
        index_description: trace_msg,
        _backing: backing,
    })))
}

#[allow(clippy::too_many_arguments)]
fn instantiate_archive<'a>(
    storage: &'a RequestInputs,
    daemon: &mut DaemonState,
    defaults: &mut DefaultLibraries,
    path: &Path,
    name: String,
    owner: Arc<CachedArchive>,
    cache_source: (PathBuf, FileStamp),
    trace_members: bool,
) -> Library<'a> {
    let archive = storage.hold_archive(owner.clone());
    let mut members: Vec<_> = archive
        .members
        .iter()
        .map(|member| Candidate {
            name: member.name,
            data: member.data,
            external: archive.thin.then(|| thin_member_path(path, member.name)),
            object: member.fallback.as_ref().map(|o| o.object.clone()),
            cached: member.fallback.clone(),
            taken: false,
        })
        .collect();
    let mut symbols = archive.symbols.clone();
    if let Some(description) = &archive.index_description {
        if trace_members {
            report_archive_fallback(&name, description);
        }
        if archive.thin {
            // An unindexed thin archive depends on its member contents even
            // when the archive itself is unchanged, so rebuild its index.
            let jobs: Vec<_> = members
                .iter()
                .map(|member| MemberJob {
                    label: format!("{name}({})", display(&member.name)),
                    data: member.data,
                    external: member.external.clone(),
                    embedded: None,
                })
                .collect();
            let results = prepare_members(Some(storage), Some(daemon), &jobs);
            let mut fallback_symbols = Vec::new();
            for (index, ((member, job), result)) in
                members.iter_mut().zip(jobs).zip(results).enumerate()
            {
                let (object, cached, _) = result.unwrap_or_else(|err| fatal!("{err}"));
                let owner = cached.unwrap();
                for sym in &object.symbols {
                    if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                        && reader::is_defined(sym)
                    {
                        fallback_symbols.push((fast_hash_bytes(sym.name), sym.name, index));
                    }
                }
                for &(weak, _) in owner.weaks.as_ref() {
                    fallback_symbols.push((fast_hash_bytes(weak), weak, index));
                }
                note_cached_object(defaults, &job.label, &owner);
                member.object = Some(object);
                member.cached = Some(owner);
            }
            symbols = Arc::new(fallback_symbols);
        } else {
            for member in &members {
                if let Some(object) = &member.cached {
                    note_cached_object(
                        defaults,
                        &format!("{name}({})", display(&member.name)),
                        object,
                    );
                }
            }
        }
    }
    for (member, data) in &archive.directives {
        defaults.note_options(&format!("{name}({})", display(member)), data);
    }
    Library {
        name,
        members,
        symbols,
        imports: archive.imports.clone(),
        whole: false,
        cache_source: Some(cache_source),
        cached_archive: Some(owner),
    }
}

pub(crate) fn whole_archive_matches(library_name: &str, asked: &str) -> bool {
    if !asked.contains(['/', '\\']) {
        let file = library_name.rsplit(['/', '\\']).next().unwrap_or_default();
        return DefaultLibraries::lib_key(file) == DefaultLibraries::lib_key(asked);
    }
    let norm = |name: &str| {
        let path = Path::new(name);
        let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
        let cleaned = mold_common::path::path_clean(&abs.to_string_lossy());
        let cleaned = cleaned.replace('\\', "/");
        DefaultLibraries::lib_key(cleaned.trim_start_matches("./"))
    };
    norm(library_name) == norm(asked)
}

pub(crate) fn normalize_input_key(path: &Path) -> PathBuf {
    let abs = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let cleaned = mold_common::path::clean_path(&abs);
    #[cfg(windows)]
    let cleaned = PathBuf::from(cleaned.into_os_string().to_ascii_lowercase());
    cleaned
}

pub(crate) fn read_inputs<'a>(
    storage: Option<&'a RequestInputs>,
    daemon: Option<&mut DaemonState>,
    paths: &[PathBuf],
    defaults: &mut DefaultLibraries,
    inputs: &mut Vec<Input<'a>>,
    libraries: &mut Vec<Library<'a>>,
    timers: &Timers,
) {
    let trace_members = std::env::var_os("MOLD_TRACE_MEMBERS").is_some();
    if daemon.is_none() && paths.len() <= 1 {
        read_inputs_serial(paths, defaults, inputs, libraries, timers, trace_members);
        return;
    }
    let resolve_one = |path: &PathBuf, search_paths: &[PathBuf]| {
        let searched = path.components().count() == 1
            && path.extension().is_none_or(|ext| ext.eq_ignore_ascii_case("lib"));
        let found = match path.to_str() {
            Some(text) if searched => locate_in_paths(search_paths, text),
            _ => None,
        };
        let missing_searched = searched && found.is_none();
        let resolved = found.unwrap_or_else(|| path.clone());
        let name = resolved.display().to_string();
        let key = normalize_input_key(&resolved);
        (resolved, searched, name, key, missing_searched)
    };
    let mut resolved: Vec<_> = if paths.len() < 16 {
        paths.iter().map(|p| resolve_one(p, &defaults.paths)).collect()
    } else {
        parallel_map(paths, |p| resolve_one(p, &defaults.paths))
    };
    if defaults.pending_installed_dirs && resolved.iter().any(|r| r.4) {
        defaults.ensure_installed_dirs();
        for (path, entry) in paths.iter().zip(resolved.iter_mut()) {
            if entry.4
                && let Some(text) = path.to_str()
                && let Some(found) = locate_in_paths(&defaults.paths, text)
            {
                entry.2 = found.display().to_string();
                entry.3 = normalize_input_key(&found);
                entry.0 = found;
                entry.4 = false;
            }
        }
    }
    let mut unique = Vec::new();
    let use_cache = daemon.is_some();
    for (path, (resolved, searched, name, key, _)) in paths.iter().zip(resolved) {
        if path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("lib")) {
            defaults.mark_given(path);
        }
        let cache_key = use_cache.then(|| key.clone());
        if defaults.read_files.insert(key) {
            unique.push((resolved, searched, name, cache_key));
        }
    }
    if let (Some(storage), Some(daemon)) = (storage, daemon) {
        let cache = &daemon.file_cache;
        let loaded = {
            let _t = timers.start("read_parallel");
            parallel_map(&unique, |(resolved, searched, name, key)| {
                CacheOutcome::lookup(
                    cache,
                    key.as_deref().unwrap(),
                    resolved,
                    |err| input_open_error(name, *searched, defaults.paths.len(), err),
                    |backing| cache_input(resolved, name, backing),
                )
            })
        };
        for ((resolved, _, name, key), result) in unique.into_iter().zip(loaded) {
            let file = daemon.record_file(result.unwrap_or_else(|err| fatal!("{err}")));
            match file {
                CachedFile::Object(object) => {
                    let cached = storage.hold_object(object.clone());
                    note_cached_object(defaults, &name, cached);
                    inputs.push(Input {
                        name,
                        object: cached.object.clone(),
                        cached: Some(object),
                    });
                }
                CachedFile::Archive(archive) => {
                    let key = key.unwrap();
                    let stamp = daemon.file_cache[&key].stamp;
                    libraries.push(instantiate_archive(
                        storage,
                        daemon,
                        defaults,
                        &resolved,
                        name,
                        archive,
                        (key, stamp),
                        trace_members,
                    ));
                }
                CachedFile::Resources(entries) => {
                    defaults.resources.extend(entries.iter().map(|res| ResourceEntry {
                        res_type: res.res_type.clone(),
                        name: res.name.clone(),
                        language: res.language,
                        data: res.data.clone(),
                    }));
                }
            }
        }
        return;
    }
    let loaded = {
        let _t = timers.start("read_parallel");
        parallel_map(&unique, |(resolved, searched, name, _)| {
            load_one_input(resolved, *searched, name.clone(), defaults.paths.len(), trace_members)
        })
    };
    for result in loaded {
        match result {
            Err(err) => fatal!("{err}"),
            Ok(LoadedInput::Resources(entries)) => defaults.resources.extend(entries),
            Ok(LoadedInput::Object { input, drectves, weaks }) => {
                for data in drectves {
                    defaults.note_options(&input.name, data);
                }
                for (name, alternate) in weaks {
                    defaults.alias(name, alternate);
                }
                inputs.push(input);
            }
            Ok(LoadedInput::Library {
                library, fallback_objects, directives, trace_msg, ..
            }) => {
                if let Some(msg) = trace_msg {
                    report_archive_fallback(&library.name, &msg);
                }
                for (label, index) in fallback_objects {
                    let object = library.members[index].object.as_ref().unwrap();
                    note_drectve(defaults, &label, object);
                    note_weak_externals(defaults, object);
                }
                for (member, data) in directives {
                    defaults.note_options(&format!("{}({})", library.name, display(&member)), data);
                }
                libraries.push(library);
            }
        }
    }
}

fn read_inputs_serial<'a>(
    paths: &[PathBuf],
    defaults: &mut DefaultLibraries,
    inputs: &mut Vec<Input<'a>>,
    libraries: &mut Vec<Library<'a>>,
    timers: &Timers,
    trace_members: bool,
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
        let key = normalize_input_key(&resolved);
        if !defaults.read_files.insert(key) {
            continue;
        }
        let mut t_file = timers.start("arch_open");
        let data = match open_input_bytes(&resolved) {
            Ok(data) => data,
            Err(err) => {
                if searched {
                    fatal!(
                        "mold-link: cannot open {name}: it is not in the current directory, nor in the {} librar{} named by /LIBPATH: or LIB",
                        defaults.paths.len(),
                        if defaults.paths.len() == 1 { "y" } else { "ies" }
                    );
                }
                // `tests/elf/io-error.sh`: an I/O error is reported with the
                // reason the operating system gave for it -- the io::Error's
                // own display, `(os error N)` included, right behind the
                // path, the same way the map side already spells it. The
                // message text speaks the user's language; the number does
                // not need translating.
                fatal!("mold-link: cannot open {name}: {err}");
            }
        };
        t_file.stop();
        if resource::is_res_file(data) {
            let entries = resource::parse_res(&name, data).unwrap_or_else(|err| fatal!("{err}"));
            defaults.resources.extend(entries);
            continue;
        }
        if !archive::is_archive(data) {
            match reader::parse(&name, data) {
                Ok(object) => {
                    note_drectve(defaults, &name, &object);
                    note_weak_externals(defaults, &object);
                    inputs.push(Input { name, object: Arc::new(object), cached: None });
                }
                Err(err) => fatal!("{err}"),
            }
            continue;
        }

        let mut t_arch = timers.start("arch_parse");
        let parsed = match archive::Archive::parse(&name, data) {
            Ok(parsed) => parsed,
            Err(err) => fatal!("{err}"),
        };
        t_arch.stop();
        let mut members = Vec::new();
        let mut t_members = timers.start("arch_members");
        for member in parsed.objects() {
            members.push(Candidate {
                name: member.name,
                data: member.data,
                external: parsed.thin.then(|| thin_member_path(&resolved, member.name)),
                object: None,
                cached: None,
                taken: false,
            });
        }
        t_members.stop();
        // The archive's own index says which member answers which name, so a
        // member is not read as an object until the link takes it (段階4-LAZYMEM).
        // A library written without a usable index still has to be scanned member
        // by member, which the fallback below does.
        let mut t_index = timers.start("arch_index");
        let raw_syms = parsed.symbols();
        let mut symbols = Vec::with_capacity(raw_syms.len());
        for (symbol, position) in raw_syms {
            symbols.push((fast_hash_bytes(symbol), symbol, position));
        }
        t_index.stop();
        if symbols.is_empty() {
            if trace_members {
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
                mold_common::notice!(
                    "mold-link: {} has no usable symbol index ({}); reading every member of {}",
                    name,
                    raw,
                    heads.len(),
                );
            }
            let mut t_fallback = timers.start("arch_fallback");
            for (index, member) in members.iter_mut().enumerate() {
                let label = format!("{}({})", name, display(&member.name));
                let object = match candidate_bytes(&label, member.data, member.external.as_deref())
                    .and_then(|data| reader::parse(&label, data).map_err(|err| err.to_string()))
                {
                    Ok(object) => object,
                    Err(err) => fatal!("{err}"),
                };
                for sym in &object.symbols {
                    if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                        && reader::is_defined(sym)
                    {
                        symbols.push((fast_hash_bytes(sym.name), sym.name, index));
                    }
                }
                note_drectve(defaults, &label, &object);
                note_weak_externals(defaults, &object);
                for (weak, _) in object.weak_externals() {
                    symbols.push((fast_hash_bytes(weak), weak, index));
                }
                member.object = Some(Arc::new(object));
            }
            t_fallback.stop();
        }

        let mut t_imports = timers.start("arch_imports");
        // An import library's members name imported symbols but hold no
        // code to place. Their names and DLLs are recorded so the link can
        // answer a need with an entry in its import tables.
        let mut imports = FastMap::default();
        for member in parsed.members.iter().filter(|m| m.is_import) {
            if let Ok(entry) = import::parse("", member.data)
                && !entry.by_ordinal
                && !entry.name.is_empty()
            {
                imports.insert(
                    entry.name,
                    ImportOffer { dll: entry.dll, name: entry.name, hint: entry.hint },
                );
            }
        }

        t_imports.stop();
        // A member that is neither an object nor an import stub can be one of
        // the archive's directives: `/DEFAULTLIB:"libcmt.lib"` asks for a
        // library the command line never named.
        for member in parsed.members.iter().filter(|m| !m.is_object && !m.is_import) {
            if member.data.starts_with(b"/") {
                let label = format!("{}({})", name, display(&member.name));
                defaults.note_options(&label, member.data);
            }
        }

        libraries.push(Library {
            name,
            members,
            symbols: Arc::new(symbols),
            imports: Arc::new(imports),
            whole: false,
            cache_source: None,
            cached_archive: None,
        });
    }
}

/// The weak externals of an object: names it asks for that mean another name
/// when nothing else answers them. They go through the same promises
/// `/ALTERNATENAME:` makes, so a fallback is looked for in the same place as
/// a directive's, and is only used where nothing else defines the name.
fn note_weak_externals<'a>(defaults: &mut DefaultLibraries, object: &reader::Object<'a>) {
    for (name, alternate) in object.weak_externals() {
        defaults.alias(name, alternate);
    }
}

/// The libraries an object asks for in its `.drectve` section. The name is
/// matched by prefix because an assembler may split the section into
/// `.drectve$...` pieces, which a linker merges before reading.
fn note_drectve<'a>(defaults: &mut DefaultLibraries, label: &str, object: &reader::Object<'a>) {
    for section in &object.sections {
        if section.name.starts_with(b".drectve") {
            defaults.note_options(label, section.contents);
        }
    }
}

/// The names an input answers.
pub(crate) fn defines_of<'i, 'a>(input: &'i Input<'a>) -> impl Iterator<Item = &'a [u8]> + 'i {
    defines_of_object(&input.object)
}

pub(crate) fn defines_of_object<'i, 'a>(
    object: &'i reader::Object<'a>,
) -> impl Iterator<Item = &'a [u8]> + 'i {
    object
        .symbols
        .iter()
        .filter(|s| {
            // A common is a definition: asking an archive for the name takes
            // a second definition of it, which is what pulled
            // `libcmt.lib(tlsdyn.obj)`, a member `lld-link` never reads.
            s.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL
                && (reader::is_defined(s) || reader::is_common(s))
        })
        .map(|s| s.name)
}

/// The names an input refers to without defining them, each with whether the
/// reference can be answered by a jump through the import address table. Such
/// a reference to an imported function is answered by a thunk; a reference
/// that needs the address itself is answered by the slot in the table, and
/// the difference decides whether a thunk is written.
pub(crate) fn references_of<'a>(input: &Input<'a>) -> Vec<(&'a [u8], bool)> {
    references_of_object(&input.object)
}

pub(crate) fn references_of_object<'a>(object: &reader::Object<'a>) -> Vec<(&'a [u8], bool)> {
    const REFERENCED: u8 = 1;
    const THUNKABLE: u8 = 2;
    const DEFINED: u8 = 4;

    let mut flags = vec![0u8; object.symbols.len()];
    for (pos, sym) in object.symbols.iter().enumerate() {
        if reader::is_defined(sym) {
            flags[pos] = DEFINED;
        } else if sym.record.storage_class == IMAGE_SYM_CLASS_EXTERNAL && !reader::is_common(sym) {
            flags[pos] = REFERENCED;
        }
    }
    for section in &object.sections {
        if section.name.starts_with(b".debug$") {
            continue;
        }
        for reloc in section.relocations {
            let pos = object
                .sym_index_to_pos
                .get(reloc.symbol_table_index.get() as usize)
                .copied()
                .unwrap_or(u32::MAX);
            if pos != u32::MAX {
                let f = &mut flags[pos as usize];
                if *f & DEFINED == 0 {
                    *f |= REFERENCED
                        | if relocate::is_thunkable(reloc.symbol_type.get()) {
                            THUNKABLE
                        } else {
                            0
                        };
                }
            }
        }
    }
    flags
        .iter()
        .zip(&object.symbols)
        .filter(|(f, _)| *f & REFERENCED != 0)
        .map(|(f, sym)| (sym.name, f & THUNKABLE != 0))
        .collect()
}
