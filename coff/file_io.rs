//! Input reading, file stamps, and mapped output files.

use std::path::Path;
use std::sync::Arc;
use std::{fs, io};

use mold_common::fatal;
use mold_common::output_file::OutputFile;

/// Fast memory-mapped output file on Windows using `CreateFileMappingW` +
/// `MapViewOfFile` so parallel section/stream writes land straight in OS page
/// cache without a 50+ MiB user buffer copy or single-threaded `WriteFile`.
/// Falls back to `mold_common::output_file::OutputFile` for `-`, empty files,
/// non-Windows hosts, or paths where mapping fails.
#[cfg(windows)]
mod win_mmap {
    use std::ffi::c_void;
    use std::fs::{File, OpenOptions};
    use std::os::windows::io::AsRawHandle;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    const PAGE_READWRITE: u32 = 0x04;
    const FILE_MAP_WRITE: u32 = 0x0002;
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    unsafe extern "system" {
        fn CreateFileMappingW(
            file: *mut c_void,
            attrs: *const c_void,
            protect: u32,
            max_size_high: u32,
            max_size_low: u32,
            name: *const u16,
        ) -> *mut c_void;
        fn MapViewOfFile(
            mapping: *mut c_void,
            access: u32,
            offset_high: u32,
            offset_low: u32,
            bytes: usize,
        ) -> *mut c_void;
        fn UnmapViewOfFile(base: *const c_void) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
    }

    pub struct MmapOutput {
        path: PathBuf,
        tmp: PathBuf,
        file: Option<File>,
        mapping: *mut c_void,
        ptr: *mut u8,
        len: usize,
        closed: bool,
        register_tmp: bool,
    }

    impl MmapOutput {
        pub fn open(
            path: &Path,
            len: usize,
            register_tmp: bool,
            reuse_existing: bool,
        ) -> Result<Self, std::io::Error> {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("out");
            let tmp_name = format!(".{file_name}.mold-tmp-{}-{seq}", std::process::id());
            let tmp = match path.parent() {
                Some(p) if !p.as_os_str().is_empty() => p.join(tmp_name),
                _ => PathBuf::from(tmp_name),
            };
            let mut reused = false;
            let file = if reuse_existing
                && path.metadata().is_ok_and(|m| m.is_file())
                && !mold_common::mapped_file::is_mmapped(path)
                && std::fs::rename(path, &tmp).is_ok()
            {
                match OpenOptions::new().read(true).write(true).open(&tmp) {
                    Ok(f) => {
                        reused = true;
                        f
                    }
                    Err(_) => {
                        let _ = std::fs::rename(&tmp, path);
                        OpenOptions::new()
                            .read(true)
                            .write(true)
                            .create(true)
                            .truncate(true)
                            .open(&tmp)?
                    }
                }
            } else {
                OpenOptions::new().read(true).write(true).create(true).truncate(true).open(&tmp)?
            };
            if register_tmp {
                mold_common::output_file::set_tmpfile(Some(&tmp));
            }
            let rollback = || {
                if reused {
                    if std::fs::rename(&tmp, path).is_err() {
                        let _ = std::fs::remove_file(&tmp);
                    }
                } else {
                    let _ = std::fs::remove_file(&tmp);
                }
                if register_tmp {
                    mold_common::output_file::set_tmpfile(None);
                }
            };
            if let Err(err) = file.set_len(len as u64) {
                drop(file);
                rollback();
                return Err(err);
            }
            let len_u64 = len as u64;
            // SAFETY: `file` is an open read/write Windows file handle sized to `len`.
            let mapping = unsafe {
                CreateFileMappingW(
                    file.as_raw_handle(),
                    std::ptr::null(),
                    PAGE_READWRITE,
                    (len_u64 >> 32) as u32,
                    len_u64 as u32,
                    std::ptr::null(),
                )
            };
            if mapping.is_null() {
                let err = std::io::Error::last_os_error();
                drop(file);
                rollback();
                return Err(err);
            }
            // SAFETY: `mapping` is a valid PAGE_READWRITE mapping of `len` bytes.
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, len) };
            if view.is_null() {
                let err = std::io::Error::last_os_error();
                // SAFETY: `mapping` was returned by `CreateFileMappingW`.
                unsafe {
                    CloseHandle(mapping);
                }
                drop(file);
                rollback();
                return Err(err);
            }
            Ok(Self {
                path: path.to_path_buf(),
                tmp,
                file: Some(file),
                mapping,
                ptr: view.cast::<u8>(),
                len,
                closed: false,
                register_tmp,
            })
        }

        pub fn buf(&mut self) -> &mut [u8] {
            // SAFETY: `ptr` points to a valid read/write mapping of `len` bytes.
            unsafe { std::slice::from_raw_parts_mut(self.ptr, self.len) }
        }

        pub fn close(mut self) -> Result<(), std::io::Error> {
            self.unmap();
            self.closed = true;
            if let Err(err) = std::fs::rename(&self.tmp, &self.path) {
                let _ = std::fs::remove_file(&self.tmp);
                if self.register_tmp {
                    mold_common::output_file::set_tmpfile(None);
                }
                return Err(err);
            }
            if self.register_tmp {
                mold_common::output_file::set_tmpfile(None);
            }
            Ok(())
        }

        fn unmap(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: `ptr` was returned by `MapViewOfFile`.
                unsafe {
                    UnmapViewOfFile(self.ptr.cast::<c_void>());
                }
                self.ptr = std::ptr::null_mut();
            }
            if !self.mapping.is_null() {
                // SAFETY: `mapping` was returned by `CreateFileMappingW`.
                unsafe {
                    CloseHandle(self.mapping);
                }
                self.mapping = std::ptr::null_mut();
            }
            self.file.take();
        }
    }

    impl Drop for MmapOutput {
        fn drop(&mut self) {
            self.unmap();
            if !self.closed {
                let _ = std::fs::remove_file(&self.tmp);
                if self.register_tmp {
                    mold_common::output_file::set_tmpfile(None);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq, Hash)]
pub(crate) struct FileStamp {
    pub(crate) len: u64,
    mtime_100ns: u64,
}

impl FileStamp {
    pub(crate) fn from_metadata(meta: &fs::Metadata) -> io::Result<Self> {
        if meta.is_dir() {
            return Err(io::Error::from_raw_os_error(5));
        }
        #[cfg(windows)]
        let mtime_100ns = std::os::windows::fs::MetadataExt::last_write_time(meta);
        #[cfg(not(windows))]
        let mtime_100ns = match meta.modified()?.duration_since(std::time::UNIX_EPOCH) {
            Ok(age) => (age.as_nanos() / 100) as u64,
            Err(age) => 0u64.wrapping_sub((age.duration().as_nanos() / 100) as u64),
        };
        Ok(Self { len: meta.len(), mtime_100ns })
    }

    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        Self::from_metadata(&fs::metadata(path)?)
    }
}

pub(crate) fn read_owned_bytes(path: &Path) -> io::Result<(FileStamp, Arc<[u8]>)> {
    #[cfg(windows)]
    use std::os::windows::fs::OpenOptionsExt;
    #[cfg(windows)]
    const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;

    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    options.custom_flags(FILE_FLAG_SEQUENTIAL_SCAN);
    let file = options.open(path)?;
    let stamp = FileStamp::from_metadata(&file.metadata()?)?;
    let len = usize::try_from(stamp.len).map_err(|_| io::Error::other("input too large"))?;

    #[cfg(windows)]
    let bytes = {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle;
        unsafe extern "system" {
            fn ReadFile(
                file: *mut c_void,
                buffer: *mut c_void,
                to_read: u32,
                bytes_read: *mut u32,
                overlapped: *mut c_void,
            ) -> i32;
        }

        let mut bytes = Box::<[u8]>::new_uninit_slice(len);
        for chunk in bytes.chunks_mut(1024 * 1024 * 1024) {
            let mut filled = 0;
            while filled < chunk.len() {
                let mut read = 0;
                // SAFETY: The synchronous read can write to the uninitialized
                // tail of this chunk, whose size is bounded by 1 GiB.
                let ok = unsafe {
                    ReadFile(
                        file.as_raw_handle(),
                        chunk[filled..].as_mut_ptr().cast(),
                        (chunk.len() - filled) as u32,
                        &mut read,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(io::Error::last_os_error());
                }
                if read == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                filled += read as usize;
            }
        }
        // SAFETY: Every byte was filled by ReadFile.
        unsafe { bytes.assume_init() }
    };
    #[cfg(not(windows))]
    let bytes = {
        use std::io::Read;
        let mut bytes = vec![0; len].into_boxed_slice();
        (&file).read_exact(&mut bytes)?;
        bytes
    };

    if stamp != FileStamp::from_metadata(&file.metadata()?)? {
        return Err(io::Error::other("input changed while being read"));
    }
    drop(file);
    Ok((stamp, Arc::from(bytes)))
}

/// Fast input reader for Windows that streams files up to MOLD_MMAP_THRESHOLD
/// into thread-local slabs and maps larger files read-only.
mod fast_input {
    use std::path::Path;

    #[cfg(not(windows))]
    pub fn open_input_bytes(path: &Path) -> std::io::Result<&'static [u8]> {
        mold_common::mapped_file::MappedFile::try_open(path).map(|mf| mf.data())
    }

    #[cfg(windows)]
    pub fn open_input_bytes(path: &Path) -> std::io::Result<&'static [u8]> {
        windows_impl::open_input_bytes(path)
    }

    #[cfg(windows)]
    mod windows_impl {
        use std::alloc::{Layout, alloc};
        use std::cell::RefCell;
        use std::ffi::c_void;
        use std::fs::OpenOptions;
        use std::io;
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        use std::path::Path;
        use std::sync::OnceLock;

        const FILE_FLAG_SEQUENTIAL_SCAN: u32 = 0x0800_0000;
        const PAGE_READONLY: u32 = 0x02;
        const FILE_MAP_READ: u32 = 0x0004;
        const DEFAULT_ARENA_LIMIT: u64 = 256 * 1024;
        const SLAB_SIZE: usize = 16 * 1024 * 1024;
        const SLAB_ALIGN: usize = 16;

        unsafe extern "system" {
            fn ReadFile(
                file: *mut c_void,
                buffer: *mut c_void,
                to_read: u32,
                bytes_read: *mut u32,
                overlapped: *mut c_void,
            ) -> i32;
            fn CreateFileMappingW(
                file: *mut c_void,
                attrs: *const c_void,
                protect: u32,
                max_size_high: u32,
                max_size_low: u32,
                name: *const u16,
            ) -> *mut c_void;
            fn MapViewOfFile(
                mapping: *mut c_void,
                access: u32,
                offset_high: u32,
                offset_low: u32,
                bytes: usize,
            ) -> *mut c_void;
            fn CloseHandle(handle: *mut c_void) -> i32;
        }

        fn arena_limit() -> u64 {
            static LIMIT: OnceLock<u64> = OnceLock::new();
            *LIMIT.get_or_init(|| {
                std::env::var("MOLD_MMAP_THRESHOLD")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(DEFAULT_ARENA_LIMIT)
            })
        }

        struct Arena {
            ptr: *mut u8,
            pos: usize,
            cap: usize,
        }

        impl Arena {
            const fn new() -> Self {
                Self { ptr: std::ptr::null_mut(), pos: 0, cap: 0 }
            }

            fn reserve_slab(&mut self, min_size: usize) -> *mut u8 {
                let aligned_pos = (self.pos + SLAB_ALIGN - 1) & !(SLAB_ALIGN - 1);
                if aligned_pos.checked_add(min_size).is_some_and(|end| end <= self.cap) {
                    // SAFETY: `aligned_pos + min_size <= self.cap` within the active slab.
                    return unsafe { self.ptr.add(aligned_pos) };
                }
                let cap = min_size.max(SLAB_SIZE);
                let layout =
                    Layout::from_size_align(cap, SLAB_ALIGN).expect("valid input slab layout");
                // SAFETY: `cap >= 1` because `min_size >= 1`.
                let ptr = unsafe { alloc(layout) };
                if ptr.is_null() {
                    std::alloc::handle_alloc_error(layout);
                }
                self.ptr = ptr;
                self.pos = 0;
                self.cap = cap;
                ptr
            }

            fn commit(&mut self, written_ptr: *mut u8, size: usize) {
                let offset = written_ptr as usize - self.ptr as usize;
                self.pos = offset + size;
            }
        }

        thread_local! {
            static THREAD_ARENA: RefCell<Arena> = const { RefCell::new(Arena::new()) };
        }

        pub fn open_input_bytes(path: &Path) -> io::Result<&'static [u8]> {
            let file =
                OpenOptions::new().read(true).custom_flags(FILE_FLAG_SEQUENTIAL_SCAN).open(path)?;
            let meta = file.metadata()?;
            if meta.is_dir() {
                return Err(io::Error::from_raw_os_error(5));
            }
            let len = meta.len();
            if len == 0 {
                return Ok(&[]);
            }
            let size = usize::try_from(len).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "file is too large to map")
            })?;
            if len <= arena_limit() && meta.is_file() {
                THREAD_ARENA.with(|cell| {
                    let mut arena = cell.borrow_mut();
                    let dst = arena.reserve_slab(size);
                    let handle = file.as_raw_handle();
                    let mut read_total = 0usize;
                    while read_total < size {
                        let chunk = (size - read_total).min(0x7fff_ffff) as u32;
                        let mut got = 0u32;
                        // SAFETY: `dst + read_total..dst + size` is exclusively owned by this
                        // thread before `commit`; `handle` is an open readable file handle.
                        let ok = unsafe {
                            ReadFile(
                                handle,
                                dst.add(read_total).cast::<c_void>(),
                                chunk,
                                &mut got,
                                std::ptr::null_mut(),
                            )
                        };
                        if ok == 0 {
                            return Err(io::Error::last_os_error());
                        }
                        if got == 0 {
                            return Err(io::Error::new(
                                io::ErrorKind::UnexpectedEof,
                                "file is shorter than its reported size",
                            ));
                        }
                        read_total += got as usize;
                    }
                    arena.commit(dst, size);
                    // SAFETY: all `size` bytes at `dst` were populated and `arena` intentionally
                    // never frees or overwrites committed ranges for process lifetime.
                    Ok(unsafe { std::slice::from_raw_parts(dst, size) })
                })
            } else {
                // SAFETY: `file` is an open read handle of nonzero `len`.
                let mapping = unsafe {
                    CreateFileMappingW(
                        file.as_raw_handle(),
                        std::ptr::null(),
                        PAGE_READONLY,
                        0,
                        0,
                        std::ptr::null(),
                    )
                };
                if mapping.is_null() {
                    return Err(io::Error::last_os_error());
                }
                // SAFETY: `mapping` is a valid read-only section object of `size` bytes.
                let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, size) };
                let map_err = if view.is_null() { Some(io::Error::last_os_error()) } else { None };
                // SAFETY: `mapping` was created above; Windows retains the section until unmap.
                unsafe {
                    CloseHandle(mapping);
                }
                if let Some(err) = map_err {
                    return Err(err);
                }
                // SAFETY: `view` is a read-only mapping of `size` bytes valid for process life.
                Ok(unsafe { std::slice::from_raw_parts(view.cast::<u8>(), size) })
            }
        }
    }
}

pub(crate) enum FastOutput {
    #[cfg(windows)]
    Mapped(win_mmap::MmapOutput),
    Fallback(OutputFile),
}

impl FastOutput {
    pub(crate) fn open(path: &Path, len: usize) -> Self {
        #[cfg(windows)]
        if path != Path::new("-")
            && len > 0
            && let Ok(mapped) = win_mmap::MmapOutput::open(path, len, true, false)
        {
            return Self::Mapped(mapped);
        }
        Self::Fallback(OutputFile::open(path, len as u64, 0o755, false, false))
    }

    pub(crate) fn buf(&mut self) -> &mut [u8] {
        match self {
            #[cfg(windows)]
            Self::Mapped(m) => m.buf(),
            Self::Fallback(f) => f.buf(),
        }
    }

    pub(crate) fn close(self, path: &Path) {
        match self {
            #[cfg(windows)]
            Self::Mapped(m) => {
                if let Err(err) = m.close() {
                    fatal!("cannot publish {}: {err}", path.display());
                }
            }
            Self::Fallback(f) => f.close(),
        }
    }
}

pub(crate) use fast_input::open_input_bytes;
#[cfg(windows)]
pub(crate) use win_mmap::MmapOutput;
