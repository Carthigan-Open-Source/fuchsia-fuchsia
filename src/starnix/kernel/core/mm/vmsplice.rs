// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mm::PAGE_SIZE;
use crate::mm::memory::MemoryObject;
use crate::mm::private_anonymous_memory_manager::PrivateAnonymousMemoryManager;
use crate::vfs::buffers::{InputBuffer, MessageData, OutputBuffer};
use crate::vfs::with_iovec_segments;

use rustc_hash::FxHashMap;
use smallvec::SmallVec;
use starnix_sync::{
    InflightVmsplicedPayloadsLock, LockDepGuard, LockDepMutex, LockGuarded, VmspliceSegmentsLock,
};
use starnix_uapi::errors::Errno;
use starnix_uapi::range_ext::RangeExt as _;
use starnix_uapi::user_address::UserAddress;
use starnix_uapi::{errno, error};
use std::mem::MaybeUninit;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

/// A single segment of a `VmsplicePayload`.
#[derive(Clone, Debug)]
pub struct VmsplicePayloadSegment {
    pub addr_offset: UserAddress,
    pub length: usize,
    /// The `MemoryObject` that contains the memory used in this mapping.
    pub memory: Arc<MemoryObject>,
    /// The offset in the `MemoryObject` that corresponds to the base address.
    pub memory_offset: u64,
    /// Whether this segment should be snapshotted on unmap.
    pub should_snapshot_on_unmap: bool,
}

impl VmsplicePayloadSegment {
    fn split_off(&mut self, index: usize) -> Option<Self> {
        if index >= self.length {
            return None;
        }

        let mut mapping = self.clone();
        mapping.length = self.length - index;
        mapping.addr_offset = match mapping.addr_offset + index {
            Ok(new_addr) => new_addr,
            Err(_) => return None,
        };
        mapping.memory_offset += index as u64;

        self.length = index;
        Some(mapping)
    }

    fn truncate(&mut self, limit: usize) {
        // TODO(https://fxbug.dev/335701084): Truncating like this may leave
        // unreachable memory in the VMO that is free to reclaim. We should
        // reclaim the truncated memory if we can guarantee that it is no
        // longer reachable by other means (e.g. other mappings, files, shared
        // memory, etc.).
        self.length = std::cmp::min(self.length, limit);
    }

    fn read_uninit(&self, data: &mut [MaybeUninit<u8>]) -> Result<(), zx::Status> {
        self.memory.read_uninit(data, self.memory_offset)?;
        Ok(())
    }

    /// Reads from the backing memory.
    ///
    /// # Safety
    ///
    /// Callers must guarantee that the buffer is valid to write to.
    unsafe fn raw_read(&self, buffer: *mut u8, buffer_length: usize) -> Result<(), zx::Status> {
        #[allow(clippy::undocumented_unsafe_blocks, reason = "2024 edition migration")]
        unsafe {
            self.memory.read_raw(buffer, buffer_length, self.memory_offset)
        }
    }
}

/// Single payload buffered in a pipe as a consequence of a `vmsplice(2)` call.
///
/// A `VmsplicePayload` originally starts with a single segment. The payload
/// may be split up into multiple segments as the payload sits in the pipe.
/// This can happen when a mapping that is also backing a vmsplice-ed payload
/// is modified such that the original segment is partially unmapped.
///
/// When a `VmsplicePayload` contains segments with `should_snapshot_on_unmap`
/// set, it is registered in its associated memory manager's
/// [`InflightVmsplicedPayloads`]. Entries are removed on drop or once all
/// segments have been snapshotted.
#[derive(Debug, Default)]
pub struct VmsplicePayload {
    /// Weak reference to the owning address space's tracker. Kept separate from
    /// `MemoryManager` so upgrading under `PipeLock` cannot drop a `MemoryManager`
    /// (whose teardown can acquire locks or block on AIO workers).
    inflight_payloads: Weak<InflightVmsplicedPayloads>,
    /// Tracks whether this payload is still registered in `inflight_payloads` so
    /// already-snapshotted and non-private payloads skip `InflightVmsplicedPayloadsLock`
    /// on `Drop` and reads.
    registered: LockGuarded<AtomicBool, InflightPayloadsMap>,
    segments: LockDepMutex<SmallVec<[VmsplicePayloadSegment; 1]>, VmspliceSegmentsLock>,
}

/// Acquires `InflightVmsplicedPayloadsLock` when deregistering a still-registered payload.
///
/// The last `Arc<VmsplicePayload>` must not be dropped while holding
/// `InflightVmsplicedPayloadsLock` of any `MemoryManager` (all instances share the same
/// lock level) or any lock ordered after it.
impl Drop for VmsplicePayload {
    fn drop(&mut self) {
        let Some(inflight) = self.upgrade_inflight() else {
            return;
        };
        let mut payloads = inflight.payloads.lock();
        payloads.remove(&(self as *const Self as usize));
        InflightVmsplicedPayloads::shrink_if_idle(&mut payloads);
    }
}

impl VmsplicePayload {
    /// Creates a `VmsplicePayload` from `segment`, registering it in `inflight_payloads`
    /// when `segment.should_snapshot_on_unmap` is set.
    pub fn new(
        inflight_payloads: &Arc<InflightVmsplicedPayloads>,
        segment: VmsplicePayloadSegment,
    ) -> Arc<Self> {
        if segment.should_snapshot_on_unmap {
            let mut payloads = inflight_payloads.payloads.lock();
            Self::new_with_locked_payloads(
                Arc::downgrade(inflight_payloads),
                SmallVec::from([segment]),
                Some(&mut payloads),
            )
        } else {
            Self::new_with_locked_payloads(Weak::new(), SmallVec::from([segment]), None)
        }
    }

    fn new_with_locked_payloads(
        inflight_payloads: Weak<InflightVmsplicedPayloads>,
        segments: SmallVec<[VmsplicePayloadSegment; 1]>,
        payloads: Option<&mut LockDepGuard<'_, InflightPayloadsMap>>,
    ) -> Arc<Self> {
        let payloads = payloads.filter(|_| segments.iter().any(|s| s.should_snapshot_on_unmap));
        let registered = payloads.is_some();
        let payload = Arc::new(Self {
            inflight_payloads: if registered { inflight_payloads } else { Weak::new() },
            registered: LockGuarded::new(AtomicBool::new(registered)),
            segments: segments.into(),
        });
        if let Some(payloads) = payloads {
            payloads.insert(Arc::as_ptr(&payload) as usize, Arc::downgrade(&payload));
        }
        payload
    }

    fn upgrade_inflight(&self) -> Option<Arc<InflightVmsplicedPayloads>> {
        if !self.registered.load(Ordering::Acquire) {
            return None;
        }
        self.inflight_payloads.upgrade()
    }

    fn read_bytes(
        &self,
        inflight: Option<&InflightVmsplicedPayloads>,
        max_bytes: usize,
    ) -> Result<Vec<u8>, Errno> {
        // Hold `InflightVmsplicedPayloadsLock` while reading unsnapshotted segments so a
        // concurrent `handle_remapping` cannot move pages out from under the read.
        let _payloads = inflight.map(|inflight| inflight.payloads.lock());
        let segments = self.segments.lock();
        let total_len: usize = segments.iter().map(|s| s.length).sum();
        let mut remaining = std::cmp::min(total_len, max_bytes);
        let mut v = Vec::with_capacity(remaining);
        for segment in segments.iter() {
            if remaining == 0 {
                break;
            }
            let to_read = std::cmp::min(segment.length, remaining);
            segment
                .read_uninit(&mut v.spare_capacity_mut()[..to_read])
                .map_err(|_| errno!(EFAULT))?;
            // SAFETY: The read above succeeded and initialized `to_read` bytes.
            unsafe { v.set_len(v.len() + to_read) }
            remaining -= to_read;
        }
        Ok(v)
    }
}

impl MessageData for Arc<VmsplicePayload> {
    fn copy_from_user(_data: &mut dyn InputBuffer, _limit: usize) -> Result<Self, Errno> {
        error!(ENOTSUP)
    }

    fn ptr(&self) -> Result<*const u8, Errno> {
        error!(ENOTSUP)
    }

    fn with_bytes<O, F: FnMut(&[u8]) -> Result<O, Errno>>(&self, mut f: F) -> Result<O, Errno> {
        let v = {
            let inflight = self.upgrade_inflight();
            self.read_bytes(inflight.as_deref(), usize::MAX)?
        };
        // Don't hold any locks because the callback may perform work which
        // requires taking memory manager or mapping locks. Note that
        // VmsplicePayload is modified while such locks are held (e.g. unmap).
        f(&v)
    }

    fn len(&self) -> usize {
        self.segments.lock().iter().map(|s| s.length).sum()
    }

    fn split_off(&mut self, mut limit: usize) -> Option<Self> {
        // Full-payload pipe reads and splices pass `limit >= self.len()`; return early before
        // upgrading `inflight_payloads` or acquiring `InflightVmsplicedPayloadsLock`.
        if limit >= self.len() {
            return None;
        }
        let inflight = self.upgrade_inflight();
        // Acquire `InflightVmsplicedPayloadsLock` before `VmspliceSegmentsLock` (which is a
        // terminal lock) and register the split-off payload before releasing either lock so a
        // concurrent `handle_unmapping` cannot miss the moved segments.
        let mut payloads = inflight.as_ref().map(|inflight| inflight.payloads.lock());
        let new_segments = {
            let mut segments = self.segments.lock();

            let mut split_at = 0;
            for segment in segments.iter() {
                if limit >= segment.length {
                    limit -= segment.length;
                    split_at += 1;
                } else {
                    break;
                }
            }

            let mut new_segments = SmallVec::<[VmsplicePayloadSegment; 1]>::new();
            if limit != 0 && split_at < segments.len() {
                new_segments.push(segments[split_at].split_off(limit).unwrap());
                split_at += 1;
            }
            if split_at <= segments.len() {
                new_segments.extend(segments.drain(split_at..));
            }
            new_segments
        };

        if new_segments.is_empty() {
            None
        } else {
            Some(VmsplicePayload::new_with_locked_payloads(
                self.inflight_payloads.clone(),
                new_segments,
                payloads.as_mut(),
            ))
        }
    }

    fn consume(&mut self, mut count: usize) -> bool {
        let mut segments = self.segments.lock();
        let mut drop_count = 0;
        for segment in segments.iter_mut() {
            if count >= segment.length {
                count -= segment.length;
                drop_count += 1;
            } else {
                if count != 0 {
                    *segment = segment
                        .split_off(count)
                        .expect("count < segment.length cannot overflow UserAddress");
                }
                break;
            }
        }
        segments.drain(..drop_count);
        !segments.is_empty()
    }

    fn truncate(&mut self, mut limit: usize) {
        let mut segments = self.segments.lock();

        segments.retain_mut(|segment| {
            if limit >= segment.length {
                limit -= segment.length;
                true
            } else if limit != 0 {
                segment.truncate(limit);
                limit = 0;
                true
            } else {
                false
            }
        })
    }

    fn clone_at_most(&self, mut limit: usize) -> Self {
        let inflight = self.upgrade_inflight();
        // Acquire `InflightVmsplicedPayloadsLock` before `VmspliceSegmentsLock` (which is a
        // terminal lock) and register the cloned payload before releasing either lock so a
        // concurrent `handle_unmapping` cannot miss the cloned segments.
        let mut payloads = inflight.as_ref().map(|inflight| inflight.payloads.lock());
        let new_segments = {
            let segments = self.segments.lock();
            let mut new_segments = SmallVec::<[VmsplicePayloadSegment; 1]>::new();
            for segment in segments.iter() {
                if limit == 0 {
                    break;
                }
                let mut segment = segment.clone();
                if segment.length > limit {
                    segment.truncate(limit);
                }
                limit -= segment.length;
                new_segments.push(segment);
            }
            new_segments
        };
        VmsplicePayload::new_with_locked_payloads(
            self.inflight_payloads.clone(),
            new_segments,
            payloads.as_mut(),
        )
    }

    fn copy_to_user(&self, data: &mut dyn OutputBuffer) -> Result<usize, Errno> {
        // Stage unsnapshotted payloads under `InflightVmsplicedPayloadsLock` and release
        // both locks before writing to user memory so a pager fault on `data` cannot stall
        // concurrent `munmap`/`mremap`/`vmsplice` in the sender address space.
        if let Some(inflight) = self.upgrade_inflight() {
            let bytes = self.read_bytes(Some(&inflight), data.available())?;
            std::mem::drop(inflight);
            return data.write(&bytes);
        }
        let result = with_iovec_segments(data, |iovecs: &mut [syncio::zxio::zx_iovec]| {
            let segments = self.segments.lock();
            let length: usize = segments.iter().map(|s| s.length).sum();

            let mut segments = segments.iter();
            let mut current_segment = segments.next().cloned();
            let mut copied = 0;

            for iovec in iovecs {
                if length == copied {
                    break;
                }

                iovec.capacity = std::cmp::min(iovec.capacity, length - copied);

                let mut iovec_pos = 0;
                while let Some(segment) = &mut current_segment {
                    if iovec_pos == iovec.capacity {
                        break;
                    }

                    let to_read = std::cmp::min(segment.length, iovec.capacity - iovec_pos);
                    let after_read = segment.split_off(to_read);
                    // SAFETY: `iovec.buffer` has at least `iovec.capacity` bytes, and
                    // `iovec_pos + to_read <= iovec.capacity`.
                    unsafe { segment.raw_read((iovec.buffer as *mut u8).add(iovec_pos), to_read) }
                        .map_err(|_| errno!(EFAULT))?;
                    copied += to_read;
                    iovec_pos += to_read;

                    if let Some(after_read) = after_read {
                        *segment = after_read;
                    } else {
                        current_segment = segments.next().cloned();
                    }
                }
            }
            Ok(copied)
        });
        match result {
            Some(result) => {
                let copied = result?;
                // SAFETY: We just successfully read `copied` bytes from the `MemoryObject`
                // to `data`.
                unsafe { data.advance(copied)? };
                Ok(copied)
            }
            None => self.with_bytes(|bytes| data.write(bytes)),
        }
    }
}

/// Maximum bucket capacity retained in [`InflightVmsplicedPayloads::payloads`] when idle.
const MAX_IDLE_PAYLOADS_CAPACITY: usize = 64;

/// Map of active in-flight vmsplice payloads, keyed by `Arc::as_ptr(&payload) as usize`.
type InflightPayloadsMap = FxHashMap<usize, Weak<VmsplicePayload>>;

/// Keeps track of inflight vmsplice-ed payloads.
///
/// This is needed so that when a mapping is unmapped, inflight vmspliced payloads
/// are updated to hold the (unmapped) bytes without being affected by any writes
/// to the payload's backing `MemoryObject`.
#[derive(Debug, Default)]
pub struct InflightVmsplicedPayloads {
    /// The inflight vmspliced payloads, keyed by `Arc::as_ptr(&payload) as usize`.
    ///
    /// Except when a [`VmsplicePayload`] is dropped, this is modified when the
    /// memory manager's read lock is held. To allow a `vmsplice` operation to a
    /// pipe to be performed without taking the memory manager's lock exclusively,
    /// this is protected by its own `Mutex` instead of relying on the memory
    /// manager's `RwLock`.
    payloads: LockDepMutex<InflightPayloadsMap, InflightVmsplicedPayloadsLock>,
}

impl InflightVmsplicedPayloads {
    fn shrink_if_idle(payloads: &mut InflightPayloadsMap) {
        if payloads.is_empty() && payloads.capacity() > MAX_IDLE_PAYLOADS_CAPACITY {
            payloads.shrink_to_fit();
        }
    }

    /// Iterates over live payloads in `payloads` (pruning dropped or fully-snapshotted entries),
    /// splits any unsnapshotted segment overlapping `range` in `target_memory` at `range`'s
    /// boundaries, and applies `update_segment` to each overlapping middle segment.
    ///
    /// All upgraded `Arc<VmsplicePayload>` instances are stored in `deferred_drops`, which the
    /// caller must declare before acquiring `self.payloads.lock()` so `VmsplicePayload::drop`
    /// never runs while `InflightVmsplicedPayloadsLock` is held.
    fn update_segments_in_range(
        payloads: &mut LockDepGuard<'_, InflightPayloadsMap>,
        deferred_drops: &mut Vec<Arc<VmsplicePayload>>,
        target_memory: &Arc<MemoryObject>,
        range: &Range<UserAddress>,
        mut update_segment: impl FnMut(&mut VmsplicePayloadSegment) -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        let mut to_remove = SmallVec::<[usize; 8]>::new();
        let mut result = Ok(());

        for (&key, weak) in payloads.iter() {
            let Some(payload) = weak.upgrade() else {
                to_remove.push(key);
                continue;
            };
            deferred_drops.push(payload);
            let payload = deferred_drops.last().unwrap();

            let mut segments = payload.segments.lock();
            if !segments.iter().any(|s| s.should_snapshot_on_unmap) {
                std::mem::drop(segments);
                payload.registered.write(&*payloads).store(false, Ordering::Release);
                to_remove.push(key);
                continue;
            }
            let mut new_segments = SmallVec::new();
            let mut segment_result = Ok(());

            for segment in segments.iter() {
                let mut segment = segment.clone();
                if !segment.should_snapshot_on_unmap || &segment.memory != target_memory {
                    new_segments.push(segment);
                    continue;
                }
                let segment_end = (segment.addr_offset + segment.length)
                    .expect("vmsplice segment range must stay within UserAddress bounds");
                let segment_range = segment.addr_offset..segment_end;
                let overlap = range.intersect(&segment_range);

                if overlap.is_empty() {
                    // This can happen when a partial unmapping or remapping split a
                    // `VmsplicePayloadSegment` into distinct segments.
                    new_segments.push(segment);
                    continue;
                }

                // Keep the head before `range`.
                if overlap.start != segment_range.start {
                    if let Some(tail) = segment.split_off(overlap.start - segment_range.start) {
                        new_segments.push(segment);
                        segment = tail;
                    }
                }

                // Keep the tail after `range`.
                let tail = segment.split_off(segment.length - (segment_range.end - overlap.end));

                if let Err(err) = update_segment(&mut segment) {
                    segment_result = Err(err);
                    break;
                }
                new_segments.push(segment);

                if let Some(tail) = tail {
                    new_segments.push(tail);
                }
            }

            if let Err(err) = segment_result {
                std::mem::drop(segments);
                result = Err(err);
                break;
            }

            *segments = new_segments;
            let has_unsnapshotted = segments.iter().any(|s| s.should_snapshot_on_unmap);
            std::mem::drop(segments);

            if !has_unsnapshotted {
                payload.registered.write(&*payloads).store(false, Ordering::Release);
                to_remove.push(key);
            }
        }

        for key in to_remove {
            payloads.remove(&key);
        }
        Self::shrink_if_idle(payloads);

        result
    }

    fn snapshot_segment(segment: &mut VmsplicePayloadSegment) -> Result<(), Errno> {
        // Snapshot the middle region. Non-snapshotted segments (such as file-backed mappings,
        // which keep referencing the shared VMO so subsequent writes remain visible) were already
        // skipped by the caller.
        //
        // NB: we can't use `zx_vmo_transfer_data` because
        // there may be multiple vmsplice payloads mapped
        // to the same VMO region.
        let page_offset = segment.memory_offset % *PAGE_SIZE;
        let snapshot_offset = segment.memory_offset - page_offset;
        let snapshot_size =
            page_offset.checked_add(segment.length as u64).ok_or_else(|| errno!(EFAULT))?;
        let memory = segment
            .memory
            .create_child(
                zx::VmoChildOptions::SNAPSHOT_MODIFIED | zx::VmoChildOptions::NO_WRITE,
                snapshot_offset,
                snapshot_size,
            )
            .map_err(|_| errno!(EFAULT))?;

        segment.memory = Arc::new(memory);
        segment.memory_offset = page_offset;
        segment.should_snapshot_on_unmap = false;
        Ok(())
    }

    pub fn handle_unmapping(
        &self,
        unmapped_memory: &Arc<MemoryObject>,
        unmapped_range: &Range<UserAddress>,
    ) -> Result<(), Errno> {
        // Declared before `payloads` so any upgraded `Arc<VmsplicePayload>` drops only after
        // `InflightVmsplicedPayloadsLock` is released, preventing self-deadlock in `Drop`.
        let mut deferred_drops = Vec::new();
        let mut payloads = self.payloads.lock();
        Self::update_segments_in_range(
            &mut payloads,
            &mut deferred_drops,
            unmapped_memory,
            unmapped_range,
            Self::snapshot_segment,
        )
    }

    /// Snapshots any in-flight `vmsplice` segments overlapping `range` in `memory` and then
    /// invokes `zero_fn` while holding `InflightVmsplicedPayloadsLock`.
    ///
    /// Holding the lock across snapshotting and zeroing prevents a concurrent `vmsplice(2)` under
    /// the shared `MemoryManager` read lock from registering a payload between the snapshot and
    /// zeroing, and prevents pipe readers from observing zeroed pages mid-operation.
    pub(super) fn handle_zeroing(
        &self,
        memory: &Arc<MemoryObject>,
        range: &Range<UserAddress>,
        zero_fn: impl FnOnce() -> Result<(), Errno>,
    ) -> Result<(), Errno> {
        // Declared before `payloads` so any upgraded `Arc<VmsplicePayload>` drops only after
        // `InflightVmsplicedPayloadsLock` is released, preventing self-deadlock in `Drop`.
        let mut deferred_drops = Vec::new();
        let mut payloads = self.payloads.lock();
        Self::update_segments_in_range(
            &mut payloads,
            &mut deferred_drops,
            memory,
            range,
            Self::snapshot_segment,
        )
        .map_err(|_| errno!(ENOMEM))?;
        zero_fn()
    }

    /// Moves `source_range` to `dest_addr` in `private_anonymous` and retargets any in-flight
    /// `vmsplice` segments overlapping `source_range` to the corresponding destination offsets.
    ///
    /// Holds `InflightVmsplicedPayloadsLock` across page movement and segment retargeting so
    /// concurrent pipe readers never observe zeroed pages mid-move.
    pub(super) fn handle_remapping(
        &self,
        private_anonymous: &PrivateAnonymousMemoryManager,
        source_range: &Range<UserAddress>,
        dest_addr: UserAddress,
    ) -> Result<(), Errno> {
        let source_len = source_range.end - source_range.start;
        // Validate the full destination range up front so segment retargeting after
        // `move_pages()` is infallible and cannot abort mid-update with moved pages still
        // referencing source offsets.
        let _ = (dest_addr + source_len)?;
        // Declared before `payloads` so any upgraded `Arc<VmsplicePayload>` drops only after
        // `InflightVmsplicedPayloadsLock` is released, preventing self-deadlock in `Drop`.
        let mut deferred_drops = Vec::new();
        let mut payloads = self.payloads.lock();
        private_anonymous.move_pages(source_range, dest_addr)?;
        Self::update_segments_in_range(
            &mut payloads,
            &mut deferred_drops,
            &private_anonymous.backing,
            source_range,
            |segment| {
                let offset_in_source = segment.addr_offset - source_range.start;
                debug_assert!(offset_in_source + segment.length <= source_len);
                let new_addr = (dest_addr + offset_in_source)
                    .expect("destination range validated before move_pages");
                debug_assert_eq!(segment.memory_offset, segment.addr_offset.ptr() as u64);
                segment.addr_offset = new_addr;
                segment.memory_offset = new_addr.ptr() as u64;
                Ok(())
            },
        )
        .expect("retargeting segments after move_pages is infallible");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::spawn_kernel_and_run;
    use crate::vfs::VecOutputBuffer;

    #[::fuchsia::test]
    async fn lifecycle() {
        spawn_kernel_and_run(async |current_task| {
            const NUM_PAGES: u64 = 3;
            let page_size = *PAGE_SIZE;

            let mm = current_task.mm().unwrap();

            assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());

            let memory_size = page_size * NUM_PAGES;
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(memory_size).unwrap()));
            let mut bytes = vec![0; memory_size as usize];
            for i in 0..NUM_PAGES {
                bytes[(page_size * i) as usize..][..(page_size as usize)].fill('A' as u8 + i as u8)
            }
            memory.write(&bytes, 0).unwrap();

            let payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: (page_size * NUM_PAGES) as usize,
                    memory: Arc::clone(&memory),
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);
            assert_eq!(payload.segments.lock().len(), 1);

            // A unmapping a different `MemoryObject` should do nothing.
            {
                let memory = Arc::new(MemoryObject::from(zx::Vmo::create(page_size).unwrap()));
                mm.inflight_vmspliced_payloads
                    .handle_unmapping(&memory, &(UserAddress::NULL..(u64::MAX.into())))
                    .unwrap();
                assert_eq!(payload.segments.lock().len(), 1);
            }

            mm.inflight_vmspliced_payloads
                .handle_unmapping(&memory, &(UserAddress::NULL..page_size.into()))
                .unwrap();
            {
                let segments = payload.segments.lock();
                assert_eq!(segments.len(), 2);
                assert!(!Arc::ptr_eq(&segments[0].memory, &memory));
                assert!(Arc::ptr_eq(&segments[1].memory, &memory));
            }
            let mut got = VecOutputBuffer::new(memory_size as usize);
            payload.copy_to_user(&mut got).unwrap();
            assert_eq!(got.data(), &bytes);

            std::mem::drop(payload);

            // Dropping the payload deregisters it immediately without waiting for an unmap.
            assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn clone_at_most_registers_cloned_payload() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;
            let mm = current_task.mm().unwrap();
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(page_size).unwrap()));
            memory.write(b"0123456789abcdef", 0).unwrap();

            let payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: 16,
                    memory,
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );
            let cloned = payload.clone_at_most(6);
            assert_eq!(cloned.len(), 6);
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 2);

            let mut got = VecOutputBuffer::new(6);
            cloned.copy_to_user(&mut got).unwrap();
            assert_eq!(got.data(), b"012345");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn prunes_fully_snapshotted_payloads() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;
            let mm = current_task.mm().unwrap();
            let memory_size = 2 * page_size;
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(memory_size).unwrap()));
            let mut expected = vec![b'A'; memory_size as usize];
            expected[page_size as usize..].fill(b'B');
            memory.write(&expected, 0).unwrap();

            let payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: memory_size as usize,
                    memory: Arc::clone(&memory),
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);

            // Unmapping only the first page snapshots the first segment, clears its
            // `should_snapshot_on_unmap` flag, and retains the payload for the second page.
            mm.inflight_vmspliced_payloads
                .handle_unmapping(&memory, &(UserAddress::NULL..page_size.into()))
                .unwrap();
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);
            let first_snapshot = {
                let segments = payload.segments.lock();
                assert_eq!(segments.len(), 2);
                assert!(!segments[0].should_snapshot_on_unmap);
                assert!(segments[1].should_snapshot_on_unmap);
                Arc::clone(&segments[0].memory)
            };

            // A subsequent unmap spanning both pages skips the already-snapshotted first segment,
            // snapshots the second segment, and prunes the live payload from the active list.
            memory.write(&vec![b'X'; memory_size as usize], 0).unwrap();
            let second_page_bytes = vec![b'C'; page_size as usize];
            memory.write(&second_page_bytes, page_size).unwrap();
            expected[page_size as usize..].copy_from_slice(&second_page_bytes);

            mm.inflight_vmspliced_payloads
                .handle_unmapping(&memory, &(UserAddress::NULL..memory_size.into()))
                .unwrap();
            assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());
            {
                let segments = payload.segments.lock();
                assert_eq!(segments.len(), 2);
                assert!(Arc::ptr_eq(&segments[0].memory, &first_snapshot));
                assert!(!segments[1].should_snapshot_on_unmap);
            }

            memory.write(&vec![b'Z'; memory_size as usize], 0).unwrap();
            let mut got = VecOutputBuffer::new(memory_size as usize);
            payload.copy_to_user(&mut got).unwrap();
            assert_eq!(got.data(), &expected);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn split_and_clone_track_only_unsnapshotted_payloads() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE as usize;
            let mm = current_task.mm().unwrap();
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(2 * *PAGE_SIZE).unwrap()));

            // Shared/file segments with `should_snapshot_on_unmap: false` are not registered and
            // drop their tracker reference, including across splits and clones.
            let mut shared_payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: 16,
                    memory: Arc::clone(&memory),
                    memory_offset: 0,
                    should_snapshot_on_unmap: false,
                },
            );
            assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());
            assert!(shared_payload.inflight_payloads.upgrade().is_none());
            let shared_tail = shared_payload.split_off(8).expect("split shared");
            let shared_clone = shared_payload.clone_at_most(4);
            assert!(shared_tail.inflight_payloads.upgrade().is_none());
            assert!(shared_clone.inflight_payloads.upgrade().is_none());
            assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());

            // Unmapping page 1 of a 2-page private payload leaves `[snapshotted, mapped]`.
            // `clone_at_most` must stop at `page_size` so the clone contains only the already-
            // snapshotted first page and neither registers nor retains `inflight_payloads`.
            let mut private_payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: 2 * page_size,
                    memory: Arc::clone(&memory),
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);
            assert!(private_payload.split_off(2 * page_size).is_none());
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);

            mm.inflight_vmspliced_payloads
                .handle_unmapping(&memory, &(UserAddress::NULL..(*PAGE_SIZE).into()))
                .unwrap();
            let snapshotted_prefix = private_payload.clone_at_most(page_size);
            assert_eq!(snapshotted_prefix.segments.lock().len(), 1);
            assert!(snapshotted_prefix.inflight_payloads.upgrade().is_none());
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);

            // Splitting off the still-mapped second page registers the tail; once page 2 is
            // unmapped and pruned, further splits and clones skip registration and drop
            // `inflight_payloads`.
            let mut unsnapshotted_tail = private_payload.split_off(page_size).expect("split tail");
            assert!(unsnapshotted_tail.inflight_payloads.upgrade().is_some());
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 2);

            mm.inflight_vmspliced_payloads
                .handle_unmapping(&memory, &((*PAGE_SIZE).into()..(2 * *PAGE_SIZE).into()))
                .unwrap();
            assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());

            let split_after_snapshot = unsnapshotted_tail.split_off(5).expect("split snapshotted");
            let clone_after_snapshot = unsnapshotted_tail.clone_at_most(3);
            assert!(split_after_snapshot.inflight_payloads.upgrade().is_none());
            assert!(clone_after_snapshot.inflight_payloads.upgrade().is_none());
            assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn handle_remapping_rejects_overflowing_dest_before_move_pages() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;
            let page_len = page_size as usize;
            let mm = current_task.mm().unwrap();
            let private_anon = PrivateAnonymousMemoryManager::new(2 * page_size);
            let page_a = vec![b'A'; page_len];
            private_anon.write_memory(UserAddress::NULL, &page_a).unwrap();

            let payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: page_len,
                    memory: Arc::clone(&private_anon.backing),
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );

            let overflowing_dest = UserAddress::from(u64::MAX - page_size + 2);
            let err = mm
                .inflight_vmspliced_payloads
                .handle_remapping(
                    &private_anon,
                    &(UserAddress::NULL..page_size.into()),
                    overflowing_dest,
                )
                .unwrap_err();
            assert_eq!(err, errno!(EFAULT));

            {
                let segments = payload.segments.lock();
                assert_eq!(segments.len(), 1);
                assert_eq!(segments[0].addr_offset, UserAddress::NULL);
                assert_eq!(segments[0].memory_offset, 0);
            }

            let mut got = VecOutputBuffer::new(page_len);
            payload.copy_to_user(&mut got).unwrap();
            assert_eq!(got.data(), &page_a);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn drop_deregisters_payloads() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;
            let mm = current_task.mm().unwrap();
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(page_size).unwrap()));

            // Repeated create + drop without unmap keeps the tracker empty with bounded capacity.
            for _ in 0..256 {
                let payload = VmsplicePayload::new(
                    &mm.inflight_vmspliced_payloads,
                    VmsplicePayloadSegment {
                        addr_offset: UserAddress::NULL,
                        length: page_size as usize,
                        memory: Arc::clone(&memory),
                        memory_offset: 0,
                        should_snapshot_on_unmap: true,
                    },
                );
                assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);
                std::mem::drop(payload);
                assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());
            }
            assert!(
                mm.inflight_vmspliced_payloads.payloads.lock().capacity()
                    <= MAX_IDLE_PAYLOADS_CAPACITY
            );

            // A large burst grows the map past `MAX_IDLE_PAYLOADS_CAPACITY`, and dropping all
            // payloads shrinks the idle map back down.
            let burst_count = MAX_IDLE_PAYLOADS_CAPACITY * 4;
            let mut burst = Vec::with_capacity(burst_count);
            for _ in 0..burst_count {
                burst.push(VmsplicePayload::new(
                    &mm.inflight_vmspliced_payloads,
                    VmsplicePayloadSegment {
                        addr_offset: UserAddress::NULL,
                        length: page_size as usize,
                        memory: Arc::clone(&memory),
                        memory_offset: 0,
                        should_snapshot_on_unmap: true,
                    },
                ));
            }
            {
                let payloads = mm.inflight_vmspliced_payloads.payloads.lock();
                assert_eq!(payloads.len(), burst_count);
                assert!(payloads.capacity() > MAX_IDLE_PAYLOADS_CAPACITY);
            }
            std::mem::drop(burst);
            {
                let payloads = mm.inflight_vmspliced_payloads.payloads.lock();
                assert!(payloads.is_empty());
                assert!(payloads.capacity() <= MAX_IDLE_PAYLOADS_CAPACITY);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn drop_during_handle_unmapping_does_not_deadlock() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;
            let mm = current_task.mm().unwrap();
            let private_anon = PrivateAnonymousMemoryManager::new(4 * page_size);
            let other_memory = Arc::new(MemoryObject::from(zx::Vmo::create(page_size).unwrap()));

            for iter in 0..128 {
                let mut payloads = Vec::with_capacity(8);
                for _ in 0..8 {
                    payloads.push(VmsplicePayload::new(
                        &mm.inflight_vmspliced_payloads,
                        VmsplicePayloadSegment {
                            addr_offset: UserAddress::NULL,
                            length: page_size as usize,
                            memory: Arc::clone(&private_anon.backing),
                            memory_offset: 0,
                            should_snapshot_on_unmap: true,
                        },
                    ));
                }

                let barrier = Arc::new(std::sync::Barrier::new(2));
                let worker_barrier = Arc::clone(&barrier);
                let handle = std::thread::spawn(move || {
                    worker_barrier.wait();
                    // Drop the last external strong refs concurrently with the tracker walk so
                    // `deferred_drops` can end up holding the final `Arc<VmsplicePayload>`.
                    std::mem::drop(payloads);
                });

                barrier.wait();
                if iter % 2 == 0 {
                    // Unmapping a non-matching memory keeps `registered == true`, exercising the
                    // `Drop` lock-acquisition path on `deferred_drops`.
                    mm.inflight_vmspliced_payloads
                        .handle_unmapping(&other_memory, &(UserAddress::NULL..page_size.into()))
                        .unwrap();
                } else {
                    mm.inflight_vmspliced_payloads
                        .handle_remapping(
                            &private_anon,
                            &(UserAddress::NULL..page_size.into()),
                            UserAddress::from(page_size),
                        )
                        .unwrap();
                }
                handle.join().unwrap();
                assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn handle_zeroing_skips_zero_fn_on_snapshot_failure() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;
            let mm = current_task.mm().unwrap();
            // Create a VMO without `ZX_RIGHT_DUPLICATE` so `create_child` fails during snapshot.
            let vmo = zx::Vmo::create(page_size)
                .unwrap()
                .replace_handle(zx::Rights::READ | zx::Rights::WRITE)
                .unwrap();
            let memory = Arc::new(MemoryObject::from(vmo));
            memory.write(b"keep-me!", 0).unwrap();

            let _payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: 8,
                    memory: Arc::clone(&memory),
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );

            let mut zero_called = false;
            let err = mm
                .inflight_vmspliced_payloads
                .handle_zeroing(&memory, &(UserAddress::NULL..UserAddress::from(page_size)), || {
                    zero_called = true;
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(err, errno!(ENOMEM));
            assert!(!zero_called);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn consume_updates_segments_in_place_without_reregistering() {
        spawn_kernel_and_run(async |current_task| {
            let mm = current_task.mm().unwrap();
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(*PAGE_SIZE).unwrap()));
            let data: Vec<u8> = (0u8..32).collect();
            memory.write(&data, 0).unwrap();

            let mut payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: data.len(),
                    memory: Arc::clone(&memory),
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);

            // `consume(0)` is a no-op on non-empty payloads.
            assert!(payload.consume(0));
            assert_eq!(payload.len(), data.len());

            assert!(payload.consume(10));
            assert_eq!(payload.len(), 22);
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);
            let mut got = VecOutputBuffer::new(22);
            payload.copy_to_user(&mut got).unwrap();
            assert_eq!(got.data(), &data[10..]);

            // Over-length consumption empties the payload cleanly.
            assert!(!payload.consume(100));
            assert_eq!(payload.len(), 0);
            assert!(!payload.consume(0));
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn consume_multi_segment_and_subsequent_unmap_and_remap_align() {
        spawn_kernel_and_run(async |current_task| {
            let page_size = *PAGE_SIZE;
            let page_len = page_size as usize;
            let mm = current_task.mm().unwrap();

            // Part 1: Partial unmap splits a 3-page payload into multiple segments; consuming across
            // the first segment boundary drops the leading segment while keeping the tail aligned
            // for a subsequent `handle_unmapping`.
            let memory = Arc::new(MemoryObject::from(zx::Vmo::create(3 * page_size).unwrap()));
            let page0 = vec![0x11u8; page_len];
            let page1 = vec![0x22u8; page_len];
            let page2: Vec<u8> = (0..page_len).map(|i| (i % 251) as u8).collect();
            memory.write(&page0, 0).unwrap();
            memory.write(&page1, page_size).unwrap();
            memory.write(&page2, 2 * page_size).unwrap();

            let mut payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: 3 * page_len,
                    memory: Arc::clone(&memory),
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );
            // Unmap the middle page to split into 3 segments: [page0, snapshotted page1, page2].
            mm.inflight_vmspliced_payloads
                .handle_unmapping(
                    &memory,
                    &(UserAddress::from(page_size)..UserAddress::from(2 * page_size)),
                )
                .unwrap();
            assert_eq!(payload.segments.lock().len(), 3);

            // Consume all of page0 + page1 + 64 bytes of page2 (drop_count = 2, 1 segment remains).
            assert!(payload.consume(2 * page_len + 64));
            assert_eq!(payload.segments.lock().len(), 1);
            assert_eq!(payload.len(), page_len - 64);
            assert_eq!(mm.inflight_vmspliced_payloads.payloads.lock().len(), 1);

            // Unmap page2 and overwrite the original VMO; the remaining tail must snapshot page2's
            // bytes at the updated offset.
            mm.inflight_vmspliced_payloads
                .handle_unmapping(
                    &memory,
                    &(UserAddress::from(2 * page_size)..UserAddress::from(3 * page_size)),
                )
                .unwrap();
            memory.write(&vec![0xFFu8; page_len], 2 * page_size).unwrap();

            let mut got = VecOutputBuffer::new(page_len - 64);
            payload.copy_to_user(&mut got).unwrap();
            assert_eq!(got.data(), &page2[64..]);
            drop(payload);
            assert!(mm.inflight_vmspliced_payloads.payloads.lock().is_empty());

            // Part 2: Partial consume followed by `handle_remapping` keeps `addr_offset` and
            // `memory_offset` aligned when moving pages to a new virtual address.
            let private_anon = PrivateAnonymousMemoryManager::new(2 * page_size);
            let mut remap_data = vec![0u8; 2 * page_len];
            for (i, b) in remap_data.iter_mut().enumerate() {
                *b = ((i * 7) % 251) as u8;
            }
            private_anon.write_memory(UserAddress::NULL, &remap_data).unwrap();

            let mut remap_payload = VmsplicePayload::new(
                &mm.inflight_vmspliced_payloads,
                VmsplicePayloadSegment {
                    addr_offset: UserAddress::NULL,
                    length: 2 * page_len,
                    memory: Arc::clone(&private_anon.backing),
                    memory_offset: 0,
                    should_snapshot_on_unmap: true,
                },
            );
            assert!(remap_payload.consume(page_len + 128));
            assert_eq!(remap_payload.len(), page_len - 128);

            // Remap the second page from [page_size, 2*page_size) to [0, page_size).
            mm.inflight_vmspliced_payloads
                .handle_remapping(
                    &private_anon,
                    &(UserAddress::from(page_size)..UserAddress::from(2 * page_size)),
                    UserAddress::NULL,
                )
                .unwrap();
            {
                let segments = remap_payload.segments.lock();
                assert_eq!(segments.len(), 1);
                assert_eq!(segments[0].addr_offset, UserAddress::from(128));
                assert_eq!(segments[0].memory_offset, 128);
            }
            let mut remapped_got = VecOutputBuffer::new(page_len - 128);
            remap_payload.copy_to_user(&mut remapped_got).unwrap();
            assert_eq!(remapped_got.data(), &remap_data[page_len + 128..]);
        })
        .await;
    }
}
