//! Archive member selection and reuse of prior selections.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use mold_common::fatal;
use mold_common::perf::Timers;

use crate::cache::{CachedFile, CachedObject, DaemonState, RequestInputs, TargetKey};
use crate::cmdline::Args;
use crate::directives::DefaultLibraries;
use crate::file_io::FileStamp;
use crate::hash::{
    FastMap, FastSet, IdentityBuildHasher, IdentityMap, PreHashed, SHARDS, fast_hash_bytes,
    shard_of,
};
use crate::import_tables::{Imported, import_name, is_delay_loaded};
use crate::input_files::{
    Input, Library, MemberJob, MemberMetadata, candidate_bytes, defines_of, load_pending,
    lookup_thin_member, normalize_input_key, prepare_fallback, prepare_members, references_of,
    thin_member_interface,
};
use crate::parallel::{
    global_pool, parallel_bucket_shards, parallel_for_range, parallel_map, parallel_sort_by,
};
use crate::reader;
use crate::symbols::display;

#[derive(Default)]
pub(crate) struct SelectionTrace {
    thin_inputs: FastMap<usize, PathBuf>,
    pub(crate) default_libraries: Vec<(String, PathBuf)>,
}

#[derive(PartialEq, Eq)]
struct SelectionKey {
    entry: String,
    inputs: Vec<(String, u64)>,
    libraries: Vec<(String, PathBuf, FileStamp, bool, Vec<u64>)>,
    defaults: u64,
}

impl SelectionKey {
    fn new(
        entry: &str,
        inputs: &[Input<'_>],
        libraries: &[Library<'_>],
        defaults: &DefaultLibraries,
    ) -> Option<Self> {
        Some(Self {
            entry: entry.to_owned(),
            inputs: inputs
                .iter()
                .map(|input| Some((input.name.clone(), input.cached.as_ref()?.interface_hash)))
                .collect::<Option<_>>()?,
            libraries: libraries
                .iter()
                .map(|library| {
                    let (key, stamp) = library.cache_source.as_ref()?;
                    let thin = library.unindexed_thin_members().map(|(_, hash)| hash).collect();
                    Some((library.name.clone(), key.clone(), *stamp, library.whole, thin))
                })
                .collect::<Option<_>>()?,
            defaults: defaults.selection_fingerprint(),
        })
    }
}

struct SelectedInput {
    name: String,
    source: SelectedInputSource,
}

enum SelectedInputSource {
    Owned(Arc<CachedObject>),
    Thin { path: PathBuf, interface_hash: u64 },
}

pub(crate) struct CachedSelection {
    key: SelectionKey,
    defaults: DefaultLibraries,
    imports: Vec<Imported>,
    inputs: Vec<SelectedInput>,
    default_files: Vec<(String, PathBuf, FileStamp)>,
    default_thin_members: Vec<(PathBuf, u64)>,
    notices: Vec<String>,
}

impl CachedSelection {
    fn restore<'a>(
        &self,
        storage: &'a RequestInputs,
        daemon: &mut DaemonState,
        inputs: &mut Vec<Input<'a>>,
        defaults: &mut DefaultLibraries,
    ) -> Option<Vec<Imported>> {
        for (name, key, stamp) in &self.default_files {
            let path = defaults.locate(name)?;
            if normalize_input_key(&path) != *key || FileStamp::read(&path).ok() != Some(*stamp) {
                return None;
            }
        }
        let cache = &daemon.file_cache;
        for (path, expected) in &self.default_thin_members {
            let lookup = lookup_thin_member(cache, path, path.to_str().unwrap_or("")).ok()?;
            if thin_member_interface(&lookup) != Some(*expected) {
                return None;
            }
        }
        let refreshed = parallel_map(&self.inputs, |input| match &input.source {
            SelectedInputSource::Owned(_) => Some(None),
            SelectedInputSource::Thin { path, interface_hash } => {
                let outcome = lookup_thin_member(cache, path, &input.name).ok()?;
                (thin_member_interface(&outcome) == Some(*interface_hash)).then_some(Some(outcome))
            }
        })
        .into_iter()
        .collect::<Option<Vec<_>>>()?;
        for (input, outcome) in self.inputs.iter().zip(refreshed) {
            let owner = match (&input.source, outcome) {
                (SelectedInputSource::Owned(owner), _) => owner.clone(),
                (_, Some(outcome)) => {
                    let CachedFile::Object(owner) = daemon.record_file(outcome) else {
                        unreachable!()
                    };
                    owner
                }
                _ => unreachable!(),
            };
            let object = storage.hold_object(owner.clone()).object.clone();
            inputs.push(Input { name: input.name.clone(), object, cached: Some(owner) });
        }
        *defaults = self.defaults.selection_snapshot();
        for message in &self.notices {
            mold_common::notice!("{message}");
        }
        daemon.stats.selection_skips += 1;
        Some(self.imports.clone())
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn select_cached_members<'a>(
    storage: &'a RequestInputs,
    daemon: &mut DaemonState,
    target: &TargetKey,
    args: &Args,
    inputs: &mut Vec<Input<'a>>,
    libraries: &mut Vec<Library<'a>>,
    defaults: &mut DefaultLibraries,
    entry: &str,
    timers: &Timers,
) -> (Vec<Imported>, bool) {
    let initial = SelectionKey::new(entry, inputs, libraries, defaults);
    if let Some(cached) = daemon.target_cache[target].selection.clone()
        && initial.as_ref() == Some(&cached.key)
        && let Some(imports) = cached.restore(storage, daemon, inputs, defaults)
    {
        return (imports, true);
    }
    let target_cache = daemon.target_cache.get_mut(target).unwrap();
    let stale = (target_cache.selection.take(), target_cache.pe.take());
    if stale.0.is_some() || stale.1.is_some() {
        daemon.defer_drop(stale);
    }
    let first_input = inputs.len();
    let first_library = libraries.len();
    let mut trace = initial.as_ref().map(|_| SelectionTrace::default());
    defaults.selection_notices = initial.as_ref().map(|_| Vec::new());
    let imports = select_members(
        Some(storage),
        Some(daemon),
        inputs,
        libraries,
        defaults,
        entry,
        &args.delay_loads,
        args.guard == Some(true),
        timers,
        trace.as_mut(),
    );
    let notices = defaults.selection_notices.take();
    if let (Some(key), Some(mut trace), Some(notices)) = (initial, trace, notices) {
        let selected = inputs[first_input..]
            .iter()
            .enumerate()
            .map(|(i, input)| {
                let owner = input.cached.as_ref()?;
                let source = match trace.thin_inputs.remove(&(first_input + i)) {
                    Some(path) => {
                        SelectedInputSource::Thin { path, interface_hash: owner.interface_hash }
                    }
                    None => SelectedInputSource::Owned(owner.clone()),
                };
                Some(SelectedInput { name: input.name.clone(), source })
            })
            .collect::<Option<Vec<_>>>();
        let default_files = trace
            .default_libraries
            .into_iter()
            .map(|(name, key)| {
                let stamp = daemon.file_cache.get(&key)?.stamp;
                Some((name, key, stamp))
            })
            .collect::<Option<Vec<_>>>();
        if let (Some(inputs), Some(default_files)) = (selected, default_files) {
            let default_thin_members = libraries[first_library..]
                .iter()
                .flat_map(Library::unindexed_thin_members)
                .map(|(path, hash)| (path.to_path_buf(), hash))
                .collect();
            daemon.target_cache.get_mut(target).unwrap().selection =
                Some(Arc::new(CachedSelection {
                    key,
                    defaults: defaults.selection_snapshot(),
                    imports: imports.clone(),
                    inputs,
                    default_files,
                    default_thin_members,
                    notices,
                }));
        }
    }
    (imports, false)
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
#[allow(clippy::too_many_arguments)]
pub(crate) fn select_members<'a>(
    storage: Option<&'a RequestInputs>,
    mut daemon: Option<&mut DaemonState>,
    inputs: &mut Vec<Input<'a>>,
    libraries: &mut Vec<Library<'a>>,
    defaults: &mut DefaultLibraries,
    entry: &str,
    delay_loads: &[String],
    guard_cf: bool,
    timers: &Timers,
    mut trace: Option<&mut SelectionTrace>,
) -> Vec<Imported> {
    // Keyed by the DLL's name folded to lower case, which is how the loader
    // matches it, then by the imported name: two objects importing the same
    // name from the same DLL share one entry, and the tables come out in the
    // same order every run. The value is how the DLL is spelled, the hint the
    // library gave, and whether a thunk is needed.
    type Taken = (Vec<u8>, u16, bool);
    let mut taken: BTreeMap<(Vec<u8>, Vec<u8>), Taken> = BTreeMap::default();
    let trace_members = std::env::var_os("MOLD_TRACE_MEMBERS").is_some();
    let mut delay_helper_requested = false;
    let mut taken_plain: FastSet<Vec<u8>> = FastSet::default();
    // Single-owner names need no separate heap allocation.
    enum SymOffer {
        One([(usize, usize); 1]),
        Many(Vec<(usize, usize)>),
    }
    impl SymOffer {
        fn push_unique_lib(&mut self, li: usize, member: usize) {
            match self {
                Self::One([first]) => {
                    if first.0 != li {
                        *self = Self::Many(vec![*first, (li, member)]);
                    }
                }
                Self::Many(list) => {
                    if list.last().is_none_or(|&(last_li, _)| last_li != li) {
                        list.push((li, member));
                    }
                }
            }
        }
        fn last_li(&self) -> usize {
            self.as_slice().last().unwrap().0
        }

        fn as_slice(&self) -> &[(usize, usize)] {
            match self {
                Self::One(one) => one,
                Self::Many(list) => list,
            }
        }
    }
    type ShardSet<'a> = IdentityMap<PreHashed<'a>, ()>;
    type SymShard<'a> = IdentityMap<PreHashed<'a>, SymOffer>;
    #[inline]
    fn shard_contains_hashed(shards: &[ShardSet], key: PreHashed<'_>) -> bool {
        shards[shard_of(key.0)].contains_key(&key)
    }

    #[inline]
    fn shard_contains(shards: &[ShardSet], name: &[u8]) -> bool {
        shard_contains_hashed(shards, PreHashed::new(name))
    }
    #[inline]
    fn shard_insert<'a>(shards: &mut [ShardSet<'a>], name: &'a [u8]) {
        let h = fast_hash_bytes(name);
        shards[shard_of(h)].insert(PreHashed(h, name), ());
    }
    #[inline]
    fn shard_remove<'a>(shards: &mut [ShardSet<'a>], name: &'a [u8]) -> bool {
        let key = PreHashed::new(name);
        shards[shard_of(key.0)].remove(&key).is_some()
    }
    #[inline]
    fn sym_get_hashed<'s>(shards: &'s [SymShard], key: PreHashed<'s>) -> Option<&'s SymOffer> {
        shards[shard_of(key.0)].get(&key)
    }

    // Definitions remove earlier requests, and references skip names already
    // defined, so each chunk can carry both kinds of entries in input order.
    fn merge_frontier<'a: 'm, 'm>(
        len: usize,
        metadata: impl Fn(usize) -> (&'m [(u64, &'a [u8])], &'m [(u64, &'a [u8], bool)]) + Sync,
        defined: &mut [ShardSet<'a>],
        relative: &mut [ShardSet<'a>],
        wanted: &mut [ShardSet<'a>],
    ) {
        let chunks = parallel_bucket_shards::<Vec<_>>(len, |lo, hi, buckets| {
            for i in lo..hi {
                let (defs, refs) = metadata(i);
                for &(h, name) in defs {
                    buckets[shard_of(h)].push((PreHashed(h, name), None));
                }
                for &(h, name, thunkable) in refs {
                    buckets[shard_of(h)].push((PreHashed(h, name), Some(thunkable)));
                }
            }
        });
        let def_ptr = defined.as_mut_ptr() as usize;
        let rel_ptr = relative.as_mut_ptr() as usize;
        let want_ptr = wanted.as_mut_ptr() as usize;
        let total_entries: usize = chunks.iter().flat_map(|c| c.iter()).map(Vec::len).sum();
        let merge_shard = |s: usize| {
            // SAFETY: Each worker owns its shard in all three tables.
            let (def_s, rel_s, want_s) = unsafe {
                (
                    &mut *(def_ptr as *mut ShardSet).add(s),
                    &mut *(rel_ptr as *mut ShardSet).add(s),
                    &mut *(want_ptr as *mut ShardSet).add(s),
                )
            };
            for chunk in &chunks {
                for &(key, thunkable) in &chunk[s] {
                    if let Some(thunkable) = thunkable {
                        if thunkable {
                            rel_s.insert(key, ());
                        }
                        if !def_s.contains_key(&key) {
                            want_s.insert(key, ());
                        }
                    } else {
                        def_s.insert(key, ());
                        want_s.remove(&key);
                    }
                }
            }
        };
        if total_entries < 1024 {
            for s in 0..SHARDS {
                merge_shard(s);
            }
        } else {
            parallel_for_range(SHARDS, 4, |lo, hi| {
                for s in lo..hi {
                    merge_shard(s);
                }
            });
        }
    }

    let mut indexed_libs = 0usize;
    let mut sym_index_shards: Vec<SymShard> = (0..SHARDS).map(|_| IdentityMap::default()).collect();
    // The first library offering a plain name owns both import spellings.
    let mut imp_index: FastMap<&'a [u8], usize> = FastMap::default();

    // Build `defined`, `relative` (only thunkable names), and initial
    // `wanted` directly in parallel hash shards via 1x pre-bucketing.
    type InitialSymbols<'a> = ([Vec<PreHashed<'a>>; SHARDS], [Vec<(PreHashed<'a>, bool)>; SHARDS]);
    let init_chunks: Vec<InitialSymbols<'a>> = {
        let n = inputs.len();
        let num_chunks =
            if n < 64 { 1 } else { (global_pool().num_workers + 1).min(SHARDS).min(n) };
        let chunk_ids: Vec<usize> = (0..num_chunks).collect();
        parallel_map(&chunk_ids, |&c| {
            let lo = c * n / num_chunks;
            let hi = (c + 1) * n / num_chunks;
            let mut def_b: [Vec<PreHashed<'a>>; SHARDS] = std::array::from_fn(|_| Vec::new());
            let mut ref_b: [Vec<(PreHashed<'a>, bool)>; SHARDS] =
                std::array::from_fn(|_| Vec::new());
            for input in &inputs[lo..hi] {
                if let Some(cached) = &input.cached {
                    for &(h, name) in cached.defined_exts.as_ref() {
                        def_b[shard_of(h)].push(PreHashed(h, name));
                    }
                    for &(h, name, thunkable) in cached.refs.as_ref() {
                        ref_b[shard_of(h)].push((PreHashed(h, name), thunkable));
                    }
                } else {
                    for name in defines_of(input) {
                        let h = fast_hash_bytes(name);
                        def_b[shard_of(h)].push(PreHashed(h, name));
                    }
                    for (name, thunkable) in references_of(input) {
                        let h = fast_hash_bytes(name);
                        ref_b[shard_of(h)].push((PreHashed(h, name), thunkable));
                    }
                }
            }
            (def_b, ref_b)
        })
    };
    let shard_ids: [usize; SHARDS] = std::array::from_fn(|i| i);
    let total_init: usize = init_chunks
        .iter()
        .flat_map(|(d, r)| d.iter().map(Vec::len).chain(r.iter().map(Vec::len)))
        .sum();
    let build_init_shard = |s: usize| {
        let def_est: usize = init_chunks.iter().map(|(d, _)| d[s].len()).sum();
        let mut def_s: ShardSet =
            IdentityMap::with_capacity_and_hasher(def_est, IdentityBuildHasher::default());
        for (def_b, _) in &init_chunks {
            for &key in &def_b[s] {
                def_s.insert(key, ());
            }
        }
        let mut rel_s: ShardSet = IdentityMap::default();
        let mut want_s: ShardSet = IdentityMap::default();
        for (_, ref_b) in &init_chunks {
            for &(key, thunkable) in &ref_b[s] {
                if thunkable {
                    rel_s.insert(key, ());
                }
                if !def_s.contains_key(&key) {
                    want_s.insert(key, ());
                }
            }
        }
        (def_s, rel_s, want_s)
    };
    let init_shards: Vec<_> = if total_init < 2048 {
        (0..SHARDS).map(build_init_shard).collect()
    } else {
        parallel_map(&shard_ids, |&s| build_init_shard(s))
    };
    drop(init_chunks);
    let mut defined_shards: Vec<ShardSet> = Vec::with_capacity(SHARDS);
    let mut relative_shards: Vec<ShardSet> = Vec::with_capacity(SHARDS);
    let mut wanted_shards: Vec<ShardSet> = Vec::with_capacity(SHARDS);
    let mut unmatched_shards: Vec<ShardSet> = (0..SHARDS).map(|_| IdentityMap::default()).collect();
    for (def_s, rel_s, want_s) in init_shards {
        defined_shards.push(def_s);
        relative_shards.push(rel_s);
        wanted_shards.push(want_s);
    }
    // Weak externals carrying SEARCH_NOLIBRARY or SEARCH_ALIAS suppress
    // archive/import lookup for their own name without entering
    // `defined_shards`, so aliases and DLL import thunk upgrades still see
    // them as non-concrete definitions.
    let mut weak_suppressed: FastSet<&'a [u8]> = FastSet::default();
    for input in inputs.iter() {
        if let Some(cached) = &input.cached {
            weak_suppressed.extend(cached.weak_nolibs.iter().copied());
        } else {
            weak_suppressed.extend(input.object.weak_nolib_externals());
        }
    }

    // Parse all `/WHOLEARCHIVE:` members concurrently in deterministic order.

    let mut whole_jobs = Vec::new();
    let mut whole_members = Vec::new();
    for library in libraries.iter_mut().filter(|library| library.whole) {
        for (index, member) in library.members.iter_mut().enumerate().filter(|(_, m)| !m.taken) {
            member.taken = true;
            let label = format!("{}({})", library.name, display(&member.name));
            if let (Some(trace), Some(path)) = (&mut trace, &member.external) {
                trace.thin_inputs.insert(inputs.len() + whole_members.len(), path.clone());
            }
            let parsed = member.object.take().map(|object| (object, member.cached.clone()));
            let label = if parsed.is_none() {
                whole_jobs.push(MemberJob {
                    label,
                    data: member.data,
                    external: member.external.clone(),
                    embedded: library.cached_archive.clone().map(|archive| (archive, index)),
                });
                None
            } else {
                Some(label)
            };
            whole_members.push((label, parsed));
        }
    }
    if !whole_members.is_empty() {
        let results = prepare_members(storage, daemon.as_deref_mut(), &whole_jobs);
        let mut parsed = whole_jobs.into_iter().zip(results);
        let mut whole_meta = Vec::with_capacity(whole_members.len());
        for (label, pre_obj) in whole_members {
            let (label, (object, cached, meta)) = match pre_obj {
                Some((object, cached)) => {
                    (label.unwrap(), prepare_fallback(storage, object, cached))
                }
                None => {
                    let (job, result) = parsed.next().unwrap();
                    (job.label, result.unwrap_or_else(|err| fatal!("{err}")))
                }
            };
            let (drectves, weaks) = meta.directives();
            for &data in drectves {
                defaults.note_options(&label, data);
            }
            for &(name, alternate) in weaks {
                defaults.alias(name, alternate);
            }
            weak_suppressed.extend(meta.weak_nolibs().iter().copied());
            inputs.push(Input { name: label, object, cached });
            whole_meta.push(meta);
        }
        merge_frontier(
            whole_meta.len(),
            |i| whole_meta[i].symbols(),
            &mut defined_shards,
            &mut relative_shards,
            &mut wanted_shards,
        );
    }

    let mut prev_alias_count = defaults.aliases.len();

    loop {
        // A library the inputs asked for is opened before anything is looked
        // for in it, and opening one can ask for another: the queue is
        // drained here, at the top of a pass, so the names it brings are part
        // of this pass' question rather than a later one's.
        {
            let _t_open = timers.start("open");
            load_pending(
                storage,
                daemon.as_deref_mut(),
                defaults,
                inputs,
                libraries,
                timers,
                trace.as_deref_mut(),
            );
        }

        let prev_indexed_libs = indexed_libs;
        let libs_grew = libraries.len() > prev_indexed_libs;
        let mut new_imp_names: FastSet<&[u8]> = FastSet::default();
        if libs_grew {
            let _t_idx = timers.start("index");
            let new_slice = &libraries[prev_indexed_libs..];
            let total_new_syms: usize = new_slice.iter().map(|l| l.symbols.len()).sum();
            if total_new_syms < 2048 {
                for (offset, library) in new_slice.iter().enumerate() {
                    let li = prev_indexed_libs + offset;
                    for &(h, sym, member) in library.symbols.iter() {
                        sym_index_shards[shard_of(h)]
                            .entry(PreHashed(h, sym))
                            .and_modify(|slot| slot.push_unique_lib(li, member))
                            .or_insert(SymOffer::One([(li, member)]));
                    }
                }
            } else {
                let chunks =
                    parallel_bucket_shards::<Vec<_>>(new_slice.len(), |lo, hi, buckets| {
                        for (offset, library) in new_slice[lo..hi].iter().enumerate() {
                            let li = prev_indexed_libs + lo + offset;
                            for &(h, sym, member) in library.symbols.iter() {
                                buckets[shard_of(h)].push((li, PreHashed(h, sym), member));
                            }
                        }
                    });
                let sym_ptr = sym_index_shards.as_mut_ptr() as usize;
                parallel_for_range(SHARDS, 4, |s_lo, s_hi| {
                    for s in s_lo..s_hi {
                        // SAFETY: Each shard index is unique across workers.
                        let sym_s = unsafe { &mut *(sym_ptr as *mut SymShard).add(s) };
                        for chunk in &chunks {
                            for &(li, key, member) in &chunk[s] {
                                sym_s
                                    .entry(key)
                                    .and_modify(|slot| slot.push_unique_lib(li, member))
                                    .or_insert(SymOffer::One([(li, member)]));
                            }
                        }
                    }
                });
            }
            imp_index.reserve(new_slice.iter().map(|l| l.imports.len()).sum());
            for (offset, library) in new_slice.iter().enumerate() {
                for &name in library.imports.keys() {
                    if prev_indexed_libs > 0 {
                        new_imp_names.insert(name);
                    }
                    imp_index.entry(name).or_insert(prev_indexed_libs + offset);
                }
            }
            indexed_libs = libraries.len();
        }
        let aliases_grew = defaults.aliases.len() != prev_alias_count;
        prev_alias_count = defaults.aliases.len();

        let mut t_collect = timers.start("collect");
        let want_work: usize = wanted_shards.iter().map(IdentityMap::len).sum();
        let unm_work: usize = if libs_grew || aliases_grew {
            unmatched_shards.iter().map(IdentityMap::len).sum()
        } else {
            0
        };
        let want_ptr = wanted_shards.as_mut_ptr() as usize;
        let unm_ptr = unmatched_shards.as_mut_ptr() as usize;
        let libraries_ref = &*libraries;
        let sym_shards_ref = &sym_index_shards;
        let def_shards_ref = &defined_shards;
        let imp_ref = &imp_index;
        let taken_plain_ref = &taken_plain;
        let weak_suppressed_ref = &weak_suppressed;
        let defaults_ref = &*defaults;
        let collect_shard = |s: usize| {
            // SAFETY: Each shard has disjoint mutable access to both tables.
            let want_s = unsafe { &mut *(want_ptr as *mut ShardSet).add(s) };
            let unm_s = unsafe { &mut *(unm_ptr as *mut ShardSet).add(s) };
            let def_s = &def_shards_ref[s];
            let sym_s = &sym_shards_ref[s];
            if (libs_grew || aliases_grew) && !unm_s.is_empty() {
                unm_s.retain(|key, _| {
                    let plain = import_name(key.1);
                    if def_s.contains_key(key) || taken_plain_ref.contains(plain) {
                        return false;
                    }
                    let direct_grew = libs_grew
                        && !weak_suppressed_ref.contains(key.1)
                        && (sym_s.get(key).is_some_and(|slot| slot.last_li() >= prev_indexed_libs)
                            || new_imp_names.contains(plain));
                    if direct_grew || defaults_ref.aliases.contains_key(key.1) {
                        want_s.insert(*key, ());
                        return false;
                    }
                    true
                });
            }
            if want_s.is_empty() {
                return Vec::new();
            }
            let mut local_wanted = Vec::new();
            let mut to_remove: Vec<(PreHashed<'a>, bool)> = Vec::new();
            for &key in want_s.keys() {
                let name = key.1;
                let plain = import_name(name);
                if taken_plain_ref.contains(plain) {
                    to_remove.push((key, false));
                    continue;
                }
                let suppressed = weak_suppressed_ref.contains(name);
                let has_sym = !suppressed
                    && sym_s.get(&key).is_some_and(|slot| {
                        slot.as_slice()
                            .iter()
                            .any(|&(li, idx)| !libraries_ref[li].members[idx].taken)
                    });
                let has_direct = has_sym || (!suppressed && imp_ref.contains_key(plain));
                let has_resolvable_alias = !has_direct
                    && defaults_ref.aliases.contains_key(name)
                    && defaults_ref.aliases_for(name).into_iter().any(|alias| {
                        let key = PreHashed::new(alias);
                        !shard_contains_hashed(def_shards_ref, key)
                            && !weak_suppressed_ref.contains(alias)
                            && !taken_plain_ref.contains(import_name(alias))
                            && (sym_get_hashed(sym_shards_ref, key).is_some_and(|slot| {
                                slot.as_slice()
                                    .iter()
                                    .any(|&(li, idx)| !libraries_ref[li].members[idx].taken)
                            }) || imp_ref.contains_key(import_name(alias)))
                    });
                if has_direct || has_resolvable_alias {
                    local_wanted.push(key);
                } else {
                    to_remove.push((key, true));
                }
            }
            for (key, keep_unmatched) in to_remove {
                want_s.remove(&key);
                if keep_unmatched {
                    unm_s.insert(key, ());
                }
            }
            local_wanted
        };
        let mut wanted: Vec<PreHashed<'a>> = if want_work + unm_work < 1024 {
            let mut out = Vec::with_capacity(want_work);
            for s in 0..SHARDS {
                out.extend(collect_shard(s));
            }
            out
        } else {
            let shard_wanted: Vec<Vec<PreHashed<'a>>> =
                parallel_map(&shard_ids, |&s| collect_shard(s));
            let total_wanted: usize = shard_wanted.iter().map(Vec::len).sum();
            let mut out = Vec::with_capacity(total_wanted);
            for w in shard_wanted {
                out.extend(w);
            }
            out
        };
        if wanted.len() >= 4096 {
            parallel_sort_by(&mut wanted, 4096, |a, b| a.1.cmp(b.1));
        } else {
            wanted.sort_unstable_by(|a, b| a.1.cmp(b.1));
        }
        // The entry symbol is asked of the libraries too, so a program that
        // starts inside a .lib is linked.
        let entry_request = PreHashed::new(entry.as_bytes());
        let entry_needed = !entry.is_empty()
            && !shard_contains_hashed(&defined_shards, entry_request)
            && !taken_plain.contains(import_name(entry_request.1));
        // A name nothing here defines, and no library offers, may still be a
        // name the link was pointed at: `/ALTERNATENAME:A=B` says to ask for B
        // where the program says A. The alias is followed only when A would
        // otherwise go unanswered, so a real definition always wins.
        let mut asked: Vec<PreHashed<'_>> = wanted;
        if !defaults.aliases.is_empty() {
            let base_len = asked.len();
            for i in 0..base_len {
                let key = asked[i];
                if defaults.aliases.contains_key(key.1)
                    && (weak_suppressed.contains(key.1)
                        || !(sym_get_hashed(&sym_index_shards, key).is_some()
                            || imp_index.contains_key(import_name(key.1))))
                {
                    asked.extend(defaults.aliases_for(key.1).into_iter().map(PreHashed::new));
                }
            }
            if entry_needed
                && defaults.aliases.contains_key(entry_request.1)
                && (weak_suppressed.contains(entry_request.1)
                    || !(sym_get_hashed(&sym_index_shards, entry_request).is_some()
                        || imp_index.contains_key(import_name(entry_request.1))))
            {
                asked.extend(
                    defaults
                        .aliases_for(entry_request.1)
                        .into_iter()
                        .map(PreHashed::new)
                        .filter(|&alias| !shard_contains_hashed(&defined_shards, alias)),
                );
            }
        }
        // A name the link was told to ask for (/INCLUDE:) is asked the same
        // way as a reference, unless an input already defines it.
        for name in &defaults.forces {
            let key = PreHashed::new(name);
            if !shard_contains_hashed(&defined_shards, key) {
                asked.push(key);
                if defaults.aliases.contains_key(key.1)
                    && (weak_suppressed.contains(key.1)
                        || !(sym_get_hashed(&sym_index_shards, key).is_some()
                            || imp_index.contains_key(import_name(key.1))))
                {
                    asked.extend(
                        defaults
                            .aliases_for(key.1)
                            .into_iter()
                            .map(PreHashed::new)
                            .filter(|&alias| !shard_contains_hashed(&defined_shards, alias)),
                    );
                }
            }
        }
        let guard_request = PreHashed::new(b"_load_config_used");
        if guard_cf
            && !shard_contains_hashed(&defined_shards, guard_request)
            && sym_get_hashed(&sym_index_shards, guard_request).is_some()
        {
            asked.push(guard_request);
        }
        if asked.is_empty() && !entry_needed {
            break;
        }
        t_collect.stop();
        let mut t_search = timers.start("search");

        let mut took = false;
        let mut satisfied: IdentityMap<PreHashed<'_>, ()> = IdentityMap::default();
        if trace_members {
            let def_count: usize = defined_shards.iter().map(IdentityMap::len).sum();
            let want_count: usize = wanted_shards.iter().map(IdentityMap::len).sum();
            mold_common::notice!(
                "mold-link: pass starts: satisfied={} defined={} wanted={want_count}",
                satisfied.len(),
                def_count,
            );
        }
        let first_new = inputs.len();
        let lookups = asked.iter().copied().chain(entry_needed.then_some(entry_request));
        let mut candidates = Vec::default();
        let mut candidate_set = FastSet::default();
        // Preserve command-line library order and lookup order within each library.
        let mut hits_by_lib: BTreeMap<usize, Vec<(usize, PreHashed<'_>)>> = BTreeMap::default();
        for key in lookups.clone() {
            if shard_contains_hashed(&defined_shards, key) || weak_suppressed.contains(key.1) {
                continue;
            }
            let Some(slot) = sym_get_hashed(&sym_index_shards, key) else { continue };
            let plain = import_name(key.1);
            let mut picked_candidate = false;
            for &(li, index) in slot.as_slice() {
                if imp_index.get(plain).is_some_and(|&owner| owner < li) {
                    break;
                }
                let member = &libraries[li].members[index];
                if member.taken {
                    continue;
                }
                if !picked_candidate {
                    picked_candidate = true;
                    if member.object.is_none() && candidate_set.insert((li, index)) {
                        candidates.push((li, index));
                    }
                }
                hits_by_lib.entry(li).or_default().push((index, key));
            }
        }

        let mut preparsed = FastMap::default();
        if candidates.len() >= 2 || (daemon.is_some() && !candidates.is_empty()) {
            let jobs: Vec<_> = candidates
                .iter()
                .map(|&(li, index)| {
                    let library = &libraries[li];
                    let member = &library.members[index];
                    MemberJob {
                        label: format!("{}({})", library.name, display(&member.name)),
                        data: member.data,
                        external: member.external.clone(),
                        embedded: library.cached_archive.clone().map(|archive| (archive, index)),
                    }
                })
                .collect();
            let parsed = prepare_members(storage, daemon.as_deref_mut(), &jobs);
            for ((key, job), result) in candidates.into_iter().zip(jobs).zip(parsed) {
                preparsed.insert(key, (job.label, result));
            }
        }
        let mut new_meta = Vec::default();
        for (li, hits) in hits_by_lib {
            let library = &mut libraries[li];
            let mut chosen: Vec<usize> = Vec::default();
            let mut chosen_set = FastSet::default();
            let mut why: FastMap<usize, Vec<&[u8]>> = FastMap::default();
            for (index, key) in hits {
                if satisfied.contains_key(&key) || shard_contains_hashed(&defined_shards, key) {
                    continue;
                }
                if !library.members[index].taken && chosen_set.insert(index) {
                    chosen.push(index);
                    why.entry(index).or_default().push(key.1);
                }
            }
            for index in chosen {
                let member = &mut library.members[index];
                member.taken = true;
                if trace_members {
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
                    mold_common::notice!(
                        "mold-link: adopt {} of {} for {causes:?}",
                        display(&member.name),
                        library.name,
                    );
                }

                let (label, (object, cached, meta)) = match preparsed.remove(&(li, index)) {
                    Some((label, result)) => (label, result.unwrap_or_else(|err| fatal!("{err}"))),
                    None => {
                        let label = format!("{}({})", library.name, display(&member.name));
                        let prepared = match member.object.take() {
                            Some(object) => {
                                prepare_fallback(storage, object, member.cached.clone())
                            }
                            None if daemon.is_none() => {
                                let object = candidate_bytes(
                                    &label,
                                    member.data,
                                    member.external.as_deref(),
                                )
                                .and_then(|data| {
                                    reader::parse(&label, data).map_err(|err| err.to_string())
                                })
                                .unwrap_or_else(|err| fatal!("{err}"));
                                let meta = MemberMetadata::parse(&object);
                                (Arc::new(object), None, meta)
                            }
                            None => {
                                let job = MemberJob {
                                    label: label.clone(),
                                    data: member.data,
                                    external: member.external.clone(),
                                    embedded: library
                                        .cached_archive
                                        .clone()
                                        .map(|archive| (archive, index)),
                                };
                                prepare_members(storage, daemon.as_deref_mut(), &[job])
                                    .pop()
                                    .unwrap()
                                    .unwrap_or_else(|err| fatal!("{err}"))
                            }
                        };
                        (label, prepared)
                    }
                };
                for &(h, name) in meta.symbols().0 {
                    satisfied.insert(PreHashed(h, name), ());
                }
                for &name in meta.weak_nolibs() {
                    weak_suppressed.insert(name);
                }
                if let (Some(trace), Some(path)) = (&mut trace, &member.external) {
                    trace.thin_inputs.insert(inputs.len(), path.clone());
                }
                inputs.push(Input { name: label, object, cached });
                new_meta.push(meta);
                took = true;
            }
        }

        // What no member answers, an import library may: the name comes from
        // a DLL rather than from code to place. The thunk flag records which
        // spelling the program used.
        for key in lookups {
            if shard_contains_hashed(&defined_shards, key)
                || weak_suppressed.contains(key.1)
                || satisfied.contains_key(&key)
            {
                continue;
            }
            let plain = import_name(key.1);
            let Some(&li) = imp_index.get(plain) else { continue };
            let offer = &libraries[li].imports[plain];
            let wants_thunk = key.1 == offer.name && shard_contains_hashed(&relative_shards, key);
            let key = (offer.dll.to_ascii_lowercase(), offer.name.to_vec());
            match taken.get_mut(&key) {
                Some((_, _, thunk)) => {
                    if wants_thunk && !*thunk {
                        *thunk = true;
                        took = true;
                    }
                }
                None => {
                    if is_delay_loaded(offer.dll, delay_loads) && !delay_helper_requested {
                        delay_helper_requested = true;
                        if !shard_contains(&defined_shards, b"__delayLoadHelper2".as_slice()) {
                            shard_insert(&mut wanted_shards, b"__delayLoadHelper2");
                        }
                    }
                    taken_plain.insert(offer.name.to_vec());
                    taken.insert(key, (offer.dll.to_vec(), offer.hint, wants_thunk));
                    took = true;
                }
            }
        }
        let mut all_weaks: Vec<(&'a [u8], &'a [u8])> = Vec::new();
        for (input, meta) in inputs[first_new..].iter().zip(&new_meta) {
            let (drectves, weaks) = meta.directives();
            let before_drectve = defaults.aliases.len();
            for &data in drectves {
                defaults.note_options(&input.name, data);
            }
            let drectve_added_alias = defaults.aliases.len() != before_drectve;
            for &(from, to) in weaks {
                defaults.alias(from, to);
                all_weaks.push((from, to));
                if shard_remove(&mut unmatched_shards, from)
                    && !shard_contains(&defined_shards, from)
                    && !taken_plain.contains(import_name(from))
                {
                    shard_insert(&mut wanted_shards, from);
                }
            }
            if !drectve_added_alias {
                prev_alias_count = defaults.aliases.len();
            }
        }
        if new_meta.len() >= 16 {
            merge_frontier(
                new_meta.len(),
                |i| new_meta[i].symbols(),
                &mut defined_shards,
                &mut relative_shards,
                &mut wanted_shards,
            );
        } else {
            for meta in new_meta {
                let (defs, refs) = meta.symbols();
                for &(h, name) in defs {
                    let key = PreHashed(h, name);
                    let s = shard_of(h);
                    defined_shards[s].insert(key, ());
                    wanted_shards[s].remove(&key);
                }
                for &(h, name, thunkable) in refs {
                    let key = PreHashed(h, name);
                    let s = shard_of(h);
                    if thunkable {
                        relative_shards[s].insert(key, ());
                    }
                    if !defined_shards[s].contains_key(&key) {
                        wanted_shards[s].insert(key, ());
                    }
                }
            }
        }
        for (from, to) in all_weaks {
            if shard_contains(&relative_shards, from) {
                shard_insert(&mut relative_shards, to);
            }
        }
        t_search.stop();
        if !took {
            break;
        }
    }

    let mut aliased_thunk: FastSet<Vec<u8>> = FastSet::default();
    for name in defaults.aliases.keys() {
        if shard_contains(&relative_shards, name.as_slice())
            && !shard_contains(&defined_shards, name.as_slice())
            && let Some(target) = defaults.aliases_for(name.as_slice()).pop()
        {
            aliased_thunk.insert(target.to_vec());
        }
    }

    taken
        .into_iter()
        .map(|((_, name), (dll, hint, thunk))| {
            // A delayed archive member can add a thunkable plain reference
            // after __imp_ already took the import as an IAT slot only. Upgrade
            // it here so that the plain reference gets a jump thunk as well.
            let thunk = !shard_contains(&defined_shards, name.as_slice())
                && (thunk
                    || shard_contains(&relative_shards, name.as_slice())
                    || aliased_thunk.contains(&name));
            Imported { delay: is_delay_loaded(&dll, delay_loads), dll, name, hint, thunk }
        })
        .collect()
}
