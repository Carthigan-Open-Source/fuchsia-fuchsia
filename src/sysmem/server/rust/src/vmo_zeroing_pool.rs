// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Fixed-size worker pool for offloading eager VMO commit, zeroing, and cache maintenance off
//! sysmem's single-threaded `LocalExecutor`.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use fuchsia_sync::{Condvar, Mutex};
use futures::channel::oneshot;

use crate::utils::set_thread_role;

/// Default maximum number of worker threads dedicated to offloading eager VMO commit + cache
/// maintenance off sysmem's single-threaded `LocalExecutor` when `vmo_zeroing_worker_count` is not
/// configured.
///
/// Multi-MiB VMO zeroing + cache maintenance hits DRAM bandwidth / scheduler-profile contention
/// well before higher thread counts; boards can tune this via
/// `fuchsia.sysmem.VmoZeroingWorkerCount`.
pub(crate) const DEFAULT_VMO_ZEROING_WORKERS: usize = 4;

/// Cache preparation mode for offloaded eager VMO commit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VmoCommitMode {
    /// Sets `ZX_CACHE_POLICY_WRITE_COMBINING` before `ZX_VMO_OP_COMMIT` (Zircon cleans and
    /// invalidates each newly zeroed page in-cache).
    WriteCombining,
    /// Fallback when Zircon does not yet permit `ZX_VMO_CHILD_SLICE` on non-contiguous non-cached
    /// VMOs: `ZX_VMO_OP_COMMIT` followed by `ZX_VMO_OP_CACHE_CLEAN_INVALIDATE`.
    CachedCleanInvalidate,
}

/// Outcome returned from offloaded eager VMO commit, always returning ownership of all `vmos` so
/// the main thread can pass them to `MemoryAllocator::delete` on any error, cancellation, or
/// server shutdown.
#[derive(Debug)]
pub struct VmoCommitOutcome {
    pub vmos: Vec<zx::Vmo>,
    pub result: Result<(), zx::Status>,
}

/// RAII cancellation token for an offloaded eager VMO commit.
///
/// Dropping this token signals the worker pool to skip remaining work for the batch without
/// cancelling the main-thread continuation that returns all `zx::Vmo` handles to
/// `MemoryAllocator::delete`. Callers MUST retain this token for as long as the commit should
/// proceed; dropping it immediately (e.g. `let (rx, _) = ...`) cancels the batch.
#[must_use = "dropping VmoCommitCancel immediately signals cancellation for the submitted batch"]
#[derive(Debug)]
pub struct VmoCommitCancel(Option<Arc<AtomicBool>>);

impl VmoCommitCancel {
    /// Creates a linked `(VmoCommitCancel, Arc<AtomicBool>)` pair whose flag flips to `true`
    /// when the returned token is dropped.
    pub(crate) fn new_pair() -> (Self, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        (Self(Some(Arc::clone(&flag))), flag)
    }

    /// Creates a detached no-op cancel token for immediately completed/rejected submissions.
    pub(crate) fn noop() -> Self {
        Self(None)
    }
}

impl Drop for VmoCommitCancel {
    fn drop(&mut self) {
        if let Some(flag) = &self.0 {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

/// Eagerly commits (and prepares cache state for) a single newly allocated parent VMO of size
/// `size_bytes`.
fn commit_single_vmo(
    vmo: &zx::Vmo,
    size_bytes: u64,
    mode: VmoCommitMode,
) -> Result<(), zx::Status> {
    let write_combining = mode == VmoCommitMode::WriteCombining;
    fuchsia_trace::duration!(
        c"gfx",
        c"VmoZeroingPool::EagerCommit",
        "size_bytes" => size_bytes,
        "write_combining" => write_combining
    );
    match mode {
        VmoCommitMode::WriteCombining => {
            // Use `WriteCombining` (Normal Non-Cacheable on arm64) rather than `Uncached`
            // (Strongly Ordered) to avoid alignment faults if a mapping is ever accessed
            // unaligned. Set cache policy before creating any child slices; Zircon's
            // `ZX_VMO_OP_COMMIT` then zeroes each page via the cached physmap and immediately
            // cleans+invalidates it to PoC (`dc civac` + `dsb sy` on arm64).
            vmo.set_cache_policy(zx::CachePolicy::WriteCombining)
                .and_then(|()| vmo.op_range(zx::VmoOp::COMMIT, 0, size_bytes))
        }
        VmoCommitMode::CachedCleanInvalidate => {
            // Fallback before Zircon allows `ZX_VMO_CHILD_SLICE` on non-contiguous non-cached
            // VMOs: eagerly commit and clean+invalidate on the worker thread so page allocation,
            // zeroing, and dirty-line writeback stay off the render thread.
            vmo.op_range(zx::VmoOp::COMMIT, 0, size_bytes)
                .and_then(|()| vmo.op_range(zx::VmoOp::CACHE_CLEAN_INVALIDATE, 0, size_bytes))
        }
    }
}

/// Synchronously commits (and prepares cache state for) a batch of parent VMOs on the calling
/// thread. Used by unit tests and synchronous test hosts.
///
/// Always returns all `vmos` in `VmoCommitOutcome` (including on error or cancellation) so the
/// main thread can return every VMO to `MemoryAllocator::delete`.
#[cfg(test)]
pub(crate) fn commit_vmo_batch(
    vmos: Vec<zx::Vmo>,
    size_bytes: u64,
    mode: VmoCommitMode,
    canceled: &AtomicBool,
) -> VmoCommitOutcome {
    if canceled.load(Ordering::Relaxed) {
        return VmoCommitOutcome { vmos, result: Err(zx::Status::CANCELED) };
    }
    if size_bytes > 0 {
        for vmo in &vmos {
            if canceled.load(Ordering::Relaxed) {
                return VmoCommitOutcome { vmos, result: Err(zx::Status::CANCELED) };
            }
            if let Err(err) = commit_single_vmo(vmo, size_bytes, mode) {
                return VmoCommitOutcome { vmos, result: Err(err) };
            }
        }
    }
    VmoCommitOutcome { vmos, result: Ok(()) }
}

struct BatchSlots {
    vmos: Vec<Option<zx::Vmo>>,
    remaining: usize,
    first_error: Option<zx::Status>,
    reply: Option<oneshot::Sender<VmoCommitOutcome>>,
}

/// Coordinates parallel per-VMO work items belonging to a single collection allocation,
/// reassembling all `zx::Vmo` handles in their original index order before replying.
struct BatchCoordinator {
    slots: Mutex<BatchSlots>,
    has_error: AtomicBool,
    canceled: Arc<AtomicBool>,
    size_bytes: u64,
    mode: VmoCommitMode,
}

impl BatchCoordinator {
    fn new(
        count: usize,
        size_bytes: u64,
        mode: VmoCommitMode,
        canceled: Arc<AtomicBool>,
        reply: oneshot::Sender<VmoCommitOutcome>,
    ) -> Self {
        let mut vmos = Vec::with_capacity(count);
        vmos.resize_with(count, || None);
        Self {
            slots: Mutex::new(BatchSlots {
                vmos,
                remaining: count,
                first_error: None,
                reply: Some(reply),
            }),
            has_error: AtomicBool::new(false),
            canceled,
            size_bytes,
            mode,
        }
    }

    fn complete_one(&self, index: usize, vmo: zx::Vmo, res: Result<(), zx::Status>) {
        if res.is_err() {
            self.has_error.store(true, Ordering::Relaxed);
        }
        let final_send = {
            let mut guard = self.slots.lock();
            guard.vmos[index] = Some(vmo);
            if let Err(err) = res {
                guard.first_error.get_or_insert(err);
            }
            guard.remaining -= 1;
            if guard.remaining == 0 {
                let vmos: Vec<zx::Vmo> =
                    guard.vmos.drain(..).map(|v| v.expect("all batch slots populated")).collect();
                let result = match guard.first_error {
                    Some(err) => Err(err),
                    None => Ok(()),
                };
                let reply = guard.reply.take().expect("reply sent once");
                Some((reply, VmoCommitOutcome { vmos, result }))
            } else {
                None
            }
        };
        if let Some((reply, outcome)) = final_send {
            let _ = reply.send(outcome);
        }
    }
}

struct VmoWorkItem {
    index: usize,
    vmo: zx::Vmo,
    batch: Arc<BatchCoordinator>,
}

struct VmoZeroingQueue {
    jobs: VecDeque<VmoWorkItem>,
    workers: Vec<std::thread::JoinHandle<()>>,
    idle_workers: usize,
    /// Number of workers reserved/spawning that have not yet entered the worker loop under `lock`.
    /// Prevents back-to-back submits during worker startup (including sync `set_thread_role` IPC)
    /// from over-spawning threads up to `max_workers`.
    starting_workers: usize,
    shutdown: bool,
    #[cfg(test)]
    worker_gate_paused: bool,
}

/// Lazily-spawned, bounded thread pool for offloading eager `ZX_VMO_OP_COMMIT` (and
/// `WriteCombining` or `ZX_VMO_OP_CACHE_CLEAN_INVALIDATE`) off the single-threaded sysmem event
/// loop.
///
/// Worker threads are spawned lazily on the first non-empty [`VmoZeroingPool::submit`] call
/// (scaling up with demand up to `max_workers`), so server instances that never eager-commit
/// spawn zero threads. Multi-VMO batches are fanned out across workers (one work item per VMO) so
/// a single multi-buffer collection can parallelize zeroing and cache maintenance across up to
/// `min(buffer_count, max_workers)` threads.
///
/// Threading invariant: worker threads only operate on owned `zx::Vmo` handles, `size_bytes`,
/// `mode`, and `canceled`, and always return every `zx::Vmo` in `VmoCommitOutcome` (including on
/// error, cancellation, or `shutdown()`) so the main thread can return them to
/// `MemoryAllocator::delete`.
pub(crate) struct VmoZeroingPool {
    state: Arc<(Mutex<VmoZeroingQueue>, Condvar)>,
    shutdown_flag: Arc<AtomicBool>,
    max_workers: usize,
    thread_role: Option<&'static str>,
}

impl VmoZeroingPool {
    /// Creates a new lazily-spawned worker pool with at most `worker_count` workers, clamped to
    /// `[1, num_cpus]`.
    ///
    /// No OS threads are spawned until the first non-empty [`VmoZeroingPool::submit`] call. If
    /// `thread_role` is `Some`, each worker applies that scheduler role on startup.
    pub(crate) fn new(worker_count: usize, thread_role: Option<&'static str>) -> Self {
        let num_cpus = (zx::system_get_num_cpus() as usize).max(1);
        let max_workers = worker_count.clamp(1, num_cpus);
        Self::new_with_worker_count(max_workers, thread_role)
    }

    fn new_with_worker_count(max_workers: usize, thread_role: Option<&'static str>) -> Self {
        let state = Arc::new((
            Mutex::new(VmoZeroingQueue {
                jobs: VecDeque::new(),
                workers: Vec::new(),
                idle_workers: 0,
                starting_workers: 0,
                shutdown: false,
                #[cfg(test)]
                worker_gate_paused: false,
            }),
            Condvar::new(),
        ));
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        Self { state, shutdown_flag, max_workers, thread_role }
    }

    #[cfg(test)]
    pub(crate) fn new_with_worker_count_for_testing(
        max_workers: usize,
        thread_role: Option<&'static str>,
    ) -> Self {
        Self::new_with_worker_count(max_workers, thread_role)
    }

    #[cfg(test)]
    pub(crate) fn max_workers(&self) -> usize {
        self.max_workers
    }

    #[cfg(test)]
    fn spawned_worker_count(&self) -> usize {
        self.state.0.lock().workers.len()
    }

    #[cfg(test)]
    fn set_worker_gate_paused(&self, paused: bool) {
        let (lock, cvar) = &*self.state;
        {
            let mut guard = lock.lock();
            guard.worker_gate_paused = paused;
        }
        if !paused {
            cvar.notify_all();
        }
    }

    fn worker_loop(
        index: usize,
        thread_role: Option<&'static str>,
        state: Arc<(Mutex<VmoZeroingQueue>, Condvar)>,
        shutdown_flag: Arc<AtomicBool>,
    ) {
        if let Some(role) = thread_role {
            if let Err(err) = set_thread_role(role) {
                log::warn!("failed to set {role} role on vmo zeroing worker {index}: {err}");
            }
        }
        let (lock, cvar) = &*state;
        let mut first_entry = true;
        loop {
            let item = {
                let mut guard = lock.lock();
                if first_entry {
                    guard.starting_workers -= 1;
                    first_entry = false;
                }
                guard.idle_workers += 1;
                loop {
                    if guard.shutdown {
                        guard.idle_workers -= 1;
                        return;
                    }
                    #[cfg(test)]
                    let paused = guard.worker_gate_paused;
                    #[cfg(not(test))]
                    let paused = false;
                    if !guard.jobs.is_empty() && !paused {
                        break;
                    }
                    cvar.wait(&mut guard);
                }
                guard.idle_workers -= 1;
                guard.jobs.pop_front().expect("jobs non-empty when not shutting down")
            };
            let res = if item.batch.canceled.load(Ordering::Relaxed)
                || shutdown_flag.load(Ordering::Relaxed)
            {
                Err(zx::Status::CANCELED)
            } else if item.batch.has_error.load(Ordering::Relaxed) {
                // Another VMO in this batch already failed; skip committing this VMO and return it
                // cleanly to the batch coordinator so the main thread deletes all VMOs.
                // Return `Ok(())` rather than `Err(CANCELED)` so we never overwrite `first_error`
                // if this worker acquires `slots` before the failing worker; this cannot cause the
                // batch to finish as `Ok(())` because `remaining` stays non-zero until the failing
                // worker records `first_error` in `complete_one()`.
                Ok(())
            } else {
                commit_single_vmo(&item.vmo, item.batch.size_bytes, item.batch.mode)
            };
            item.batch.complete_one(item.index, item.vmo, res);
        }
    }

    /// Submits a batch of `vmos` (each committed over `0..size_bytes` using `mode`) to the worker
    /// pool, returning a `oneshot::Receiver` that resolves with all `vmos` in their original
    /// index order and an RAII [`VmoCommitCancel`] token.
    ///
    /// Empty or zero-size batches complete immediately without spawning workers or mutating any
    /// VMO. Submissions after [`VmoZeroingPool::shutdown`] complete immediately with
    /// `Err(zx::Status::CANCELED)` and all `vmos` intact.
    pub(crate) fn submit(
        &self,
        vmos: Vec<zx::Vmo>,
        size_bytes: u64,
        mode: VmoCommitMode,
    ) -> (oneshot::Receiver<VmoCommitOutcome>, VmoCommitCancel) {
        let (reply, rx) = oneshot::channel();
        let count = vmos.len();
        if count == 0 || size_bytes == 0 {
            let _ = reply.send(VmoCommitOutcome { vmos, result: Ok(()) });
            return (rx, VmoCommitCancel::noop());
        }
        if self.shutdown_flag.load(Ordering::Relaxed) {
            let _ = reply.send(VmoCommitOutcome { vmos, result: Err(zx::Status::CANCELED) });
            return (rx, VmoCommitCancel::noop());
        }
        let (cancel, canceled) = VmoCommitCancel::new_pair();
        let batch = Arc::new(BatchCoordinator::new(count, size_bytes, mode, canceled, reply));
        let (lock, cvar) = &*self.state;
        let (wake_count, notify_all, start_idx, needed) = {
            let mut guard = lock.lock();
            // `shutdown(&mut self)` cannot execute concurrently with `submit(&self)`, and
            // post-shutdown submissions already returned above via `shutdown_flag`.
            debug_assert!(!guard.shutdown);
            guard.jobs.reserve(count);
            for (index, vmo) in vmos.into_iter().enumerate() {
                guard.jobs.push_back(VmoWorkItem { index, vmo, batch: Arc::clone(&batch) });
            }
            let total_workers = guard.workers.len() + guard.starting_workers;
            let needed = guard
                .jobs
                .len()
                .saturating_sub(guard.idle_workers + guard.starting_workers)
                .min(self.max_workers.saturating_sub(total_workers));
            guard.starting_workers += needed;
            let idle = guard.idle_workers;
            let (wake_count, notify_all) = if count < idle { (count, false) } else { (idle, true) };
            (wake_count, notify_all, total_workers, needed)
        };
        if notify_all {
            if wake_count > 0 {
                cvar.notify_all();
            }
        } else {
            for _ in 0..wake_count {
                cvar.notify_one();
            }
        }
        if needed > 0 {
            let mut new_handles = Vec::with_capacity(needed);
            let mut failed_spawns = 0usize;
            for offset in 0..needed {
                let worker_idx = start_idx + offset;
                let state_clone = Arc::clone(&self.state);
                let shutdown_clone = Arc::clone(&self.shutdown_flag);
                let thread_role = self.thread_role;
                match std::thread::Builder::new()
                    .name(format!("sysmem-vmo-zeroing-{worker_idx}"))
                    .spawn(move || {
                        Self::worker_loop(worker_idx, thread_role, state_clone, shutdown_clone);
                    }) {
                    Ok(handle) => new_handles.push(handle),
                    Err(err) => {
                        failed_spawns = needed - offset;
                        log::warn!("failed to spawn sysmem-vmo-zeroing-{worker_idx} worker: {err}");
                        break;
                    }
                }
            }
            let mut guard = lock.lock();
            if failed_spawns > 0 {
                guard.starting_workers -= failed_spawns;
            }
            guard.workers.extend(new_handles);
            assert!(!guard.workers.is_empty(), "failed to spawn initial sysmem vmo zeroing worker");
        }
        (rx, cancel)
    }

    pub(crate) fn shutdown(&mut self) {
        self.shutdown_flag.store(true, Ordering::Relaxed);
        let (lock, cvar) = &*self.state;
        let (remaining_items, workers) = {
            let mut guard = lock.lock();
            guard.shutdown = true;
            (std::mem::take(&mut guard.jobs), std::mem::take(&mut guard.workers))
        };
        cvar.notify_all();
        // Complete all unstarted queued items with `CANCELED` so their batches return every VMO
        // once any in-flight sibling items on worker threads finish.
        for item in remaining_items {
            item.batch.complete_one(item.index, item.vmo, Err(zx::Status::CANCELED));
        }
        // Join workers strictly outside the queue lock so workers can observe `guard.shutdown`.
        for handle in workers {
            let _ = handle.join();
        }
    }
}

impl Drop for VmoZeroingPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    async fn vmo_zeroing_pool_commits_fans_out_cancels_and_shuts_down() {
        let page_size = u64::from(zx::system_get_page_size());
        let mut pool = VmoZeroingPool::new(DEFAULT_VMO_ZEROING_WORKERS, /*thread_role=*/ None);

        // 1. Multi-VMO batch fans out across workers, commits all pages, and preserves VMO order.
        let vmos: Vec<zx::Vmo> = (0..6).map(|_| zx::Vmo::create(page_size).unwrap()).collect();
        let expected_koids: Vec<zx::Koid> = vmos.iter().map(|v| v.koid().unwrap()).collect();
        let (rx, _cancel) = pool.submit(vmos, page_size, VmoCommitMode::WriteCombining);
        let outcome = rx.await.unwrap();
        assert_eq!(outcome.result, Ok(()));
        assert_eq!(outcome.vmos.len(), 6);
        let actual_koids: Vec<zx::Koid> = outcome.vmos.iter().map(|v| v.koid().unwrap()).collect();
        assert_eq!(actual_koids, expected_koids);
        for vmo in &outcome.vmos {
            let info = vmo.info().unwrap();
            assert_eq!(info.cache_policy(), zx::CachePolicy::WriteCombining);
            assert_eq!(info.populated_bytes, page_size);
        }

        // 2. Empty and zero-size batches succeed immediately and return all VMOs untouched.
        let (empty_rx, _empty_cancel) =
            pool.submit(Vec::new(), page_size, VmoCommitMode::WriteCombining);
        let empty_outcome = empty_rx.await.unwrap();
        assert_eq!(empty_outcome.result, Ok(()));
        assert!(empty_outcome.vmos.is_empty());

        let zero_vmo = zx::Vmo::create(page_size).unwrap();
        let (zero_rx, _zero_cancel) = pool.submit(vec![zero_vmo], 0, VmoCommitMode::WriteCombining);
        let zero_outcome = zero_rx.await.unwrap();
        assert_eq!(zero_outcome.result, Ok(()));
        assert_eq!(zero_outcome.vmos.len(), 1);
        let zero_info = zero_outcome.vmos[0].info().unwrap();
        assert_eq!(zero_info.populated_bytes, 0);
        assert_eq!(zero_info.cache_policy(), zx::CachePolicy::Cached);

        // 3. Dropping `VmoCommitCancel` signals cancellation on its paired flag.
        let (cancel_token, canceled_flag) = VmoCommitCancel::new_pair();
        assert!(!canceled_flag.load(Ordering::Relaxed));
        drop(cancel_token);
        assert!(canceled_flag.load(Ordering::Relaxed));

        // 4. Shutdown joins workers cleanly, and submitting after shutdown returns CANCELED
        //    with all VMOs intact.
        pool.shutdown();
        let vmo3 = zx::Vmo::create(page_size).unwrap();
        let (rx3, _cancel3) = pool.submit(vec![vmo3], page_size, VmoCommitMode::WriteCombining);
        let outcome3 = rx3.await.unwrap();
        assert_eq!(outcome3.result, Err(zx::Status::CANCELED));
        assert_eq!(outcome3.vmos.len(), 1);
        assert_eq!(outcome3.vmos[0].info().unwrap().populated_bytes, 0);
    }

    #[fuchsia::test]
    async fn vmo_zeroing_pool_partial_error_returns_all_vmos() {
        let page_size = u64::from(zx::system_get_page_size());
        let pool = VmoZeroingPool::new_with_worker_count(2, /*thread_role=*/ None);

        // Create 4 VMOs; pre-slice index 1 so `set_cache_policy(WriteCombining)` fails with
        // `BAD_STATE`, while siblings succeed or skip. All 4 VMOs must be returned in order.
        let vmos: Vec<zx::Vmo> = (0..4).map(|_| zx::Vmo::create(page_size).unwrap()).collect();
        let expected_koids: Vec<zx::Koid> = vmos.iter().map(|v| v.koid().unwrap()).collect();
        let _child = vmos[1].create_child(zx::VmoChildOptions::SLICE, 0, page_size).unwrap();

        let (rx, _cancel) = pool.submit(vmos, page_size, VmoCommitMode::WriteCombining);
        let outcome = rx.await.unwrap();
        assert_eq!(outcome.result, Err(zx::Status::BAD_STATE));
        let actual_koids: Vec<zx::Koid> = outcome.vmos.iter().map(|v| v.koid().unwrap()).collect();
        assert_eq!(actual_koids, expected_koids);

        // 1-worker case with index 0 failing (`BAD_STATE`): verify `has_error` causes sibling
        // VMOs `1..` to be skipped (keeping `populated_bytes == 0` and `Cached`).
        let single_pool = VmoZeroingPool::new_with_worker_count(1, /*thread_role=*/ None);
        let vmos2: Vec<zx::Vmo> = (0..3).map(|_| zx::Vmo::create(page_size).unwrap()).collect();
        let expected_koids2: Vec<zx::Koid> = vmos2.iter().map(|v| v.koid().unwrap()).collect();
        let _child0 = vmos2[0].create_child(zx::VmoChildOptions::SLICE, 0, page_size).unwrap();
        let (rx2, _cancel2) = single_pool.submit(vmos2, page_size, VmoCommitMode::WriteCombining);
        let outcome2 = rx2.await.unwrap();
        assert_eq!(outcome2.result, Err(zx::Status::BAD_STATE));
        let actual_koids2: Vec<zx::Koid> =
            outcome2.vmos.iter().map(|v| v.koid().unwrap()).collect();
        assert_eq!(actual_koids2, expected_koids2);
        for vmo in &outcome2.vmos[1..] {
            let info = vmo.info().unwrap();
            assert_eq!(info.populated_bytes, 0);
            assert_eq!(info.cache_policy(), zx::CachePolicy::Cached);
        }
    }

    #[fuchsia::test]
    async fn vmo_zeroing_pool_lazy_spawns_workers_on_first_non_empty_submit() {
        let page_size = u64::from(zx::system_get_page_size());
        let mut pool = VmoZeroingPool::new_with_worker_count(4, /*thread_role=*/ None);
        assert_eq!(pool.spawned_worker_count(), 0);

        // Empty and zero-size batches must not spawn any worker threads.
        let (empty_rx, _c1) = pool.submit(Vec::new(), page_size, VmoCommitMode::WriteCombining);
        assert_eq!(empty_rx.await.unwrap().result, Ok(()));
        assert_eq!(pool.spawned_worker_count(), 0);

        let zero_vmo = zx::Vmo::create(page_size).unwrap();
        let (zero_rx, _c2) = pool.submit(vec![zero_vmo], 0, VmoCommitMode::WriteCombining);
        assert_eq!(zero_rx.await.unwrap().result, Ok(()));
        assert_eq!(pool.spawned_worker_count(), 0);

        // First 1-VMO non-empty batch spawns 1 worker.
        let vmo = zx::Vmo::create(page_size).unwrap();
        let (rx, _c3) = pool.submit(vec![vmo], page_size, VmoCommitMode::WriteCombining);
        assert_eq!(rx.await.unwrap().result, Ok(()));
        assert_eq!(pool.spawned_worker_count(), 1);
        assert_eq!(pool.state.0.lock().starting_workers, 0);

        pool.shutdown();
        assert_eq!(pool.spawned_worker_count(), 0);
    }

    #[fuchsia::test]
    async fn vmo_zeroing_pool_queued_cancel_and_queued_shutdown_are_deterministic() {
        let page_size = u64::from(zx::system_get_page_size());

        // 1. Drop `VmoCommitCancel` while items are deterministically queued behind the worker
        //    gate; releasing the worker must observe `item.batch.canceled` and return all VMOs
        //    untouched in original order with `Err(CANCELED)`.
        {
            let pool = VmoZeroingPool::new_with_worker_count(1, /*thread_role=*/ None);
            pool.set_worker_gate_paused(true);
            let vmos: Vec<zx::Vmo> = (0..3).map(|_| zx::Vmo::create(page_size).unwrap()).collect();
            let expected_koids: Vec<zx::Koid> = vmos.iter().map(|v| v.koid().unwrap()).collect();
            let (rx, cancel) = pool.submit(vmos, page_size, VmoCommitMode::WriteCombining);
            drop(cancel);
            pool.set_worker_gate_paused(false);
            let outcome = rx.await.unwrap();
            assert_eq!(outcome.result, Err(zx::Status::CANCELED));
            let actual_koids: Vec<zx::Koid> =
                outcome.vmos.iter().map(|v| v.koid().unwrap()).collect();
            assert_eq!(actual_koids, expected_koids);
            for vmo in &outcome.vmos {
                let info = vmo.info().unwrap();
                assert_eq!(info.cache_policy(), zx::CachePolicy::Cached);
                assert_eq!(info.populated_bytes, 0);
            }
        }

        // 2. Call `shutdown()` with items deterministically queued (0 workers); `shutdown()` must
        //    drain queued items with `Err(CANCELED)` and leave all VMOs untouched.
        {
            let mut pool = VmoZeroingPool::new_with_worker_count(0, /*thread_role=*/ None);
            let vmos: Vec<zx::Vmo> = (0..3).map(|_| zx::Vmo::create(page_size).unwrap()).collect();
            let expected_koids: Vec<zx::Koid> = vmos.iter().map(|v| v.koid().unwrap()).collect();
            let (mut rx, _cancel) = pool.submit(vmos, page_size, VmoCommitMode::WriteCombining);
            pool.shutdown();
            let outcome = rx
                .try_recv()
                .expect("sender must not be dropped")
                .expect("shutdown must drain queued items synchronously");
            assert_eq!(outcome.result, Err(zx::Status::CANCELED));
            let actual_koids: Vec<zx::Koid> =
                outcome.vmos.iter().map(|v| v.koid().unwrap()).collect();
            assert_eq!(actual_koids, expected_koids);
            for vmo in &outcome.vmos {
                let info = vmo.info().unwrap();
                assert_eq!(info.cache_policy(), zx::CachePolicy::Cached);
                assert_eq!(info.populated_bytes, 0);
            }
        }
    }

    #[fuchsia::test]
    async fn vmo_zeroing_pool_shutdown_mid_batch_populates_rx_with_all_vmos_in_order() {
        let page_size = u64::from(zx::system_get_page_size());
        let vmo_size = page_size * 16;
        let mut pool = VmoZeroingPool::new_with_worker_count(1, /*thread_role=*/ None);

        let vmos: Vec<zx::Vmo> = (0..8).map(|_| zx::Vmo::create(vmo_size).unwrap()).collect();
        let expected_koids: Vec<zx::Koid> = vmos.iter().map(|v| v.koid().unwrap()).collect();
        let (mut rx, _cancel) = pool.submit(vmos, vmo_size, VmoCommitMode::WriteCombining);

        // Immediately shut down while items are queued / in flight. Once `shutdown()` returns,
        // `rx.try_recv()` must already hold `Ok(Some(outcome))` with all 8 VMOs in original order.
        pool.shutdown();
        let outcome = rx
            .try_recv()
            .expect("sender must not be dropped")
            .expect("shutdown must populate rx synchronously before returning");
        assert_eq!(outcome.vmos.len(), 8);
        let actual_koids: Vec<zx::Koid> = outcome.vmos.iter().map(|v| v.koid().unwrap()).collect();
        assert_eq!(actual_koids, expected_koids);
        match outcome.result {
            Err(zx::Status::CANCELED) => {}
            Ok(()) => {
                for vmo in &outcome.vmos {
                    let info = vmo.info().unwrap();
                    assert_eq!(info.cache_policy(), zx::CachePolicy::WriteCombining);
                    assert_eq!(info.populated_bytes, vmo_size);
                }
            }
            other => panic!("unexpected mid-batch shutdown result: {other:?}"),
        }
    }

    #[fuchsia::test]
    fn commit_vmo_batch_cached_fallback_and_cancellation() {
        let page_size = u64::from(zx::system_get_page_size());
        let canceled = AtomicBool::new(false);

        // CachedCleanInvalidate fallback commits pages while keeping Cached policy.
        let vmo = zx::Vmo::create(page_size).unwrap();
        let outcome =
            commit_vmo_batch(vec![vmo], page_size, VmoCommitMode::CachedCleanInvalidate, &canceled);
        assert_eq!(outcome.result, Ok(()));
        assert_eq!(outcome.vmos.len(), 1);
        let info = outcome.vmos[0].info().unwrap();
        assert_eq!(info.cache_policy(), zx::CachePolicy::Cached);
        assert_eq!(info.populated_bytes, page_size);

        // Pre-canceled batch (including size_bytes == 0) returns all VMOs untouched.
        canceled.store(true, Ordering::Relaxed);
        let vmo2 = zx::Vmo::create(page_size).unwrap();
        let outcome2 =
            commit_vmo_batch(vec![vmo2], page_size, VmoCommitMode::WriteCombining, &canceled);
        assert_eq!(outcome2.result, Err(zx::Status::CANCELED));
        assert_eq!(outcome2.vmos.len(), 1);
        let info2 = outcome2.vmos[0].info().unwrap();
        assert_eq!(info2.cache_policy(), zx::CachePolicy::Cached);
        assert_eq!(info2.populated_bytes, 0);

        let vmo3 = zx::Vmo::create(page_size).unwrap();
        let outcome3 = commit_vmo_batch(vec![vmo3], 0, VmoCommitMode::WriteCombining, &canceled);
        assert_eq!(outcome3.result, Err(zx::Status::CANCELED));
        assert_eq!(outcome3.vmos.len(), 1);
    }
}
