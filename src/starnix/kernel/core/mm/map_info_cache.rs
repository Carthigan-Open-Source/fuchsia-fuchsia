// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::task::CurrentTask;
use memory_pinning::ShadowProcess;
use page_buf::PageBuf;
use starnix_logging::CATEGORY_STARNIX_MM;
use starnix_sync::{LockDepMutex, MapInfoCacheBufLock};
use starnix_uapi::errors::Errno;
use starnix_uapi::from_status_like_fdio;
use std::mem::MaybeUninit;
use std::sync::Arc;

/// A singleton cache that can be used to share pinned pages across all map info queries. These
/// queries often generate lock contention in Zircon on Starnix's shared address space when the
/// buffer pages are faulted in. This type holds a long-running allocation in pinned memory to
/// get reduced Zircon VmAspace lock contention in exchange for some extra memory usage and
/// potential lock contention for /proc/pid/status and related files. Luckily it seems that
/// in practice files like /proc/pid/status are not regularly accessed concurrently.
///
/// The pinned buffer serves queries until a large VMAR overflows it and populates `overflow_buf`.
/// Subsequent non-concurrent queries take `overflow_buf` and walk directly into it outside the
/// mutex, while concurrent callers that find `overflow_buf` taken fall back to the pinned buffer.
///
/// This trades pinning for fewer walks. A single large process can overflow the pinned buffer
/// soon after boot, after which nearly all queries, including those for VMARs that would fit in
/// the pinned buffer, use the unpinned `overflow_buf`. Its pages can be reclaimed or compressed
/// under memory pressure and faulted back in by a later walk, which the pinned buffer avoids.
/// The pinned buffer then mostly serves concurrent queries.
// TODO(https://fxbug.dev/593159018): If walks into unpinned `overflow_buf` pages show a cost
// under memory pressure, serve VMARs known to fit in `buf` from the pinned buffer, using the
// mapping count that `MemoryManager` has before the walk.
pub struct MapInfoCache {
    state: LockDepMutex<MapInfoCacheState, MapInfoCacheBufLock>,
    /// Number of entries that the pinned `buf` holds.
    pinned_len: usize,
}

struct MapInfoCacheState {
    buf: PageBuf<zx::MapInfo>,
    /// Pool of reusable heap buffers used to copy `zx::MapInfo` entries out of the shared
    /// pinned `buf` before releasing the `MapInfoCache` mutex.
    ///
    /// Holding the `MapInfoCache` mutex while callers iterate over `zx::MapInfo` entries and
    /// format `/proc/<pid>/{status,statm,smaps_rollup}` serializes all concurrent procfs
    /// readers behind a single global lock. Copying the slice into a pooled `Vec<zx::MapInfo>`
    /// allows dropping the mutex immediately after the `zx_object_get_info(ZX_INFO_VMAR_MAPS)`
    /// syscall while avoiding repeated multi-hundred-kilobyte `Vec` allocations.
    scratch_pool: Vec<Vec<zx::MapInfo>>,
    /// Reusable heap buffer retained once a VMAR overflows `buf`. Callers write into its spare
    /// capacity and keep its length at 0.
    ///
    /// When `overflow_buf` has capacity, `with_map_infos` takes it and queries the VMAR directly
    /// into it outside the mutex, avoiding repeated multi-walk heap allocations on large VMARs. A
    /// concurrent caller that finds `overflow_buf` taken (zero capacity) falls back to `buf`.
    overflow_buf: Vec<zx::MapInfo>,
    /// Capacity of the most recently kept `overflow_buf`, including while a caller has taken it.
    kept_capacity: usize,
}

/// Which buffer a `with_map_infos` call ended up walking into, for tracing.
#[derive(Clone, Copy)]
enum CallPath {
    /// The VMAR fit in the pinned `buf`.
    Pinned,
    /// The VMAR fit in the pinned `buf`, which was used because another caller held
    /// `overflow_buf`.
    PinnedBusy,
    /// The VMAR did not fit in the pinned `buf` and was walked again into a heap buffer.
    PinnedOverflow,
    /// The call took `overflow_buf`.
    OverflowBuf,
}

impl CallPath {
    fn as_str(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::PinnedBusy => "pinned_busy",
            Self::PinnedOverflow => "pinned_overflow",
            Self::OverflowBuf => "overflow_buf",
        }
    }
}

const ZIRCON_NAME: zx::Name = zx::Name::new_lossy("starnix_zx_map_info_cache");
const MAX_SCRATCH_POOL_LEN: usize = 4;
/// Largest `overflow_buf` capacity, in entries, that is kept between calls. This bounds the kept
/// allocation at about 2.4 MiB of address space (`zx::MapInfo` is 152 bytes). Only pages that a
/// walk has written are committed, so the resident cost is 152 bytes per mapping of the largest
/// VMAR walked into it (for example about 0.72 MiB for 5,000 mappings).
const MAX_KEPT_OVERFLOW_BUF_LEN: usize = 16_384;

impl MapInfoCache {
    pub fn get_or_init(current_task: &CurrentTask) -> Result<Option<Arc<Self>>, Errno> {
        let kernel = current_task.kernel();
        let num_cache_elements =
            kernel.features.cached_zx_map_info_bytes as usize / std::mem::size_of::<zx::MapInfo>();
        if num_cache_elements == 0 {
            return Ok(None);
        }
        kernel
            .expando
            .get_or_try_init(|| {
                let pinned_shadow_process = kernel.expando.get_or_try_init(|| {
                    ShadowProcess::new(ZIRCON_NAME)
                        .map(InfoCacheShadowProcess)
                        .map_err(|e| from_status_like_fdio!(e))
                })?;

                Self::new(&pinned_shadow_process.0, num_cache_elements)
            })
            .map(Some)
    }

    fn new(shadow_process: &ShadowProcess, num_cache_elements: usize) -> Result<Self, Errno> {
        let buf = PageBuf::new_with_extra_vmar(num_cache_elements, shadow_process.vmar())
            .map_err(|e| from_status_like_fdio!(e))?;
        buf.set_name(&ZIRCON_NAME);
        let pinned_len = buf.len();

        Ok(Self {
            state: MapInfoCacheState {
                buf,
                scratch_pool: Vec::new(),
                overflow_buf: Vec::new(),
                kept_capacity: 0,
            }
            .into(),
            pinned_len,
        })
    }

    /// Queries `vmar` into `buf`, tracing the query as a slice that covers only the syscall.
    fn walk<'a>(
        &self,
        vmar: &zx::Vmar,
        buf: &'a mut [MaybeUninit<zx::MapInfo>],
        buf_kind: &'static str,
    ) -> Result<(&'a mut [zx::MapInfo], &'a mut [MaybeUninit<zx::MapInfo>], usize), zx::Status>
    {
        fuchsia_trace::duration!(
            CATEGORY_STARNIX_MM,
            "MapInfoCache::walk",
            "buf" => buf_kind,
            "capacity" => buf.len() as u64
        );
        vmar.maps(buf)
    }

    /// Records the outcome of a `with_map_infos` call that walked `mappings` entries.
    fn record_result(&self, path: CallPath, mappings: usize, walks: u64) {
        fuchsia_trace::instant!(
            CATEGORY_STARNIX_MM,
            "MapInfoCache::result",
            fuchsia_trace::Scope::Thread,
            "path" => path.as_str(),
            "mappings" => mappings as u64,
            "walks" => walks,
            "pinned_capacity" => self.pinned_len as u64
        );
    }

    pub fn with_map_infos<R>(
        &self,
        vmar: &zx::Vmar,
        op: impl FnOnce(Result<&[zx::MapInfo], zx::Status>) -> R,
    ) -> R {
        fuchsia_trace::duration!(CATEGORY_STARNIX_MM, "MapInfoCache::with_map_infos");
        let mut state = self.state.lock();
        if state.overflow_buf.capacity() > 0 {
            let overflow_buf = std::mem::take(&mut state.overflow_buf);
            drop(state);
            return self.with_overflow_buf(vmar, overflow_buf, CallPath::OverflowBuf, 0, op);
        }
        // A kept `overflow_buf` only has no capacity while another caller has taken it.
        let busy = state.kept_capacity > 0;
        let mut scratch = state.scratch_pool.pop().unwrap_or_default();
        let avail = match self.walk(vmar, state.buf.as_mut(), "pinned") {
            Ok((maps, _, avail)) if maps.len() == avail => {
                self.record_result(
                    if busy { CallPath::PinnedBusy } else { CallPath::Pinned },
                    avail,
                    1,
                );
                scratch.clear();
                scratch.extend_from_slice(maps);
                drop(state);
                let res = op(Ok(&scratch));
                let mut state = self.state.lock();
                if state.scratch_pool.len() < MAX_SCRATCH_POOL_LEN {
                    state.scratch_pool.push(scratch);
                }
                return res;
            }
            Err(e) => {
                if state.scratch_pool.len() < MAX_SCRATCH_POOL_LEN && scratch.capacity() > 0 {
                    state.scratch_pool.push(scratch);
                }
                drop(state);
                return op(Err(e));
            }

            // The call succeeded but the buffer wasn't big enough, fall back to a heap buffer.
            Ok((_, _, avail)) => {
                if state.scratch_pool.len() < MAX_SCRATCH_POOL_LEN && scratch.capacity() > 0 {
                    state.scratch_pool.push(scratch);
                }
                avail
            }
        };
        // No need to hold this lock while we're using the heap instead.
        drop(state);

        let buf = self.grow_overflow_buf(Vec::new(), avail);
        self.with_overflow_buf(vmar, buf, CallPath::PinnedOverflow, 1, op)
    }

    /// Walks `vmar` into the spare capacity of `buf`, growing `buf` until it holds every mapping,
    /// and calls `op` on the result. Afterwards the buffer is offered to `keep_overflow_buf`.
    /// `path` and `walks` (the number of walks already made) describe the call for tracing.
    fn with_overflow_buf<R>(
        &self,
        vmar: &zx::Vmar,
        mut buf: Vec<zx::MapInfo>,
        path: CallPath,
        mut walks: u64,
        op: impl FnOnce(Result<&[zx::MapInfo], zx::Status>) -> R,
    ) -> R {
        let res = loop {
            walks += 1;
            match self.walk(vmar, buf.spare_capacity_mut(), "heap") {
                Ok((maps, _, avail)) if maps.len() == avail => {
                    self.record_result(path, avail, walks);
                    break op(Ok(maps));
                }
                // The VMAR has more mappings than `buf` holds. Retry with a larger buffer.
                Ok((_, _, avail)) => buf = self.grow_overflow_buf(buf, avail),
                Err(e) => break op(Err(e)),
            }
        };
        self.keep_overflow_buf(buf);
        res
    }

    /// Replaces `buf` with an empty buffer for `avail` mappings plus headroom for mappings added
    /// before the next walk, such as lazy post-fork mappings being materialized. The headroom
    /// never pushes a VMAR that fits within `MAX_KEPT_OVERFLOW_BUF_LEN` past it.
    fn grow_overflow_buf(&self, buf: Vec<zx::MapInfo>, avail: usize) -> Vec<zx::MapInfo> {
        let with_headroom = avail + avail / 8 + 64;
        let new_cap = if avail <= MAX_KEPT_OVERFLOW_BUF_LEN {
            with_headroom.min(MAX_KEPT_OVERFLOW_BUF_LEN)
        } else {
            with_headroom
        };
        // Free the old buffer before allocating its replacement, or hand it back to the cache
        // when the replacement is too large to keep.
        if new_cap > MAX_KEPT_OVERFLOW_BUF_LEN {
            self.keep_overflow_buf(buf);
        } else {
            drop(buf);
        }
        Vec::with_capacity(new_cap)
    }

    /// Keeps `buf` as `overflow_buf` if it is within `MAX_KEPT_OVERFLOW_BUF_LEN` and larger than
    /// the buffer already kept.
    fn keep_overflow_buf(&self, mut buf: Vec<zx::MapInfo>) {
        debug_assert_eq!(buf.len(), 0);
        // Skip the lock for buffers that can't be kept, such as an unallocated `Vec::new()`.
        if buf.capacity() > 0 && buf.capacity() <= MAX_KEPT_OVERFLOW_BUF_LEN {
            let mut state = self.state.lock();
            if buf.capacity() > state.overflow_buf.capacity() {
                std::mem::swap(&mut state.overflow_buf, &mut buf);
                let kept_capacity = state.overflow_buf.capacity();
                // Emit the counter under the mutex so that samples from concurrent callers are
                // recorded in the order the kept capacity changed.
                if std::mem::replace(&mut state.kept_capacity, kept_capacity) != kept_capacity {
                    fuchsia_trace::counter!(
                        CATEGORY_STARNIX_MM,
                        "MapInfoCache",
                        0,
                        "kept_capacity_bytes"
                            => (kept_capacity * std::mem::size_of::<zx::MapInfo>()) as u64
                    );
                }
            }
        }
        // Whichever buffer is not kept is freed here, after the mutex is released.
        drop(buf);
    }
}

/// The memory pinning shadow process used for zx::MapInfo buffers.
///
/// Uses its own distinct shadow process so that it doesn't interfere with other uses of memory
/// pinning.
pub struct InfoCacheShadowProcess(ShadowProcess);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[fuchsia::test]
    async fn basic_test() {
        let shadow_process = ShadowProcess::new(zx::Name::new_lossy("testing123")).unwrap();
        let cache = MapInfoCache::new(&shadow_process, 100).unwrap();
        let maps_len = cache.with_map_infos(&shadow_process.vmar(), |maps| {
            let maps = maps.unwrap();
            assert_ne!(maps, &[]);
            maps.len()
        });
        assert!(maps_len > 0);
        let state = cache.state.lock();
        assert_eq!(state.scratch_pool.len(), 1);
        assert_eq!(state.overflow_buf.capacity(), 0);
    }

    /// Returns a cache whose pinned buffer holds a single page of entries, and a separate target
    /// process whose root VMAR has `extra_mappings` more mappings than it starts with. The cache's
    /// shadow process is returned too, since the pinned buffer is mapped into it.
    fn new_cache_and_target(extra_mappings: usize) -> (ShadowProcess, MapInfoCache, ShadowProcess) {
        let shadow_process = ShadowProcess::new(zx::Name::new_lossy("testing123")).unwrap();
        let cache = MapInfoCache::new(&shadow_process, 1).unwrap();
        let target = ShadowProcess::new(zx::Name::new_lossy("target")).unwrap();
        add_mappings(&target.vmar(), extra_mappings);
        (shadow_process, cache, target)
    }

    fn add_mappings(vmar: &zx::Vmar, count: usize) {
        let vmo_to_map = zx::Vmo::create(4096).unwrap();
        for _ in 0..count {
            vmar.map(0, &vmo_to_map, 0, 4096, zx::VmarFlags::PERM_READ).unwrap();
        }
    }

    /// Twice the number of entries in one page, so a VMAR with this many extra mappings overflows
    /// the single-page pinned buffer of `new_cache_and_target`.
    fn overflowing_mapping_count() -> usize {
        (zx::system_get_page_size() as usize / std::mem::size_of::<zx::MapInfo>()) * 2
    }

    /// Returns the length and base address of the slice that `with_map_infos` passes to `op`.
    fn read(cache: &MapInfoCache, vmar: &zx::Vmar) -> (usize, usize) {
        cache.with_map_infos(vmar, |maps| {
            let maps = maps.unwrap();
            (maps.len(), maps.as_ptr() as usize)
        })
    }

    fn kept_overflow_buf(cache: &MapInfoCache) -> (usize, usize) {
        let state = cache.state.lock();
        (state.overflow_buf.capacity(), state.overflow_buf.as_ptr() as usize)
    }

    #[fuchsia::test]
    async fn fall_back_to_heap_over_limit() {
        let (_shadow_process, cache, target) = new_cache_and_target(overflowing_mapping_count());
        let vmar = target.vmar();

        let (len, maps_base_addr) = read(&cache, &vmar);
        assert!(len >= overflowing_mapping_count());
        let cache_base_addr = cache.state.lock().buf.as_mut().as_ptr() as usize;
        assert_ne!(maps_base_addr, cache_base_addr, "map infos must not have been read into cache");

        // The heap buffer is kept, and the next read walks straight into it.
        let (_, kept_base_addr) = kept_overflow_buf(&cache);
        assert_eq!(maps_base_addr, kept_base_addr, "overflow buffer must have been kept");
        assert_eq!(read(&cache, &vmar), (len, kept_base_addr), "overflow buffer must be reused");
    }

    #[fuchsia::test]
    async fn overflow_buf_grows_when_vmar_outgrows_it() {
        let (_shadow_process, cache, target) = new_cache_and_target(overflowing_mapping_count());
        let vmar = target.vmar();
        let (len, _) = read(&cache, &vmar);
        let (kept_cap, _) = kept_overflow_buf(&cache);

        // Outgrow the kept buffer's headroom: the next read finds it too small, walks again into
        // a larger buffer, and keeps that one instead.
        let extra = kept_cap - len + 1;
        add_mappings(&vmar, extra);
        let (grown_len, _) = read(&cache, &vmar);
        assert_eq!(grown_len, len + extra);
        let (grown_cap, _) = kept_overflow_buf(&cache);
        assert!(grown_cap > kept_cap, "kept capacity {grown_cap} <= {kept_cap}");
        assert!(grown_cap <= MAX_KEPT_OVERFLOW_BUF_LEN);
    }

    #[fuchsia::test]
    async fn grow_overflow_buf_keeps_kept_buffers_within_cap() {
        let (_shadow_process, cache, _target) = new_cache_and_target(0);

        // Headroom never pushes a VMAR that fits within the cap past it.
        let near_cap = cache.grow_overflow_buf(Vec::new(), MAX_KEPT_OVERFLOW_BUF_LEN - 100);
        assert_eq!(near_cap.capacity(), MAX_KEPT_OVERFLOW_BUF_LEN);

        // An over-cap replacement won't be kept, so the buffer it replaces is handed back to the
        // cache rather than freed.
        let below_cap = Vec::with_capacity(4096);
        let below_cap_ptr = below_cap.as_ptr() as usize;
        let over_cap = cache.grow_overflow_buf(below_cap, MAX_KEPT_OVERFLOW_BUF_LEN + 1);
        assert!(over_cap.capacity() > MAX_KEPT_OVERFLOW_BUF_LEN);
        assert_eq!(kept_overflow_buf(&cache), (4096, below_cap_ptr));
    }

    #[fuchsia::test]
    async fn keep_overflow_buf_keeps_the_largest_buffer_within_cap() {
        let (_shadow_process, cache, _target) = new_cache_and_target(0);
        let kept = Vec::with_capacity(4096);
        let kept_ptr = kept.as_ptr() as usize;
        cache.keep_overflow_buf(kept);
        assert_eq!(kept_overflow_buf(&cache), (4096, kept_ptr));

        // Neither a smaller buffer, such as one a concurrent reader allocated while the kept one
        // was taken, nor an over-cap buffer replaces it.
        cache.keep_overflow_buf(Vec::with_capacity(1024));
        cache.keep_overflow_buf(Vec::with_capacity(MAX_KEPT_OVERFLOW_BUF_LEN + 1));
        assert_eq!(kept_overflow_buf(&cache), (4096, kept_ptr));
    }

    #[fuchsia::test]
    async fn overflow_buf_is_kept_when_walk_fails() {
        let (_shadow_process, cache, target) = new_cache_and_target(overflowing_mapping_count());
        let vmar = target.vmar();
        read(&cache, &vmar);
        let kept = kept_overflow_buf(&cache);
        assert!(kept.0 > 0);

        // A handle without ZX_RIGHT_INSPECT makes the walk into the taken buffer fail.
        let no_inspect = vmar.duplicate_handle(zx::Rights::NONE).unwrap();
        let status = cache.with_map_infos(&no_inspect, |maps| maps.unwrap_err());
        assert_eq!(status, zx::Status::ACCESS_DENIED);
        assert_eq!(kept_overflow_buf(&cache), kept);
    }

    /// Runs two `with_map_infos` calls on `vmar` whose callbacks overlap in time, and returns the
    /// length and base address of the slice that each callback saw.
    fn read_concurrently(cache: &MapInfoCache, vmar: &zx::Vmar) -> [(usize, usize); 2] {
        let barrier = Barrier::new(2);
        let read_at_barrier = || {
            cache.with_map_infos(vmar, |maps| {
                barrier.wait();
                let maps = maps.unwrap();
                (maps.len(), maps.as_ptr() as usize)
            })
        };
        std::thread::scope(|s| {
            let first = s.spawn(read_at_barrier);
            let second = s.spawn(read_at_barrier);
            [first.join().unwrap(), second.join().unwrap()]
        })
    }

    #[fuchsia::test]
    async fn concurrent_readers_with_overflow() {
        let (shadow_process, cache, target) = new_cache_and_target(overflowing_mapping_count());
        let large_vmar = target.vmar();

        // Populate `overflow_buf` first so the next call takes the lock-free fast path.
        let (expected_large, _) = read(&cache, &large_vmar);
        assert!(expected_large >= overflowing_mapping_count());

        // Two simultaneous readers on a large VMAR: one uses `overflow_buf` and the other finds it
        // taken, overflows `buf`, and allocates its own heap buffer outside the mutex.
        let [(len_a, ptr_a), (len_b, ptr_b)] = read_concurrently(&cache, &large_vmar);
        assert_eq!(len_a, expected_large);
        assert_eq!(len_b, expected_large);
        assert_ne!(ptr_a, ptr_b);

        // Two simultaneous readers on a small VMAR while `overflow_buf` is populated: one uses
        // `overflow_buf` and the other falls back to the pinned `buf` + `scratch_pool`.
        let small_vmar = shadow_process.vmar();
        let expected_small = small_vmar.maps_vec().unwrap().len();
        let [(len_a, ptr_a), (len_b, ptr_b)] = read_concurrently(&cache, &small_vmar);
        assert_eq!(len_a, expected_small);
        assert_eq!(len_b, expected_small);
        assert_ne!(ptr_a, ptr_b);

        let state = cache.state.lock();
        assert_eq!(state.scratch_pool.len(), 1);
        assert!(state.overflow_buf.capacity() > 0);
        assert!(state.overflow_buf.capacity() <= MAX_KEPT_OVERFLOW_BUF_LEN);
    }
}
