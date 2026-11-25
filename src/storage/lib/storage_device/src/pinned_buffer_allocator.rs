// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::buffer::{BufferAllocator as BufferAllocatorTrait, BufferImpl, OwnedBuffer};
use crate::buffer_allocator::{BufferAllocator, BufferFuture, BufferSource, TryAllocateBuffer};
use event_listener::{EventListener, Listener as _};
use fuchsia_sync::Mutex;
use std::cell::UnsafeCell;
use std::fmt::{self, Debug};
use std::ops::Range;
use std::sync::Arc;
use storage_units::BlockSize;
use zx::sys::zx_paddr_t;

/// Default chunk size for pinning DMA buffers (1 MiB).
pub const DEFAULT_PIN_CHUNK_SIZE: usize = 1024 * 1024;

/// Error returned when attempting to allocate from a quarantined [`PinnedBufferAllocator`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Quarantined;

impl fmt::Display for Quarantined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PinnedBufferAllocator is quarantined")
    }
}

impl std::error::Error for Quarantined {}

/// Error returned by [`PinnedBufferAllocator::try_allocate_buffer_owned`].
#[derive(Debug)]
enum TryAllocatePinnedError {
    /// The allocator has been quarantined; no further allocations can succeed.
    Quarantined,

    /// Pool capacity is temporarily unavailable; wait on the listener and retry.
    Unavailable(EventListener),
}

#[derive(Debug)]
struct Chunk {
    pmt: Option<zx::Pmt>,
    // Number of active buffer allocations spanning this chunk.
    ref_count: usize,
}

#[derive(Debug)]
struct PinnedInner {
    chunks: Vec<Chunk>,
    quarantined: bool,
}

/// A specialized buffer allocator that pins memory in coarse chunks (e.g. 1 MiB) for DMA.
///
/// The first chunk (chunk 0) is pinned at initialization and remains pinned for the lifetime of
/// the allocator to eliminate pinning latency on requests. Additional chunks are pinned
/// dynamically on demand when buffers spill over into them, and unpinned when all buffers within
/// those chunks are dropped.
///
/// This allocator relies on [`BufferAllocator`]'s lowest-offset-first allocation strategy so that
/// allocations pack into the permanently pinned first chunk before spilling over into dynamically
/// pinned chunks.
///
/// Callers performing hardware DMA must ensure that DMA to a buffer's physical pages has completed
/// before dropping that buffer (and before dropping the allocator), or call [`Self::quarantine`]
/// first if hardware DMA could not be halted during teardown so that `zx::Pmt` handles are closed
/// into Zircon BTI quarantine instead of unpinned and physical pages are never recycled.
pub struct PinnedBufferAllocator {
    allocator: BufferAllocator,
    bti: zx::Bti,
    contiguity: u64,
    chunk_size: usize,
    inner: Mutex<PinnedInner>,
    paddrs: Box<[UnsafeCell<zx_paddr_t>]>,
}

// SAFETY: Synchronization of writes to `paddrs` is guarded by `inner: Mutex<PinnedInner>`:
// - A chunk's entries in `paddrs` are only written when `!inner.quarantined && pmt.is_none()` under
//   the lock.
// - While `pmt.is_some()` (or after `inner.quarantined` is set), the chunk's entries are immutable
//   and never modified.
// - Readers calling `BufferAllocator::paddrs` hold a `Buffer` whose range is in that chunk,
//   guaranteeing immutable access to those entries for the buffer's lifetime.
unsafe impl Send for PinnedBufferAllocator {}
unsafe impl Sync for PinnedBufferAllocator {}

impl Debug for PinnedBufferAllocator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedBufferAllocator")
            .field("block_size", &self.block_size())
            .field("chunk_size", &self.chunk_size)
            .field("contiguity", &self.contiguity)
            .field("quarantined", &self.is_quarantined())
            .finish_non_exhaustive()
    }
}

pub type PinnedBuffer<'a> = BufferImpl<'a, &'a PinnedBufferAllocator, PinnedBufferAllocator>;

pub type PinnedBufferFuture<'a> = BufferFuture<'a, PinnedBufferAllocator>;

impl<'a> TryAllocateBuffer<'a> for PinnedBufferAllocator {
    type Buffer = PinnedBuffer<'a>;

    fn try_allocate_buffer(&'a self, size: usize) -> Result<PinnedBuffer<'a>, EventListener> {
        self.try_allocate_buffer(size)
    }
}

impl PinnedBufferAllocator {
    /// Creates a new `PinnedBufferAllocator` with default chunk size (1 MiB).
    ///
    /// `contiguity` specifies the minimum physical address contiguity (in bytes) required by the
    /// hardware/BTI, which determines the granularity of entries in [`BufferImpl::paddrs`]
    /// (clamped to `DEFAULT_PIN_CHUNK_SIZE` when `contiguity` exceeds the chunk size).
    pub fn new(block_size: BlockSize, source: BufferSource, bti: zx::Bti, contiguity: u64) -> Self {
        Self::with_chunk_size(block_size, source, bti, contiguity, DEFAULT_PIN_CHUNK_SIZE)
    }

    /// Creates a new `PinnedBufferAllocator` with a custom `chunk_size`.
    ///
    /// `contiguity` specifies the minimum physical address contiguity (in bytes) required by the
    /// hardware/BTI, which determines the granularity of entries in [`BufferImpl::paddrs`]
    /// (clamped to `chunk_size` when `contiguity` exceeds `chunk_size`).
    pub fn with_chunk_size(
        block_size: BlockSize,
        source: BufferSource,
        bti: zx::Bti,
        contiguity: u64,
        chunk_size: usize,
    ) -> Self {
        assert!(!source.is_trusted(), "PinnedBufferAllocator cannot use a trusted buffer source");
        assert!(chunk_size.is_power_of_two());
        let contiguity = std::cmp::min(contiguity, chunk_size as u64);
        let contiguity_usize = contiguity as usize;
        assert!(chunk_size.is_multiple_of(contiguity_usize));
        let num_chunks = source.size().div_ceil(chunk_size);
        let total_paddrs = source.size().div_ceil(contiguity_usize);
        let mut paddrs = Vec::with_capacity(total_paddrs);
        for _ in 0..total_paddrs {
            paddrs.push(UnsafeCell::new(0));
        }
        let mut chunks = Vec::with_capacity(num_chunks);
        for _ in 0..num_chunks {
            chunks.push(Chunk { pmt: None, ref_count: 0 });
        }
        let allocator = BufferAllocator::new(block_size, source);
        let this = Self {
            allocator,
            bti,
            contiguity,
            chunk_size,
            inner: Mutex::new(PinnedInner { chunks, quarantined: false }),
            paddrs: paddrs.into_boxed_slice(),
        };
        if num_chunks > 0 {
            let mut inner = this.inner.lock();
            this.pin_chunk_locked(&mut inner, 0);
        }
        this
    }

    pub fn block_size(&self) -> BlockSize {
        self.allocator.block_size()
    }

    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    pub fn contiguity(&self) -> u64 {
        self.contiguity
    }

    pub fn buffer_source(&self) -> &BufferSource {
        self.allocator.buffer_source()
    }

    /// Returns the underlying VMO for DMA operations.
    pub fn vmo(&self) -> Option<Arc<zx::Vmo>> {
        self.allocator.vmo()
    }

    pub fn is_trusted(&self) -> bool {
        false
    }

    /// Marks all chunks of this allocator as quarantined so subsequent `OwnedBuffer` drops and
    /// `PinnedBufferAllocator::drop` close `zx::Pmt` handles into Zircon BTI quarantine rather
    /// than calling `zx::Pmt::unpin` or zeroing pages while hardware DMA may still be active.
    ///
    /// Once quarantined, freed ranges are never returned to the underlying buddy pool, any
    /// callers parked in [`Self::allocate_buffer_sync_owned`] wake immediately with
    /// `Err(Quarantined)`, and any tasks awaiting [`Self::allocate_buffer`] stay `Pending` until
    /// cancelled.
    pub fn quarantine(&self) {
        let newly_quarantined = {
            // Serializing `inner.quarantined = true` under `self.inner` before `notify_waiters()`
            // ensures any caller in `allocate_and_pin_range` either observed `inner.quarantined` or
            // already registered its `EventListener` before `notify_waiters()` runs.
            let mut inner = self.inner.lock();
            !std::mem::replace(&mut inner.quarantined, true)
        };
        if newly_quarantined {
            self.allocator.notify_waiters();
        }
    }

    /// Returns `true` if [`Self::quarantine`] has been called.
    pub fn is_quarantined(&self) -> bool {
        self.inner.lock().quarantined
    }

    /// Decommits unallocated pages in the buffer so the kernel can reclaim memory.
    pub fn clean_transfer_buffer(&self) {
        let inner = self.inner.lock();
        if !inner.quarantined {
            self.allocator.clean_transfer_buffer();
        }
    }

    fn pin_chunk_locked(&self, inner: &mut PinnedInner, chunk_idx: usize) {
        debug_assert!(!inner.quarantined);
        let chunk = &mut inner.chunks[chunk_idx];
        if chunk.pmt.is_some() {
            return;
        }
        let chunk_offset = chunk_idx * self.chunk_size;
        let chunk_len =
            std::cmp::min(self.chunk_size, self.allocator.buffer_source().size() - chunk_offset);
        let contiguity_usize = self.contiguity as usize;
        let paddr_start = chunk_offset / contiguity_usize;
        let num_paddrs = chunk_len.div_ceil(contiguity_usize);
        // SAFETY: We hold `inner` lock and `!inner.quarantined && chunk.pmt.is_none()`, so no other
        // thread is reading or writing to this slice of `paddrs`.
        let paddr_slice = unsafe {
            let ptr = self.paddrs[paddr_start].get();
            std::slice::from_raw_parts_mut(ptr, num_paddrs)
        };
        let options =
            zx::BtiOptions::PERM_READ | zx::BtiOptions::PERM_WRITE | zx::BtiOptions::COMPRESS;
        let vmo = self.allocator.vmo().expect("PinnedBufferAllocator requires an untrusted VMO");
        let pmt = self
            .bti
            .pin(options, &vmo, chunk_offset as u64, chunk_len as u64, paddr_slice)
            .unwrap_or_else(|status| {
                panic!("Failed to pin chunk {chunk_idx}: {status:?}");
            });
        chunk.pmt = Some(pmt);
    }

    fn allocate_and_pin_range(&self, size: usize) -> Result<Range<usize>, TryAllocatePinnedError> {
        let mut inner = self.inner.lock();
        if inner.quarantined {
            return Err(TryAllocatePinnedError::Quarantined);
        }
        let range =
            self.allocator.try_allocate_range(size).map_err(TryAllocatePinnedError::Unavailable)?;
        let start_chunk = range.start / self.chunk_size;
        let end_chunk = range.end.div_ceil(self.chunk_size);
        for chunk_idx in start_chunk..end_chunk {
            self.pin_chunk_locked(&mut inner, chunk_idx);
            inner.chunks[chunk_idx].ref_count += 1;
        }
        Ok(range)
    }

    fn try_allocate_pinned(&self, size: usize) -> Result<PinnedBuffer<'_>, TryAllocatePinnedError> {
        let range = self.allocate_and_pin_range(size)?;
        // SAFETY: `allocate_and_pin_range` guarantees that `range` is in bounds and does not
        // overlap with any other active allocations or `clean_range` calls, and `&self` keeps the
        // `BufferSource` mapping valid for the returned buffer's lifetime.
        let slice = unsafe { self.allocator.buffer_source().subslice_ptr(&range) };
        Ok(BufferImpl::new(slice, range, self))
    }

    pub fn try_allocate_buffer(&self, size: usize) -> Result<PinnedBuffer<'_>, EventListener> {
        match self.try_allocate_pinned(size) {
            Ok(buffer) => Ok(buffer),
            // Once quarantined, return an `EventListener` that will never be notified so async
            // `allocate_buffer` futures stay `Pending` until their scope cancels them rather than
            // panicking the driver host.
            Err(TryAllocatePinnedError::Quarantined) => Err(self.allocator.listen()),
            Err(TryAllocatePinnedError::Unavailable(listener)) => Err(listener),
        }
    }

    #[cfg(test)]
    pub fn allocate_buffer_sync(&self, size: usize) -> PinnedBuffer<'_> {
        loop {
            match self.try_allocate_pinned(size) {
                Ok(buffer) => return buffer,
                Err(TryAllocatePinnedError::Quarantined) => {
                    panic!("PinnedBufferAllocator is quarantined");
                }
                Err(TryAllocatePinnedError::Unavailable(listener)) => listener.wait(),
            }
        }
    }

    pub fn allocate_buffer(&self, size: usize) -> PinnedBufferFuture<'_> {
        BufferFuture::new(self, size)
    }

    fn try_allocate_buffer_owned(
        self: &Arc<Self>,
        size: usize,
    ) -> Result<OwnedBuffer, TryAllocatePinnedError> {
        let range = self.allocate_and_pin_range(size)?;
        // SAFETY: `allocate_and_pin_range` guarantees that `range` is in bounds and does not
        // overlap with any other active allocations or `clean_range` calls. Returning a
        // `BufferImpl` owning `self.clone()` (`Arc<Self>`) keeps `self.allocator`'s `BufferSource`
        // valid and mapped for the entire lifetime of the returned `OwnedBuffer`.
        let slice = unsafe { self.allocator.buffer_source().subslice_ptr_unbounded(&range) };
        Ok(BufferImpl::new(slice, range, self.clone()))
    }

    /// Allocates an [`OwnedBuffer`] of `size` bytes, blocking until pool space is available or
    /// returning `Err(Quarantined)` if [`Self::quarantine`] is called before or during the wait.
    pub fn allocate_buffer_sync_owned(
        self: &Arc<Self>,
        size: usize,
    ) -> Result<OwnedBuffer, Quarantined> {
        loop {
            match self.try_allocate_buffer_owned(size) {
                Ok(buffer) => return Ok(buffer),
                Err(TryAllocatePinnedError::Quarantined) => return Err(Quarantined),
                Err(TryAllocatePinnedError::Unavailable(listener)) => listener.wait(),
            }
        }
    }
}

impl Drop for PinnedBufferAllocator {
    fn drop(&mut self) {
        let inner = self.inner.get_mut();
        let quarantined = inner.quarantined;
        for chunk in &mut inner.chunks {
            // Always take `pmt`; when `quarantined` is true, dropping `pmt` without calling
            // `unpin()` closes the handle into Zircon BTI quarantine.
            if let Some(pmt) = chunk.pmt.take()
                && !quarantined
            {
                // SAFETY: Every `PinnedBuffer` borrows `&self` and every `OwnedBuffer` holds an
                // `Arc<Self>`, so all buffers allocated from `self` have already been dropped.
                // `!quarantined` confirms the caller did not mark hardware DMA as still active
                // before dropping the allocator.
                let _ = unsafe { pmt.unpin() };
            }
        }
    }
}

impl BufferAllocatorTrait for PinnedBufferAllocator {
    fn free_buffer(&self, range: Range<usize>) {
        let start_chunk = range.start / self.chunk_size;
        let end_chunk = range.end.div_ceil(self.chunk_size);
        let mut inner = self.inner.lock();
        let quarantined = inner.quarantined;
        // Never return freed ranges to `self.allocator` once quarantined: rogue hardware DMA may
        // still write to those physical pages, and returning them would wake parked waiters or let
        // a dynamic chunk (`chunk_idx > 0`) be re-pinned after quarantine. Freeing `range` first
        // while holding `self.inner` (before any new `allocate_and_pin_range` can acquire
        // `self.inner`) also ensures any chunk reaching `ref_count == 0` below is completely
        // unallocated in `self.allocator` when `clean_range` runs.
        if !quarantined {
            self.allocator.free_buffer(range);
        }
        for (chunk_idx, chunk) in
            inner.chunks.iter_mut().enumerate().take(end_chunk).skip(start_chunk)
        {
            assert!(chunk.ref_count > 0);
            chunk.ref_count -= 1;
            // The first chunk (chunk 0) remains pinned for the lifetime of the allocator.
            if chunk.ref_count == 0 && chunk_idx > 0 {
                // Always take `pmt` so dropping it closes the handle into Zircon BTI quarantine
                // when `quarantined` is true.
                let pmt = chunk.pmt.take();
                if !quarantined {
                    if let Some(pmt) = pmt {
                        // SAFETY: `chunk.ref_count == 0` under `self.inner`, so all buffers
                        // spanning this chunk have been dropped, and `!quarantined` confirms the
                        // caller did not mark hardware DMA as still active before teardown.
                        let _ = unsafe { pmt.unpin() };
                    }
                    let chunk_offset = chunk_idx * self.chunk_size;
                    let chunk_len = std::cmp::min(
                        self.chunk_size,
                        self.allocator.buffer_source().size() - chunk_offset,
                    );
                    // Zero/decommit the unpinned chunk so the kernel reclaims physical memory.
                    // SAFETY: `self.allocator.free_buffer(range)` above returned `range` to the
                    // buddy pool and `chunk.ref_count == 0` under `self.inner` (which also gates
                    // `allocate_and_pin_range`), so the entire chunk is unallocated and has no
                    // active `Buffer` slices, and `!quarantined` confirms hardware DMA is no longer
                    // accessing these pages.
                    unsafe {
                        self.allocator
                            .buffer_source()
                            .clean_range(chunk_offset..chunk_offset + chunk_len);
                    }
                }
            }
        }
    }

    fn identifier(&self) -> usize {
        std::ptr::from_ref(self).addr()
    }

    fn is_trusted(&self) -> bool {
        false
    }

    fn vmo(&self) -> Option<Arc<zx::Vmo>> {
        self.vmo()
    }

    fn paddrs(&self, range: &Range<usize>) -> Option<(&[zx_paddr_t], u64)> {
        let contiguity_usize = self.contiguity as usize;
        let start_page = range.start / contiguity_usize;
        let end_page = range.end.div_ceil(contiguity_usize);
        let num_paddrs = end_page - start_page;
        // SAFETY: The caller holds an active Buffer for `range`, which guarantees that the
        // chunks covering `range` have `ref_count > 0` (or `chunk_idx == 0`)
        // and are pinned with immutable paddrs.
        let slice = unsafe {
            let ptr = self.paddrs[start_page].get();
            std::slice::from_raw_parts(ptr, num_paddrs)
        };
        Some((slice, self.contiguity))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fake_bti::FakeBti;
    use futures::task::noop_waker_ref;
    use std::future::Future;
    use std::pin::{Pin, pin};
    use std::task::Context;
    use zx::Rights;

    #[fuchsia::test]
    async fn test_pinned_buffer() {
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        fake_bti.set_paddrs(&[4096, 8192]);
        let source = BufferSource::new(8192);
        // Chunk size of 4096 so 8192 bytes = 2 chunks. Always keep chunk 0 pinned.
        let allocator = Arc::new(PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            4096,
            4096,
        ));

        assert!(!allocator.is_trusted());
        assert!(allocator.vmo().is_some());
        assert!(BufferAllocatorTrait::vmo(allocator.as_ref()).is_some());

        // First allocation in chunk 0 (which is pre-pinned at initialization).
        let buf = allocator.allocate_buffer(512).await;
        assert_eq!(buf.range(), 0..512);
        assert_eq!(buf.contiguity(), Some(4096));
        assert_eq!(buf.paddrs(), Some(&[4096][..]));
        assert!(buf.try_as_slice().is_none());
        assert!(buf.vmo().is_some());

        // Second allocation in the same chunk shares the existing pin.
        let buf2 = allocator.allocate_buffer_sync(512);
        assert_eq!(buf2.range(), 512..1024);
        assert_eq!(buf2.contiguity(), Some(4096));
        assert_eq!(buf2.paddrs(), Some(&[4096][..]));

        // Allocation in chunk 1 pins chunk 1 dynamically.
        let buf_chunk1 = allocator.allocate_buffer_sync_owned(4096).unwrap();
        assert_eq!(buf_chunk1.range(), 4096..8192);
        assert_eq!(buf_chunk1.contiguity(), Some(4096));
        assert_eq!(buf_chunk1.paddrs(), Some(&[8192][..]));

        // Dropping buf_chunk1 unpins chunk 1 because chunk 1 > 0.
        std::mem::drop(buf_chunk1);

        // Dropping chunk 0 buffers leaves chunk 0 pinned because chunk 0 is always pinned.
        std::mem::drop(buf);
        std::mem::drop(buf2);

        // Next allocation reuses chunk 0 and is immediately pinned without touching chunk 1.
        let buf3 = allocator.allocate_buffer(512).await;
        assert_eq!(buf3.range(), 0..512);
        assert_eq!(buf3.contiguity(), Some(4096));
        assert_eq!(buf3.paddrs(), Some(&[4096][..]));
    }

    #[fuchsia::test]
    async fn test_spanning_chunks() {
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        fake_bti.set_paddrs(&[4096, 8192]);
        let source = BufferSource::new(8192);
        // Chunk size 4096, contiguity 4096 -> 2 chunks.
        let allocator = PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            4096,
            4096,
        );

        // An 8192-byte allocation spans across chunk 0 and chunk 1.
        let mut buf = allocator.allocate_buffer(8192).await;
        assert_eq!(buf.range(), 0..8192);
        assert_eq!(buf.contiguity(), Some(4096));
        assert_eq!(buf.paddrs(), Some(&[4096, 8192][..]));

        // Write and read data across both chunks.
        buf.as_mut_ptr_slice().fill(0xab);
        assert_eq!(buf.as_ptr_slice().to_vec(), vec![0xab; 8192]);

        // Dropping the spanning buffer unpins chunk 1 while chunk 0 remains pinned.
        std::mem::drop(buf);

        // Next allocation in chunk 0 is immediately available with chunk 0's paddr.
        let buf_c0 = allocator.allocate_buffer_sync(512);
        assert_eq!(buf_c0.range(), 0..512);
        assert_eq!(buf_c0.paddrs(), Some(&[4096][..]));
    }

    #[fuchsia::test]
    async fn test_multiple_chunks_independent_lifecycle() {
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        // Chunk 0 gets 0x1000 at init.
        // Chunk 1 gets 0x2000 on first pin.
        // Chunk 2 gets 0x3000 on pin.
        // Chunk 1 gets 0x4000 on repin.
        fake_bti.set_paddrs(&[0x1000, 0x2000, 0x3000, 0x4000]);
        let source = BufferSource::new(16384);
        // 4 chunks of 4096 bytes.
        let allocator = PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            4096,
            4096,
        );

        // Fill chunk 0.
        let buf0 = allocator.allocate_buffer_sync(4096);
        assert_eq!(buf0.paddrs(), Some(&[0x1000][..]));

        // Allocate in chunk 1 and chunk 2.
        let buf1 = allocator.allocate_buffer_sync(4096);
        assert_eq!(buf1.paddrs(), Some(&[0x2000][..]));
        let buf2 = allocator.allocate_buffer_sync(4096);
        assert_eq!(buf2.paddrs(), Some(&[0x3000][..]));

        // Drop buf1: chunk 1 is unpinned, but chunk 2 remains pinned.
        std::mem::drop(buf1);
        assert_eq!(buf2.paddrs(), Some(&[0x3000][..]));

        // Allocate again: lowest-offset-first reuses chunk 1, dynamically re-pinning it.
        let buf1_again = allocator.allocate_buffer_sync(4096);
        assert_eq!(buf1_again.range(), 4096..8192);
        assert_eq!(buf1_again.paddrs(), Some(&[0x4000][..]));

        // Dropping buf2 unpins chunk 2.
        std::mem::drop(buf2);

        // Dropping buf1_again unpins chunk 1.
        std::mem::drop(buf1_again);

        // Dropping buf0 leaves chunk 0 pinned.
        std::mem::drop(buf0);

        // Chunk 0 is still pinned and retains 0x1000.
        let buf0_again = allocator.allocate_buffer_sync(512);
        assert_eq!(buf0_again.paddrs(), Some(&[0x1000][..]));
    }

    #[fuchsia::test]
    async fn test_clean_transfer_buffer() {
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        fake_bti.set_paddrs(&[4096, 8192]);
        let source = BufferSource::new(8192);
        let allocator = PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            4096,
            4096,
        );

        let buf = allocator.allocate_buffer(4096).await;
        // Clean unallocated memory while a buffer is active.
        allocator.clean_transfer_buffer();
        // Buffer is still valid and usable.
        assert_eq!(buf.paddrs(), Some(&[4096][..]));
    }

    #[fuchsia::test]
    async fn test_concurrent_pinned_allocations() {
        use fuchsia_async as fasync;
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        let source = BufferSource::new(16384);
        let allocator = Arc::new(PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            4096,
            4096,
        ));

        let mut tasks = Vec::new();
        for i in 0..8 {
            let alloc = allocator.clone();
            tasks.push(async move {
                let mut buf = alloc.allocate_buffer(512).await;
                assert!(buf.paddrs().is_some());
                buf.as_mut_ptr_slice().fill(i as u8);
                fasync::Timer::new(std::time::Duration::from_millis(5)).await;
                assert_eq!(buf.as_ptr_slice().to_vec(), vec![i as u8; 512]);
            });
        }
        futures::future::join_all(tasks).await;
    }

    #[fuchsia::test]
    async fn test_buffer_subslicing() {
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        fake_bti.set_paddrs(&[4096]);
        let source = BufferSource::new(4096);
        let allocator = PinnedBufferAllocator::new(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            4096,
        );

        let mut buf = allocator.allocate_buffer(1024).await;
        buf.as_mut_ptr_slice().fill(0x77);

        let sub_ref = buf.subslice(100..200);
        assert_eq!(sub_ref.len(), 100);
        assert_eq!(sub_ref.to_vec(), vec![0x77; 100]);

        let buf_ref = buf.as_ref();
        let (left, right) = buf_ref.split_at(512);
        assert_eq!(left.len(), 512);
        assert_eq!(right.len(), 512);
    }

    #[fuchsia::test]
    async fn test_u64_max_contiguity_clamped_to_chunk_size() {
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        fake_bti.set_paddrs(&[0x22_0000, 0x35_0000]);
        let source = BufferSource::new(8192);
        let allocator = PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            u64::MAX,
            4096,
        );
        assert_eq!(allocator.contiguity(), 4096);

        let buf = allocator.allocate_buffer(8192).await;
        assert_eq!(buf.range(), 0..8192);
        assert_eq!(buf.contiguity(), Some(4096));
        assert_eq!(buf.paddrs(), Some(&[0x22_0000, 0x35_0000][..]));
    }

    #[fuchsia::test]
    fn test_unquarantined_drop_unpins_all_chunks() {
        let page_size = zx::system_get_page_size() as usize;
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        fake_bti.set_paddrs(&[page_size, 2 * page_size]);
        let source = BufferSource::new(2 * page_size);
        let allocator = Arc::new(PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            page_size as u64,
            page_size,
        ));
        assert!(!allocator.is_quarantined());
        assert_eq!(fake_bti.info().unwrap().pmo_count, 1);

        let buf0 = allocator.allocate_buffer_sync_owned(page_size).unwrap();
        let mut buf1 = allocator.allocate_buffer_sync_owned(page_size).unwrap();
        buf1.as_mut_ptr_slice().fill(0xab);
        assert_eq!(fake_bti.info().unwrap().pmo_count, 2);

        let vmo = allocator.vmo().unwrap();

        // Dropping chunk 1's buffer unpins chunk 1 and zeroes its pages.
        drop(buf1);
        assert_eq!(fake_bti.info().unwrap().pmo_count, 1);
        let mut chunk1_bytes = vec![0xffu8; page_size];
        vmo.read(&mut chunk1_bytes, page_size as u64).unwrap();
        assert_eq!(chunk1_bytes, vec![0u8; page_size]);

        // Dropping chunk 0's buffer and the allocator unpins chunk 0 as well.
        drop(buf0);
        drop(allocator);
        let info = fake_bti.info().unwrap();
        assert_eq!(info.pmo_count, 0);
        assert_eq!(info.quarantine_count, 0);
        let pinned = fake_bti.get_pinned_vmo();
        assert!(pinned.find_phys(page_size).is_none());
        assert!(pinned.find_phys(2 * page_size).is_none());
    }

    #[fuchsia::test]
    fn test_quarantine_closes_pmts_without_unpin() {
        let page_size = zx::system_get_page_size() as usize;
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        fake_bti.set_paddrs(&[page_size, 2 * page_size]);
        let source = BufferSource::new(2 * page_size);
        let allocator = Arc::new(PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            page_size as u64,
            page_size,
        ));
        assert!(!allocator.is_quarantined());
        assert_eq!(fake_bti.info().unwrap().pmo_count, 1);

        // Allocate buffers across chunk 0 and chunk 1 so both chunks are pinned.
        let buf0 = allocator.allocate_buffer_sync_owned(page_size).unwrap();
        let mut buf1 = allocator.allocate_buffer_sync_owned(page_size).unwrap();
        buf1.as_mut_ptr_slice().fill(0xcd);
        assert_eq!(fake_bti.info().unwrap().pmo_count, 2);

        let vmo = allocator.vmo().unwrap();

        allocator.quarantine();
        assert!(allocator.is_quarantined());

        // Dropping chunk 1's buffer closes its PMT without calling zx_pmt_unpin and skips zeroing
        // chunk 1's pages while hardware DMA may still be active.
        drop(buf1);
        assert_eq!(fake_bti.info().unwrap().pmo_count, 2);
        let mut chunk1_bytes = vec![0u8; page_size];
        vmo.read(&mut chunk1_bytes, page_size as u64).unwrap();
        assert_eq!(chunk1_bytes, vec![0xcdu8; page_size]);

        // Even an explicit clean_transfer_buffer() is a no-op once quarantined.
        allocator.clean_transfer_buffer();
        vmo.read(&mut chunk1_bytes, page_size as u64).unwrap();
        assert_eq!(chunk1_bytes, vec![0xcdu8; page_size]);

        // Dropping chunk 0's buffer and the allocator closes chunk 0's PMT without calling
        // zx_pmt_unpin, leaving both PMTs quarantined on the BTI (FakeBti retains pmo_count == 2
        // when PMTs are closed without zx_pmt_unpin; a real Zircon BTI reports pmo_count == 2 and
        // quarantine_count == 2).
        drop(buf0);
        drop(allocator);
        let info = fake_bti.info().unwrap();
        assert_eq!(info.pmo_count, 2);
        let pinned = fake_bti.get_pinned_vmo();
        assert!(pinned.find_phys(page_size).is_some());
        assert!(pinned.find_phys(2 * page_size).is_some());
    }

    #[fuchsia::test]
    fn test_quarantine_prevents_recycling_repinning_and_wakes_parked_waiter() {
        let page_size = zx::system_get_page_size() as usize;
        let fake_bti = FakeBti::create().expect("failed to create fake BTI");
        // Provide exactly two addresses (chunk 0 + chunk 1); any post-quarantine re-pin attempt
        // on chunk 1 would fail with ZX_ERR_OUT_OF_RANGE and panic.
        fake_bti.set_paddrs(&[page_size, 2 * page_size]);
        let source = BufferSource::new(2 * page_size);
        let allocator = Arc::new(PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            page_size as u64,
            page_size,
        ));

        let buf0 = allocator.allocate_buffer_sync_owned(page_size).expect("chunk 0 alloc");
        let half_page = page_size / 2;
        let buf1a = allocator.allocate_buffer_sync_owned(half_page).expect("chunk 1a alloc");
        let buf1b = allocator.allocate_buffer_sync_owned(half_page).expect("chunk 1b alloc");

        // Deterministically register and park both an owned waiter and an async `allocate_buffer`
        // future on the exhausted pool before quarantining.
        let mut listener = match allocator.try_allocate_buffer_owned(half_page) {
            Err(TryAllocatePinnedError::Unavailable(listener)) => listener,
            other => panic!("expected Unavailable, got {other:?}"),
        };
        let mut cx = Context::from_waker(noop_waker_ref());
        assert!(Pin::new(&mut listener).poll(&mut cx).is_pending());
        let mut async_fut = pin!(allocator.allocate_buffer(half_page));
        assert!(async_fut.as_mut().poll(&mut cx).is_pending());

        // Quarantining notifies `allocate_buffer_sync_owned` listeners immediately without
        // recycling wedged pages, while async `allocate_buffer` futures stay `Pending` until
        // cancelled rather than panicking.
        allocator.quarantine();
        assert!(Pin::new(&mut listener).poll(&mut cx).is_ready());
        assert_eq!(allocator.allocate_buffer_sync_owned(half_page).unwrap_err(), Quarantined);
        assert!(async_fut.as_mut().poll(&mut cx).is_pending());
        allocator.quarantine();
        assert!(async_fut.as_mut().poll(&mut cx).is_pending());

        // Dropping multiple wedged buffers in chunk 1 (`ref_count` 2 -> 1 -> 0) and chunk 0 must
        // NOT return their ranges to the buddy pool or re-pin chunk 1.
        drop(buf1a);
        drop(buf1b);
        drop(buf0);
        assert!(async_fut.as_mut().poll(&mut cx).is_pending());
        assert!(pin!(allocator.allocate_buffer(half_page)).poll(&mut cx).is_pending());
        assert!(matches!(
            allocator.try_allocate_buffer_owned(half_page),
            Err(TryAllocatePinnedError::Quarantined)
        ));
        assert_eq!(allocator.allocate_buffer_sync_owned(half_page).unwrap_err(), Quarantined);
        assert_eq!(fake_bti.info().unwrap().pmo_count, 2);
    }
}
