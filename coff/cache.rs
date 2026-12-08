//! Daemon-owned input and target caches and their request lifetimes.

use std::cell::RefCell;
use std::ffi::OsString;
use std::hash::Hash;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use xxhash_rust::xxh3;

use crate::archive_selection::CachedSelection;
pub(crate) use crate::comdat::MAX_ASSOC_DEPTH as COMDAT_DEPTH;
use crate::debug::{CachedTypeMerge, read_debug_types};
use crate::file_io::{FileStamp, read_owned_bytes};
use crate::hash::{FastMap, fast_hash_bytes};
use crate::import_tables::ImportOffer;
use crate::incremental::CachedPeLayout;
use crate::input_files::{defines_of_object, extract_drectves, references_of_object};
use crate::resource::{ResourceEntry, ResourceId};
use crate::{comdat, reader};

pub(crate) type DefinedExternals<'a> = [(u64, &'a [u8])];
pub(crate) type ObjectReferences<'a> = [(u64, &'a [u8], bool)];
pub(crate) type WeakExternals<'a> = [(&'a [u8], &'a [u8])];
pub(crate) type ArchiveSymbols<'a> = Vec<(u64, &'a [u8], usize)>;

pub(crate) struct CachedDebugTypes {
    pub(crate) records: Vec<&'static [u8]>,
    pub(crate) ghashes: Option<&'static [u8]>,
    pub(crate) reached: Vec<bool>,
    pub(crate) type_hash: u64,
}

pub(crate) struct CachedObject {
    pub(crate) object: Arc<reader::Object<'static>>,
    pub(crate) drectves: Vec<&'static [u8]>,
    pub(crate) weaks: Box<WeakExternals<'static>>,
    pub(crate) weak_nolibs: Box<[&'static [u8]]>,
    pub(crate) defined_exts: Box<DefinedExternals<'static>>,
    pub(crate) refs: Box<ObjectReferences<'static>>,
    pub(crate) comdats: Vec<Option<comdat::Comdat<'static>>>,
    pub(crate) interface_hash: u64,
    pub(crate) debug_types: OnceLock<CachedDebugTypes>,
    _backing: Arc<[u8]>,
}

impl CachedObject {
    pub(crate) fn new(object: Arc<reader::Object<'static>>, backing: Arc<[u8]>) -> Self {
        let drectves = extract_drectves(&object);
        let mut weaks = Vec::new();
        let mut weak_nolibs = Vec::new();
        object.for_each_weak_external(|name, alternate, suppresses_library| {
            weaks.push((name, alternate));
            if suppresses_library {
                weak_nolibs.push(name);
            }
        });
        let weaks = weaks.into_boxed_slice();
        let weak_nolibs = weak_nolibs.into_boxed_slice();
        let defined_exts: Box<DefinedExternals<'static>> =
            defines_of_object(&object).map(|name| (fast_hash_bytes(name), name)).collect();
        let refs: Box<ObjectReferences<'static>> = references_of_object(&object)
            .into_iter()
            .map(|(name, thunkable)| (fast_hash_bytes(name), name, thunkable))
            .collect();
        let comdats = comdat::all(&object, COMDAT_DEPTH);
        let mut hash = xxh3::Xxh3::new();
        defined_exts.hash(&mut hash);
        refs.hash(&mut hash);
        weaks.hash(&mut hash);
        weak_nolibs.hash(&mut hash);
        drectves.hash(&mut hash);
        comdats.len().hash(&mut hash);
        for group in &comdats {
            group
                .as_ref()
                .map(|g| (g.is_external, g.selection, g.value, g.key, g.parent))
                .hash(&mut hash);
        }
        Self {
            object,
            drectves,
            weaks,
            weak_nolibs,
            defined_exts,
            refs,
            comdats,
            interface_hash: hash.digest(),
            debug_types: OnceLock::new(),
            _backing: backing,
        }
    }

    pub(crate) fn read_debug_types(&self) -> &CachedDebugTypes {
        self.debug_types.get_or_init(|| {
            let (records, ghashes, reached) = read_debug_types(&self.object);
            let mut hash = xxh3::Xxh3::new();
            records.hash(&mut hash);
            ghashes.hash(&mut hash);
            reached.hash(&mut hash);
            CachedDebugTypes { records, ghashes, reached, type_hash: hash.digest() }
        })
    }

    fn metadata_bytes(&self) -> usize {
        let object = &self.object;
        size_of::<Self>()
            + size_of::<reader::Object<'_>>()
            + object.sections.capacity() * size_of::<reader::Section<'_>>()
            + object.symbols.capacity() * size_of::<reader::Symbol<'_>>()
            + object.sym_index_to_pos.capacity() * size_of::<u32>()
            + self.drectves.capacity() * size_of::<&[u8]>()
            + std::mem::size_of_val(self.weaks.as_ref())
            + std::mem::size_of_val(self.weak_nolibs.as_ref())
            + std::mem::size_of_val(self.defined_exts.as_ref())
            + std::mem::size_of_val(self.refs.as_ref())
            + self.comdats.capacity() * size_of::<Option<comdat::Comdat<'_>>>()
    }

    fn debug_bytes(&self) -> usize {
        self.debug_types.get().map_or(0, |types| {
            types.records.capacity() * size_of::<&[u8]>() + types.reached.capacity()
        })
    }
}

pub(crate) struct CachedMember {
    pub(crate) name: &'static [u8],
    pub(crate) data: &'static [u8],
    pub(crate) fallback: Option<Arc<CachedObject>>,
}

pub(crate) struct CachedArchive {
    pub(crate) thin: bool,
    pub(crate) members: Vec<CachedMember>,
    pub(crate) symbols: Arc<ArchiveSymbols<'static>>,
    pub(crate) imports: Arc<FastMap<&'static [u8], ImportOffer<'static>>>,
    pub(crate) directives: Vec<(&'static [u8], &'static [u8])>,
    pub(crate) index_description: Option<String>,
    pub(crate) _backing: Arc<[u8]>,
}

#[derive(Clone)]
pub(crate) enum CachedFile {
    Object(Arc<CachedObject>),
    Archive(Arc<CachedArchive>),
    Resources(Arc<Vec<ResourceEntry>>),
}

impl CachedFile {
    fn approx_bytes(&self) -> u64 {
        (match self {
            Self::Object(object) => object._backing.len() + object.metadata_bytes(),
            Self::Archive(archive) => {
                archive._backing.len()
                    + archive.members.capacity() * size_of::<CachedMember>()
                    + archive
                        .members
                        .iter()
                        .map(|m| m.fallback.as_ref().map_or(0, |o| o.metadata_bytes()))
                        .sum::<usize>()
                    + archive.symbols.capacity() * size_of::<(u64, &[u8], usize)>()
                    + archive.imports.capacity() * size_of::<(&[u8], ImportOffer<'static>)>()
                    + archive.directives.capacity() * size_of::<(&[u8], &[u8])>()
            }
            Self::Resources(entries) => {
                entries.capacity() * size_of::<ResourceEntry>()
                    + entries
                        .iter()
                        .map(|res| {
                            let id_bytes = |id: &ResourceId| match id {
                                ResourceId::Name(name) => name.capacity() * size_of::<u16>(),
                                ResourceId::Id(_) => 0,
                            };
                            res.data.capacity() + id_bytes(&res.name) + id_bytes(&res.res_type)
                        })
                        .sum::<usize>()
            }
        }) as u64
    }

    fn debug_bytes(&self) -> u64 {
        (match self {
            Self::Object(object) => object.debug_bytes(),
            Self::Archive(archive) if !archive.thin && archive.index_description.is_some() => {
                archive
                    .members
                    .iter()
                    .filter_map(|member| member.fallback.as_ref())
                    .map(|object| object.debug_bytes())
                    .sum()
            }
            Self::Archive(_) | Self::Resources(_) => 0,
        }) as u64
    }
}

// The backing fields must stay last. Each allocation keeps its address and
// is immutable, and its synthetic static views are only exposed for a request
// that retains the owner.
// SAFETY: All views and values derived from them must be dropped before the
// last Arc owning the allocation.
pub(crate) unsafe fn cache_view(backing: &Arc<[u8]>) -> &'static [u8] {
    unsafe { &*Arc::as_ptr(backing) }
}

#[derive(Default)]
pub(crate) struct RequestInputs {
    objects: RefCell<Vec<Arc<CachedObject>>>,
    archives: RefCell<Vec<Arc<CachedArchive>>>,
}

impl RequestInputs {
    pub(crate) fn hold_object(&self, object: Arc<CachedObject>) -> &CachedObject {
        let ptr = Arc::as_ptr(&object);
        self.objects.borrow_mut().push(object);
        // SAFETY: The append-only list owns the object for this request.
        // Return a borrow of the object, never a borrow of a list element.
        unsafe { &*ptr }
    }

    pub(crate) fn hold_archive(&self, archive: Arc<CachedArchive>) -> &CachedArchive {
        let ptr = Arc::as_ptr(&archive);
        self.archives.borrow_mut().push(archive);
        // SAFETY: The append-only list owns the archive for this request.
        unsafe { &*ptr }
    }
}

pub(crate) struct CachedFileEntry {
    pub(crate) stamp: FileStamp,
    approx_bytes: u64,
    file: CachedFile,
    last_used_epoch: u64,
}

pub(crate) type ParsedFileCache = FastMap<PathBuf, CachedFileEntry>;

pub(crate) enum CacheOutcome {
    Hit(PathBuf, CachedFile),
    Miss(PathBuf, FileStamp, u64, CachedFile),
}

impl CacheOutcome {
    pub(crate) fn lookup(
        cache: &ParsedFileCache,
        key: &Path,
        path: &Path,
        io_error: impl Fn(io::Error) -> String,
        parse: impl FnOnce(Arc<[u8]>) -> Result<CachedFile, String>,
    ) -> Result<Self, String> {
        let stamp = FileStamp::read(path).map_err(&io_error)?;
        if let Some(entry) = cache.get(key)
            && entry.stamp == stamp
        {
            return Ok(Self::Hit(key.to_path_buf(), entry.file.clone()));
        }
        let (stamp, data) = read_owned_bytes(path).map_err(io_error)?;
        let file = parse(data)?;
        let approx_bytes =
            file.approx_bytes() + (size_of::<CachedFileEntry>() + key.as_os_str().len()) as u64;
        Ok(Self::Miss(key.to_path_buf(), stamp, approx_bytes, file))
    }
}

type InstalledDirs = (Option<OsString>, Option<OsString>, Vec<PathBuf>);

pub(crate) type TargetKey = (PathBuf, u64);
type TargetLinkCache = FastMap<TargetKey, CachedTarget>;

#[derive(Default)]
pub(crate) struct CachedTarget {
    last_used_epoch: u64,
    pub(crate) selection: Option<Arc<CachedSelection>>,
    pub(crate) type_merge: Option<CachedTypeMerge>,
    pub(crate) pe: Option<CachedPeLayout>,
}

impl DaemonState {
    pub(crate) fn touch_target(&mut self, key: &TargetKey) {
        const MAX_TARGETS: usize = 8;
        if !self.target_cache.contains_key(key) && self.target_cache.len() == MAX_TARGETS {
            let oldest = self
                .target_cache
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_epoch)
                .unwrap()
                .0
                .clone();
            let entry = self.target_cache.remove(&oldest).unwrap();
            self.defer_drop(entry);
        }
        self.target_cache.entry(key.clone()).or_default().last_used_epoch = self.epoch;
    }

    pub(crate) fn store_pe_layout(&mut self, key: &TargetKey, layout: CachedPeLayout) {
        const MAX_PE_LAYOUTS: usize = 2;
        if let Some(previous) = self.target_cache.get_mut(key).unwrap().pe.replace(layout) {
            self.defer_drop(previous);
        }
        let mut layouts = self
            .target_cache
            .iter_mut()
            .filter_map(|(_, entry)| entry.pe.is_some().then_some(&mut entry.pe))
            .collect::<Vec<_>>();
        if layouts.len() > MAX_PE_LAYOUTS {
            layouts.sort_unstable_by_key(|pe| pe.as_ref().unwrap().last_used_epoch);
            let oldest = layouts[0].take().unwrap();
            self.defer_drop(oldest);
        }
    }
}

#[derive(Default)]
pub(crate) struct DaemonState {
    #[cfg(windows)]
    pub(crate) pid: u32,
    pub(crate) stats: CacheStats,
    pub(crate) file_cache: ParsedFileCache,
    pub(crate) target_cache: TargetLinkCache,
    pub(crate) epoch: u64,
    pub(crate) cached_installed_dirs: Option<InstalledDirs>,
    pub(crate) pending_drops: Vec<Box<dyn std::any::Any + Send>>,
    #[cfg(windows)]
    pub(crate) dropper: crate::daemon::DaemonDropper,
}

#[derive(Default)]
pub(crate) struct CacheStats {
    pub(crate) links: u64,
    pub(crate) hits: u64,
    pub(crate) misses: u64,
    pub(crate) objects: u64,
    pub(crate) archives: u64,
    pub(crate) bytes: u64,
    pub(crate) selection_skips: u64,
    pub(crate) type_merge_skips: u64,
    pub(crate) delta_pe_patches: u64,
}

impl DaemonState {
    pub(crate) fn defer_drop(&mut self, value: impl std::any::Any + Send) {
        self.pending_drops.push(Box::new(value));
    }

    pub(crate) fn record_file(&mut self, outcome: CacheOutcome) -> CachedFile {
        match outcome {
            CacheOutcome::Hit(key, file) => {
                self.stats.hits += 1;
                self.file_cache.get_mut(&key).unwrap().last_used_epoch = self.epoch;
                file
            }
            CacheOutcome::Miss(key, stamp, approx_bytes, file) => {
                self.stats.misses += 1;
                let entry = CachedFileEntry {
                    stamp,
                    approx_bytes,
                    file: file.clone(),
                    last_used_epoch: self.epoch,
                };
                if let Some(stale) = self.file_cache.insert(key, entry) {
                    self.defer_drop(stale);
                }
                file
            }
        }
    }

    #[cfg(windows)]
    pub(crate) fn finish_request(&mut self) {
        // Charge debug types after initialization. Current-epoch entries are
        // protected even when the request alone exceeds the budget.
        let limit = std::env::var("MOLD_DAEMON_CACHE_MB")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(16384)
            .saturating_mul(1024 * 1024);
        let bytes = |entry: &CachedFileEntry| entry.approx_bytes + entry.file.debug_bytes();
        let mut total: u64 = self.file_cache.values().map(bytes).sum();
        if total > limit {
            let mut evictable: Vec<_> = self
                .file_cache
                .iter()
                .filter(|(_, entry)| entry.last_used_epoch < self.epoch)
                .map(|(key, entry)| (entry.last_used_epoch, key.clone()))
                .collect();
            evictable.sort_unstable();
            for (_, key) in evictable {
                let entry = self.file_cache.remove(&key).unwrap();
                total -= bytes(&entry);
                self.defer_drop(entry);
                if total <= limit {
                    break;
                }
            }
        }
        self.stats.bytes = total;
        self.stats.objects = 0;
        self.stats.archives = 0;
        for entry in self.file_cache.values() {
            match entry.file {
                CachedFile::Object(_) => self.stats.objects += 1,
                CachedFile::Archive(_) => self.stats.archives += 1,
                CachedFile::Resources(_) => {}
            }
        }
    }
}
