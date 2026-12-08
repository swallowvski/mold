//! Scheduling and collection for parallel link passes.

use std::sync::atomic::{AtomicUsize, Ordering};

use crate::hash::SHARDS;

/// Parallel merge sort on top of `global_pool()` for large piece arrays (such
/// as `.text` and `.rdata` with 100k+ COMDAT sections).
// The merge copies between buffers. Copy elements keep the original slice
// valid to drop even if a comparator unwinds midway through a merge.
pub(crate) fn parallel_sort_by<T: Copy + Send>(
    slice: &mut [T],
    min_len: usize,
    cmp: impl Fn(&T, &T) -> std::cmp::Ordering + Sync,
) {
    let n = slice.len();
    if n < min_len || IN_POOL_WORKER.with(|f| f.get()) {
        slice.sort_by(cmp);
        return;
    }
    let parts = 16usize;
    let chunk = n.div_ceil(parts);
    let mut bounds: Vec<(usize, usize)> = Vec::with_capacity(parts);
    let mut s = 0;
    while s < n {
        let e = (s + chunk).min(n);
        bounds.push((s, e));
        s = e;
    }
    let base_ptr = slice.as_mut_ptr() as usize;
    parallel_for_range(bounds.len(), 1, |start, end| {
        for &(lo, hi) in &bounds[start..end] {
            // SAFETY: Disjoint ranges `[lo..hi)` within `slice`.
            let sub =
                unsafe { std::slice::from_raw_parts_mut((base_ptr as *mut T).add(lo), hi - lo) };
            sub.sort_by(&cmp);
        }
    });
    // Merge adjacent sorted runs in log2(parts) parallel passes.
    let mut tmp: Vec<std::mem::MaybeUninit<T>> = Vec::with_capacity(n);
    // SAFETY: `MaybeUninit<T>` needs no initialization.
    unsafe {
        tmp.set_len(n);
    }
    let mut run_len = chunk;
    let mut src_is_slice = true;
    while run_len < n {
        let mut pairs: Vec<(usize, usize, usize)> = Vec::new();
        let mut lo = 0;
        while lo < n {
            let mid = (lo + run_len).min(n);
            let hi = (lo + run_len * 2).min(n);
            pairs.push((lo, mid, hi));
            lo = hi;
        }
        let src_ptr = if src_is_slice { slice.as_ptr() as usize } else { tmp.as_ptr() as usize };
        let dst_ptr =
            if src_is_slice { tmp.as_mut_ptr() as usize } else { slice.as_mut_ptr() as usize };
        parallel_for_range(pairs.len(), 1, |p_start, p_end| {
            let src = src_ptr as *const T;
            let dst = dst_ptr as *mut T;
            for &(lo, mid, hi) in &pairs[p_start..p_end] {
                let (mut i, mut j, mut k) = (lo, mid, lo);
                // SAFETY: Disjoint output `[lo..hi)` reads disjoint halves `[lo..mid)` and `[mid..hi)`.
                unsafe {
                    while i < mid && j < hi {
                        if cmp(&*src.add(i), &*src.add(j)) != std::cmp::Ordering::Greater {
                            std::ptr::copy_nonoverlapping(src.add(i), dst.add(k), 1);
                            i += 1;
                        } else {
                            std::ptr::copy_nonoverlapping(src.add(j), dst.add(k), 1);
                            j += 1;
                        }
                        k += 1;
                    }
                    if i < mid {
                        std::ptr::copy_nonoverlapping(src.add(i), dst.add(k), mid - i);
                    } else if j < hi {
                        std::ptr::copy_nonoverlapping(src.add(j), dst.add(k), hi - j);
                    }
                }
            }
        });
        src_is_slice = !src_is_slice;
        run_len *= 2;
    }
    if !src_is_slice {
        // SAFETY: All `n` elements were moved into `tmp`; move them back into `slice`.
        unsafe {
            std::ptr::copy_nonoverlapping(tmp.as_ptr().cast::<T>(), slice.as_mut_ptr(), n);
        }
    }
}

/// Runs `work` for every input index on several threads and puts the results
/// back in input order, so what a module or a type stream contains never
/// depends on which thread finished first (段階4-PARALLEL).
pub(crate) fn par_inputs<T, F>(count: usize, work: F) -> Vec<T>
where
    T: Send,
    F: Fn(usize) -> T + Sync,
{
    if count < 2 || IN_POOL_WORKER.with(|flag| flag.get()) {
        return (0..count).map(work).collect();
    }
    let chunk = (count / 64).clamp(1, 8);
    if mold_common::error::is_daemon_active() {
        return parallel_collect_request(count, chunk, work);
    }
    let mut out: Vec<std::mem::MaybeUninit<T>> = Vec::with_capacity(count);
    // SAFETY: `MaybeUninit<T>` requires no initialization.
    unsafe {
        out.set_len(count);
    }
    let out_ptr = out.as_mut_ptr() as usize;
    parallel_for_range(count, chunk, |start, end| {
        let base = out_ptr as *mut std::mem::MaybeUninit<T>;
        for index in start..end {
            let value = work(index);
            // SAFETY: Each `index` is written once in its disjoint `[start..end)` range.
            unsafe {
                (*base.add(index)).write(value);
            }
        }
    });
    // SAFETY: Every element in `0..count` was initialized above.
    unsafe {
        let mut md = std::mem::ManuallyDrop::new(out);
        Vec::from_raw_parts(md.as_mut_ptr().cast::<T>(), md.len(), md.capacity())
    }
}

/// Persistent work-stealing thread pool with lazy worker growth and selective
/// wakeups so small links never spawn or wake idle workers, while large links
/// scale smoothly up to `configured_threads()`.
pub(crate) struct ThreadPool {
    job: std::sync::Mutex<()>,
    state: std::sync::Mutex<PoolState>,
    done_lock: std::sync::Mutex<()>,
    panic_lock: std::sync::Mutex<Option<Box<dyn std::any::Any + Send>>>,
    wake_workers: std::sync::Condvar,
    wake_caller: std::sync::Condvar,
    next: AtomicUsize,
    active_workers: AtomicUsize,
    pub(crate) num_workers: usize,
}

struct PoolState {
    epoch: u64,
    spawned: usize,
    phase: PoolPhase,
}

enum PoolPhase {
    Idle,
    Running { job: PoolJob, remaining_to_wake: usize },
}

#[derive(Clone, Copy)]
struct PoolJob {
    run_fn: fn(*const (), usize, usize),
    ctx: usize,
    total: usize,
    chunk: usize,
}

struct RunningJob<'a>(&'a ThreadPool);

impl Drop for RunningJob<'_> {
    fn drop(&mut self) {
        let pool = self.0;
        // Workers must finish borrowing the caller's closure before it can be dropped.
        if pool.active_workers.load(Ordering::Acquire) != 0 {
            let mut done = pool.done_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while pool.active_workers.load(Ordering::Acquire) != 0 {
                done =
                    pool.wake_caller.wait(done).unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
        pool.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner).phase =
            PoolPhase::Idle;
    }
}

thread_local! {
    static IN_POOL_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn configured_threads() -> usize {
    static THREADS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *THREADS.get_or_init(|| {
        std::env::var("MOLD_THREADS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n >= 1)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get()).min(24))
    })
}

fn try_spawn_pool_worker(pool: &'static ThreadPool, initial_seen_epoch: u64) -> bool {
    std::thread::Builder::new()
        .spawn(move || {
            IN_POOL_WORKER.with(|f| f.set(true));
            let mut seen_epoch = initial_seen_epoch;
            loop {
                let (run_fn, ctx, total, chunk) = {
                    let mut st = pool.state.lock().unwrap();
                    loop {
                        let epoch = st.epoch;
                        if epoch != seen_epoch
                            && let PoolPhase::Running { job, remaining_to_wake } = &mut st.phase
                            && *remaining_to_wake != 0
                        {
                            seen_epoch = epoch;
                            *remaining_to_wake -= 1;
                            let PoolJob { run_fn, ctx, total, chunk } = *job;
                            break (run_fn, ctx, total, chunk);
                        }
                        st = pool.wake_workers.wait(st).unwrap();
                    }
                };
                let result = std::panic::catch_unwind(|| {
                    loop {
                        let start = pool.next.fetch_add(chunk, Ordering::Relaxed);
                        if start >= total {
                            break;
                        }
                        let end = (start + chunk).min(total);
                        run_fn(ctx as *const (), start, end);
                    }
                });
                if let Err(payload) = result {
                    pool.next.store(total, Ordering::Relaxed);
                    let mut slot = pool.panic_lock.lock().unwrap();
                    if slot.is_none() {
                        *slot = Some(payload);
                    }
                }
                if pool.active_workers.fetch_sub(1, Ordering::AcqRel) == 1 {
                    let _done = pool.done_lock.lock().unwrap();
                    pool.wake_caller.notify_one();
                }
            }
        })
        .is_ok()
}

/// Global persistent thread pool initialized once per process. Workers are
/// spawned lazily on demand up to `configured_threads() - 1`.
pub(crate) fn global_pool() -> &'static ThreadPool {
    static POOL: std::sync::OnceLock<&'static ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let num_workers = configured_threads().saturating_sub(1);
        Box::leak(Box::new(ThreadPool {
            job: std::sync::Mutex::new(()),
            state: std::sync::Mutex::new(PoolState {
                epoch: 0,
                spawned: 0,
                phase: PoolPhase::Idle,
            }),
            done_lock: std::sync::Mutex::new(()),
            panic_lock: std::sync::Mutex::new(None),
            wake_workers: std::sync::Condvar::new(),
            wake_caller: std::sync::Condvar::new(),
            next: AtomicUsize::new(0),
            active_workers: AtomicUsize::new(0),
            num_workers,
        }))
    })
}

/// Runs `f(start..end)` across disjoint sub-ranges of `0..total` concurrently
/// on the persistent thread pool (falling back to inline execution if called
/// recursively from inside a pool worker or when work fits in one chunk).
pub(crate) fn parallel_for_range<F: Fn(usize, usize) + Sync>(total: usize, chunk: usize, f: F) {
    if total == 0 {
        return;
    }
    let chunk = chunk.max(1);
    let num_tasks = total.div_ceil(chunk);
    let in_worker = IN_POOL_WORKER.with(|flag| flag.get());
    let pool = global_pool();
    let need_workers = num_tasks.saturating_sub(1).min(pool.num_workers);
    if need_workers == 0 || in_worker {
        f(0, total);
        return;
    }
    fn trampoline<F: Fn(usize, usize) + Sync>(ctx: *const (), start: usize, end: usize) {
        // SAFETY: `ctx` points to `f` on the caller's stack, and the caller
        // blocks until all workers finish before returning.
        let f = unsafe { &*(ctx as *const F) };
        f(start, end);
    }
    let job = pool.job.lock().unwrap();
    let mut running = None;
    {
        let mut st = pool.state.lock().unwrap();
        let prev_epoch = st.epoch;
        let existing = st.spawned;
        let to_spawn = need_workers.saturating_sub(existing);
        let mut spawned_now = 0usize;
        for _ in 0..to_spawn {
            if try_spawn_pool_worker(pool, prev_epoch) {
                spawned_now += 1;
            } else {
                break;
            }
        }
        st.spawned = existing + spawned_now;
        let wake_existing = need_workers.min(existing);
        let active = wake_existing + spawned_now;
        if active > 0 {
            st.epoch = prev_epoch + 1;
            pool.next.store(0, Ordering::Relaxed);
            pool.active_workers.store(active, Ordering::Release);
            st.phase = PoolPhase::Running {
                job: PoolJob {
                    run_fn: trampoline::<F>,
                    ctx: (&f as *const F) as usize,
                    total,
                    chunk,
                },
                remaining_to_wake: active,
            };
            running = Some(RunningJob(pool));
            if wake_existing > 0 {
                if wake_existing * 2 >= existing {
                    pool.wake_workers.notify_all();
                } else {
                    for _ in 0..wake_existing {
                        pool.wake_workers.notify_one();
                    }
                }
            }
        }
    }
    let Some(running) = running else {
        drop(job);
        f(0, total);
        return;
    };
    // Treat recursive calls on the participating caller like calls on a worker.
    IN_POOL_WORKER.with(|flag| flag.set(true));
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        loop {
            let start = pool.next.fetch_add(chunk, Ordering::Relaxed);
            if start >= total {
                break;
            }
            let end = (start + chunk).min(total);
            f(start, end);
        }
    }));
    IN_POOL_WORKER.with(|flag| flag.set(false));
    if result.is_err() {
        pool.next.store(total, Ordering::Relaxed);
    }
    drop(running);
    let worker_panic = pool.panic_lock.lock().unwrap().take();
    drop(job);
    if let Some(payload) = worker_panic.or_else(|| result.err()) {
        std::panic::resume_unwind(payload);
    }
}

/// Runs each owned job once, dropping any jobs left unclaimed on unwind.
pub(crate) fn take_jobs_and_run<J: Send>(jobs: Vec<J>, chunk: usize, f: impl Fn(J) + Sync) {
    use std::cell::UnsafeCell;

    let jobs: Vec<_> = jobs.into_iter().map(|job| UnsafeCell::new(Some(job))).collect();
    let ptr = jobs.as_ptr() as usize;
    parallel_for_range(jobs.len(), chunk, |lo, hi| {
        let base = ptr as *const UnsafeCell<Option<J>>;
        for i in lo..hi {
            // SAFETY: Each index belongs to one range, and the pool joins all
            // workers before the jobs can be dropped.
            let job = unsafe { (*(*base.add(i)).get()).take().unwrap() };
            f(job);
        }
    });
}

/// Processes a largest-first schedule and returns results in input order.
///
/// # Safety
/// The indices produced by `index` over `order` must permute `0..order.len()`.
pub(crate) unsafe fn lpt_write<T: Sync, R: Send>(
    order: &[T],
    chunk: usize,
    index: impl Fn(&T) -> usize + Sync,
    work: impl Fn(usize) -> R + Sync,
) -> Vec<R> {
    let mut out = Vec::<R>::with_capacity(order.len());
    let ptr = out.as_mut_ptr() as usize;
    parallel_for_range(order.len(), chunk, |lo, hi| {
        for item in &order[lo..hi] {
            let i = index(item);
            let value = work(i);
            // SAFETY: The permutation gives each slot to one worker.
            unsafe { (ptr as *mut R).add(i).write(value) };
        }
    });
    // SAFETY: The pool completed all ranges and the permutation covered every slot.
    unsafe { out.set_len(order.len()) };
    out
}

// Initialized slots must still be dropped if a daemon worker fails.
fn parallel_collect_request<R: Send>(
    count: usize,
    chunk: usize,
    work: impl Fn(usize) -> R + Sync,
) -> Vec<R> {
    let mut out: Vec<Option<R>> = std::iter::repeat_with(|| None).take(count).collect();
    let ptr = out.as_mut_ptr() as usize;
    parallel_for_range(count, chunk, |lo, hi| {
        for i in lo..hi {
            let value = work(i);
            // SAFETY: Each index belongs to one range. The pool waits for
            // all workers before the result vector can be dropped.
            unsafe { (ptr as *mut Option<R>).add(i).write(Some(value)) };
        }
    });
    out.into_iter().map(Option::unwrap).collect()
}

/// Maps inputs concurrently and returns results in input order.
pub(crate) fn parallel_map<T: Sync, R: Send>(items: &[T], map: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let n = items.len();
    if n <= 1 || IN_POOL_WORKER.with(|flag| flag.get()) {
        return items.iter().map(map).collect();
    }
    let pool = global_pool();
    let workers = (pool.num_workers + 1).min(n);
    if workers <= 1 {
        return items.iter().map(map).collect();
    }
    let chunk = (n / (workers * 8)).clamp(1, 64);
    if mold_common::error::is_daemon_active() {
        return parallel_collect_request(n, chunk, |i| map(&items[i]));
    }
    let mut out: Vec<std::mem::MaybeUninit<R>> = Vec::with_capacity(n);
    // SAFETY: `MaybeUninit<R>` requires no initialization.
    unsafe {
        out.set_len(n);
    }
    let out_ptr = out.as_mut_ptr() as usize;
    parallel_for_range(n, chunk, |start, end| {
        let base = out_ptr as *mut std::mem::MaybeUninit<R>;
        for (offset, item) in items[start..end].iter().enumerate() {
            let i = start + offset;
            let val = map(item);
            // SAFETY: Each index `i` in `0..n` is visited by exactly one worker.
            unsafe {
                (*base.add(i)).write(val);
            }
        }
    });
    // SAFETY: Every element in `0..n` was initialized exactly once.
    unsafe {
        let ptr = out.as_mut_ptr().cast::<R>();
        let cap = out.capacity();
        std::mem::forget(out);
        Vec::from_raw_parts(ptr, n, cap)
    }
}

/// Partitions items emitted across `0..n` in exact input order into contiguous
/// chunks of `SHARDS` buckets each, using parallel workers. Iterating
/// `chunks[..][s]` visits all items for shard `s` in exact input order with
/// 1x memory traffic instead of `SHARDS`x.
pub(crate) fn parallel_bucket_shards<B: Default + Send>(
    n: usize,
    fill: impl Fn(usize, usize, &mut [B; SHARDS]) + Sync,
) -> Vec<[B; SHARDS]> {
    let num_chunks = if n == 0 {
        0
    } else if n < 64 {
        1
    } else {
        (global_pool().num_workers + 1).min(SHARDS).min(n)
    };
    if num_chunks <= 1 {
        let mut buckets = std::array::from_fn(|_| B::default());
        if n > 0 {
            fill(0, n, &mut buckets);
        }
        return vec![buckets];
    }
    let chunk_ids: Vec<usize> = (0..num_chunks).collect();
    parallel_map(&chunk_ids, |&c| {
        let lo = c * n / num_chunks;
        let hi = (c + 1) * n / num_chunks;
        let mut buckets = std::array::from_fn(|_| B::default());
        fill(lo, hi, &mut buckets);
        buckets
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pool_runs_another_job_after_a_panic() {
        let result = std::panic::catch_unwind(|| {
            parallel_for_range(16, 1, |lo, _| {
                assert_ne!(lo, 0, "first chunk panics");
            });
        });
        assert!(result.is_err());

        let mut runs = [0; 16];
        take_jobs_and_run(runs.iter_mut().collect(), 1, |run| *run += 1);
        assert_eq!(runs, [1; 16]);
    }
}
