// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::buffer::{BufferAllocator, OwnedBuffer};
use anyhow::Error;
use fuchsia_sync::Mutex;
use std::fmt::Debug;
use std::ops::Range;
use std::ptr::slice_from_raw_parts_mut;
use std::sync::Arc;
use storage_ptr_slice::MutPtrByteSlice;

type CompletionCallback = Box<dyn FnOnce(Result<OwnedBuffer, Error>) + Send>;

enum State {
    /// Initial state while `split`'s closure `f` is executing. If an error is reported before
    /// `f` finishes, `failed` records that error.
    Pending { failed: Option<Error> },
    /// `f` succeeded; all sub-operations are in flight.
    Dispatched { callback: CompletionCallback },
    /// An error occurred or the callback has already been invoked.
    Completed,
}

struct SplittableBufferInner {
    state: Mutex<State>,
    // Raw allocation decomposed from the parent `OwnedBuffer` so the parent `MutPtrByteSlice` is
    // dropped before any child `MutPtrByteSlice` is created, while retaining ownership of `range`
    // (and any underlying `PinnedBufferAllocator` chunk pins) until every child `OwnedBuffer`,
    // `SubHandle`, and `SplittableBuffer` has dropped.
    ptr: *mut u8,
    range: Range<usize>,
    allocator: Arc<dyn BufferAllocator>,
}

// SAFETY: `state`, `range`, and `allocator` are `Send + Sync`, and `ptr` points into the backing
// `BufferSource` allocation owned by `(range, allocator)` (which is `Send + Sync`). `ptr` is only
// used in `Drop` once exclusive `&mut self` proves every `SplittableBuffer`, child `OwnedBuffer`,
// and `SubHandle` has already dropped.
unsafe impl Send for SplittableBufferInner {}
unsafe impl Sync for SplittableBufferInner {}

impl SplittableBufferInner {
    fn fail(&self, make_err: impl FnOnce() -> Error) {
        let callback = {
            let mut guard = self.state.lock();
            match &mut *guard {
                State::Pending { failed } => {
                    failed.get_or_insert_with(make_err);
                    return;
                }
                State::Dispatched { .. } => {
                    let State::Dispatched { callback } =
                        std::mem::replace(&mut *guard, State::Completed)
                    else {
                        unreachable!();
                    };
                    Some(callback)
                }
                State::Completed => None,
            }
        };
        if let Some(callback) = callback {
            (callback)(Err(make_err()));
        }
    }
}

impl Debug for SplittableBufferInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SplittableBufferInner").finish_non_exhaustive()
    }
}

impl BufferAllocator for SplittableBufferInner {
    fn free_buffer(&self, _range: Range<usize>) {
        // No-op: Dropping the child `OwnedBuffer` drops its `Arc<dyn BufferAllocator>`,
        // which automatically decrements the `Arc` reference count of `SplittableBufferInner`.
    }

    fn identifier(&self) -> usize {
        self.allocator.identifier()
    }

    fn is_trusted(&self) -> bool {
        self.allocator.is_trusted()
    }

    #[cfg(target_os = "fuchsia")]
    fn vmo(&self) -> Option<Arc<zx::Vmo>> {
        self.allocator.vmo()
    }

    #[cfg(target_os = "fuchsia")]
    fn paddrs(&self, range: &Range<usize>) -> Option<(&[zx::sys::zx_paddr_t], u64)> {
        self.allocator.paddrs(range)
    }
}

impl Drop for SplittableBufferInner {
    fn drop(&mut self) {
        let range = self.range.clone();
        match std::mem::replace(self.state.get_mut(), State::Completed) {
            State::Dispatched { callback } => {
                // SAFETY: `Drop` runs only after every `SplittableBuffer`, child `OwnedBuffer`,
                // and `SubHandle` holding `Arc<SplittableBufferInner>` has dropped, so no child
                // `MutPtrByteSlice` or `PtrByteSlice` over `self.ptr..self.ptr + range.len()`
                // remains active, and `self.allocator` kept the backing allocation valid for
                // `'static`. Reconstructing `OwnedBuffer` transfers ownership of `range` back to
                // `OwnedBuffer::drop`.
                let slice = unsafe {
                    MutPtrByteSlice::new(slice_from_raw_parts_mut(self.ptr, range.len()))
                };
                let parent_buffer = OwnedBuffer::new(slice, range, self.allocator.clone());
                (callback)(Ok(parent_buffer));
            }
            State::Pending { .. } | State::Completed => {
                self.allocator.free_buffer(range);
            }
        }
    }
}

/// A handle for an individual in-flight sub-read operation.
///
/// Must be consumed via [`merge`] on completion. If dropped before `merge` is called, it
/// automatically fails the parent `SplittableBuffer` operation.
#[derive(Debug)]
pub struct SubHandle {
    inner: Arc<SplittableBufferInner>,
    completed: bool,
}

impl SubHandle {
    /// Invoked in sub-read callbacks. If `f()` returns `Err(e)`, disarms the callback and delivers
    /// `Err(e)` immediately.
    pub fn merge(mut self, f: impl FnOnce() -> Result<(), Error>) {
        self.completed = true;
        if let Err(e) = f() {
            self.inner.fail(move || e);
        }
    }
}

impl Drop for SubHandle {
    fn drop(&mut self) {
        if !self.completed {
            self.inner.fail(|| anyhow::anyhow!("Read sub-request dropped before completion"));
        }
    }
}

/// A wrapper around `OwnedBuffer` that allows carving out independent child `OwnedBuffer`s
/// and delivering the reconstructed original `OwnedBuffer` to a completion callback once all child
/// buffers have been dropped.
#[derive(Debug)]
pub struct SplittableBuffer {
    inner: Arc<SplittableBufferInner>,
    offset: usize,
}

impl SplittableBuffer {
    /// Returns the remaining unallocated range available for splitting.
    pub fn remaining_range(&self) -> Range<usize> {
        (self.inner.range.start + self.offset)..self.inner.range.end
    }

    /// Zeroes the next `len` bytes in the buffer and advances the offset.
    ///
    /// # Panics
    ///
    /// Panics if `len` exceeds `remaining_range().len()`.
    pub fn fill_zeros(&mut self, len: usize) {
        assert!(len <= self.remaining_range().len());
        let offset = self.offset;
        self.offset += len;

        // SAFETY: `assert!(len <= self.remaining_range().len())` guarantees
        // `self.inner.ptr.add(offset)..self.inner.ptr.add(offset + len)` lies within the unsplit
        // suffix of `self.inner`'s allocation, which remains allocated and exclusively owned by
        // `self` (disjoint from all previously carved prefixes) for the call.
        unsafe {
            std::ptr::write_bytes(self.inner.ptr.add(offset), 0, len);
        }
    }

    /// Carves out the first `len` bytes of the remaining unsplit buffer as an `OwnedBuffer`
    /// along with a [`SubHandle`] to track its asynchronous completion.
    ///
    /// # Panics
    ///
    /// Panics if `len` exceeds `remaining_range().len()`.
    pub fn take_prefix(&mut self, len: usize) -> (OwnedBuffer, SubHandle) {
        let remaining_range = self.remaining_range();
        assert!(len <= remaining_range.len());
        let child_range = remaining_range.start..(remaining_range.start + len);
        let offset = self.offset;
        self.offset += len;

        // SAFETY: `assert!(len <= remaining_range.len())` and advancing `self.offset` guarantee
        // `child_range` (`self.inner.ptr.add(offset)..self.inner.ptr.add(offset + len)`) lies
        // within `self.inner`'s allocation and never overlaps with any other carved prefix or
        // `fill_zeros` range, while the parent `OwnedBuffer`'s `MutPtrByteSlice` was already
        // dropped in `OwnedBuffer::split`. The returned `OwnedBuffer` holds
        // `Arc<SplittableBufferInner>`, which retains the backing allocation until every child
        // `OwnedBuffer` and `SubHandle` has dropped, keeping the memory live and valid for
        // `'static`.
        let slice = unsafe {
            MutPtrByteSlice::new(slice_from_raw_parts_mut(self.inner.ptr.add(offset), len))
        };
        let buffer =
            OwnedBuffer::new(slice, child_range, self.inner.clone() as Arc<dyn BufferAllocator>);
        let sub_handle = SubHandle { inner: self.inner.clone(), completed: false };
        (buffer, sub_handle)
    }
}

impl OwnedBuffer {
    /// Splits the buffer into one or more child `OwnedBuffer`s via `f`.
    ///
    /// When all child `OwnedBuffer`s and [`SubHandle`]s drop, the merged parent buffer is
    /// automatically delivered to `on_complete(Ok(parent_buffer))`. If an error occurs via `f`
    /// or during sub-operation execution, `on_complete(Err(e))` is delivered (or `Err(e)` is
    /// returned directly from `split` if `f` itself returned `Err`), while the parent allocation
    /// remains live until all already-created child `OwnedBuffer`s and `SubHandle`s drop.
    pub fn split<R>(
        self,
        f: impl FnOnce(&mut SplittableBuffer) -> Result<R, Error>,
        on_complete: impl FnOnce(Result<OwnedBuffer, Error>) + Send + 'static,
    ) -> Result<R, Error> {
        let (ptr, range, allocator) = self.into_raw_parts();
        let inner = Arc::new(SplittableBufferInner {
            state: Mutex::new(State::Pending { failed: None }),
            ptr,
            range,
            allocator,
        });
        let mut splittable = SplittableBuffer { inner: inner.clone(), offset: 0 };
        let res = f(&mut splittable);
        drop(splittable);
        match res {
            Ok(val) => {
                let failed = {
                    let mut guard = inner.state.lock();
                    match std::mem::replace(&mut *guard, State::Completed) {
                        State::Pending { failed: Some(e) } => Some(e),
                        State::Pending { failed: None } => {
                            *guard = State::Dispatched { callback: Box::new(on_complete) };
                            return Ok(val);
                        }
                        State::Dispatched { .. } | State::Completed => unreachable!(),
                    }
                };
                if let Some(e) = failed {
                    on_complete(Err(e));
                }
                Ok(val)
            }
            Err(e) => {
                *inner.state.lock() = State::Completed;
                Err(e)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer_allocator::{BufferAllocator as PoolBufferAllocator, BufferSource};
    #[cfg(target_os = "fuchsia")]
    use crate::pinned_buffer_allocator::PinnedBufferAllocator;
    use anyhow::anyhow;
    #[cfg(target_os = "fuchsia")]
    use fake_bti::FakeBti;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use storage_units::BlockSize;
    #[cfg(target_os = "fuchsia")]
    use zx::Rights;

    #[fuchsia::test]
    async fn test_splittable_buffer_with_callback_success() {
        let source = BufferSource::new(4096);
        let pool = Arc::new(PoolBufferAllocator::new(BlockSize::SIZE_512B, source));
        let owned = pool.allocate_buffer_sync_owned(2048);

        let completed = Arc::new(AtomicBool::new(false));
        let completed_clone = completed.clone();

        let mut sub1_opt = None;
        let mut sub2_opt = None;
        let mut child1_opt = None;
        let mut child2_opt = None;

        owned
            .split(
                |splittable| {
                    let (mut child1, sub1) = splittable.take_prefix(1024);
                    let (mut child2, sub2) = splittable.take_prefix(1024);
                    child1.as_mut_ptr_slice().fill(0x11);
                    child2.as_mut_ptr_slice().fill(0x22);
                    sub1_opt = Some(sub1);
                    sub2_opt = Some(sub2);
                    child1_opt = Some(child1);
                    child2_opt = Some(child2);
                    Ok(())
                },
                move |res| {
                    let merged = res.expect("must succeed");
                    assert_eq!(merged.len(), 2048);
                    assert!(
                        merged.as_ptr_slice().subslice(0..1024).iter_as::<u8>().all(|b| b == 0x11)
                    );
                    assert!(
                        merged
                            .as_ptr_slice()
                            .subslice(1024..2048)
                            .iter_as::<u8>()
                            .all(|b| b == 0x22)
                    );
                    completed_clone.store(true, Ordering::Relaxed);
                },
            )
            .unwrap();

        let sub1 = sub1_opt.unwrap();
        let sub2 = sub2_opt.unwrap();
        let child1 = child1_opt.unwrap();
        let child2 = child2_opt.unwrap();

        sub1.merge(|| Ok(()));
        drop(child1);
        assert!(!completed.load(Ordering::Relaxed));

        // When child2 drops and sub2 is merged, all references are gone and callback is fired.
        sub2.merge(|| Ok(()));
        drop(child2);
        assert!(completed.load(Ordering::Relaxed));
    }

    #[fuchsia::test]
    async fn test_splittable_buffer_with_callback_async_error() {
        let source = BufferSource::new(4096);
        let pool = Arc::new(PoolBufferAllocator::new(BlockSize::SIZE_512B, source));
        let owned = pool.allocate_buffer_sync_owned(2048);

        let err_received = Arc::new(AtomicBool::new(false));
        let err_clone = err_received.clone();

        let mut sub1_opt = None;
        let mut sub2_opt = None;
        let mut child1_opt = None;
        let mut child2_opt = None;

        owned
            .split(
                |splittable| {
                    let (child1, sub1) = splittable.take_prefix(1024);
                    let (child2, sub2) = splittable.take_prefix(1024);
                    sub1_opt = Some(sub1);
                    sub2_opt = Some(sub2);
                    child1_opt = Some(child1);
                    child2_opt = Some(child2);
                    Ok(())
                },
                move |res| {
                    assert!(res.is_err());
                    err_clone.store(true, Ordering::Relaxed);
                },
            )
            .unwrap();

        let sub1 = sub1_opt.unwrap();
        let sub2 = sub2_opt.unwrap();
        let child1 = child1_opt.unwrap();
        let child2 = child2_opt.unwrap();

        // Merge error from chunk 1:
        sub1.merge(|| Err(anyhow!("chunk 1 failure")));
        assert!(err_received.load(Ordering::Relaxed));

        // Chunk 2 drops later without error, but callback was already consumed:
        drop(child1);
        drop(child2);
        sub2.merge(|| Ok(()));
    }

    #[fuchsia::test]
    async fn test_splittable_buffer_sub_handle_dropped_fails_operation() {
        let source = BufferSource::new(4096);
        let pool = Arc::new(PoolBufferAllocator::new(BlockSize::SIZE_512B, source));
        let owned = pool.allocate_buffer_sync_owned(2048);

        let err_received = Arc::new(AtomicBool::new(false));
        let err_clone = err_received.clone();

        let mut sub1 = None;
        let mut child1 = None;
        owned
            .split(
                |splittable| {
                    let (c, s) = splittable.take_prefix(1024);
                    child1 = Some(c);
                    sub1 = Some(s);
                    Ok(())
                },
                move |res| {
                    assert!(res.is_err());
                    err_clone.store(true, Ordering::Relaxed);
                },
            )
            .unwrap();

        drop(child1);

        // sub1 is dropped without calling merge:
        drop(sub1);
        assert!(err_received.load(Ordering::Relaxed));
    }

    #[fuchsia::test]
    async fn test_splittable_buffer_sync_error() {
        let source = BufferSource::new(4096);
        let pool = Arc::new(PoolBufferAllocator::new(BlockSize::SIZE_512B, source));
        let owned = pool.allocate_buffer_sync_owned(2048);

        let callback_called = Arc::new(AtomicBool::new(false));
        let callback_clone = callback_called.clone();

        let mut sub1 = None;
        let mut child1 = None;
        let res: Result<(), _> = owned.split(
            |splittable| {
                let (c, s) = splittable.take_prefix(1024);
                child1 = Some(c);
                sub1 = Some(s);
                Err(anyhow!("synchronous dispatch failure"))
            },
            move |_res| {
                callback_clone.store(true, Ordering::Relaxed);
            },
        );

        assert!(res.is_err());
        drop(child1);
        drop(sub1);
        assert!(!callback_called.load(Ordering::Relaxed));
    }

    #[fuchsia::test]
    async fn test_splittable_buffer_fill_zeros() {
        let source = BufferSource::new(4096);
        let pool = Arc::new(PoolBufferAllocator::new(BlockSize::SIZE_512B, source));
        let owned = pool.allocate_buffer_sync_owned(2048);

        owned
            .split(
                |splittable| {
                    splittable.fill_zeros(2048);
                    Ok(())
                },
                |res| {
                    let buffer = res.unwrap();
                    assert_eq!(buffer.len(), 2048);
                    assert!(buffer.as_ptr_slice().iter_as::<u8>().all(|b| b == 0));
                },
            )
            .unwrap();
    }

    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test]
    async fn test_splittable_buffer_preserves_vmo_and_paddrs() {
        let fake_bti = FakeBti::create().unwrap();
        fake_bti.set_paddrs(&[4096, 8192]);
        let source = BufferSource::new(8192);
        let allocator = Arc::new(PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_4KIB,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            4096,
            8192,
        ));
        let owned = allocator.allocate_buffer_sync_owned(8192).unwrap();
        let expected_vmo_koid = owned.vmo().unwrap().koid().unwrap();
        let expected_paddrs: Vec<_> = owned.paddrs().unwrap().to_vec();

        owned
            .split(
                |splittable| {
                    let (child1, sub1) = splittable.take_prefix(4096);
                    let (child2, sub2) = splittable.take_prefix(4096);
                    assert_eq!(child1.vmo().unwrap().koid().unwrap(), expected_vmo_koid);
                    assert_eq!(child2.vmo().unwrap().koid().unwrap(), expected_vmo_koid);
                    assert_eq!(child1.contiguity(), Some(4096));
                    assert_eq!(child2.contiguity(), Some(4096));
                    assert_eq!(child1.paddrs().unwrap(), &expected_paddrs[0..1]);
                    assert_eq!(child2.paddrs().unwrap(), &expected_paddrs[1..2]);
                    sub1.merge(|| Ok(()));
                    sub2.merge(|| Ok(()));
                    Ok(())
                },
                |res| {
                    assert!(res.is_ok());
                },
            )
            .unwrap();
    }

    #[fuchsia::test]
    async fn test_splittable_buffer_retains_parent_until_children_drop_on_errors() {
        let source = BufferSource::new(2048);
        let pool = Arc::new(PoolBufferAllocator::new(BlockSize::SIZE_512B, source));

        // (a) `f` returns `Err` after carving `child_0`.
        {
            let parent = pool.allocate_buffer_sync_owned(2048);
            let callback_calls = Arc::new(AtomicUsize::new(0));
            let callback_calls_clone = callback_calls.clone();
            let mut child0_opt = None;
            let mut sub0_opt = None;

            let res: Result<(), _> = parent.split(
                |splittable| {
                    let (mut child0, sub0) = splittable.take_prefix(1024);
                    child0.as_mut_ptr_slice().fill(0x5a);
                    child0_opt = Some(child0);
                    sub0_opt = Some(sub0);
                    Err(anyhow!("extent 1 sync validation failed"))
                },
                move |_| {
                    callback_calls_clone.fetch_add(1, Ordering::SeqCst);
                },
            );
            assert!(res.is_err());
            assert_eq!(callback_calls.load(Ordering::SeqCst), 0);

            let child0 = child0_opt.unwrap();
            let sub0 = sub0_opt.unwrap();
            // `parent` must still occupy the pool while `child0` is alive.
            assert!(pool.try_allocate_buffer(512).is_err());
            sub0.merge(|| Ok(()));
            assert!(pool.try_allocate_buffer(512).is_err());

            drop(child0);
            assert_eq!(callback_calls.load(Ordering::SeqCst), 0);
            assert!(pool.try_allocate_buffer(2048).is_ok());
        }

        // (b) `State::Pending { failed: Some }` recorded synchronously during `f`.
        {
            let parent = pool.allocate_buffer_sync_owned(2048);
            let callback_calls = Arc::new(AtomicUsize::new(0));
            let callback_calls_clone = callback_calls.clone();
            let mut child0_opt = None;
            let mut sub0_opt = None;

            parent
                .split(
                    |splittable| {
                        let (child0, sub0) = splittable.take_prefix(1024);
                        let (child1, sub1) = splittable.take_prefix(1024);
                        sub1.merge(|| Err(anyhow!("sync failure on extent 1 during f")));
                        drop(child1);
                        child0_opt = Some(child0);
                        sub0_opt = Some(sub0);
                        Ok(())
                    },
                    move |res| {
                        assert!(res.is_err());
                        callback_calls_clone.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .unwrap();
            assert_eq!(callback_calls.load(Ordering::SeqCst), 1);

            let child0 = child0_opt.unwrap();
            let sub0 = sub0_opt.unwrap();
            assert!(pool.try_allocate_buffer(512).is_err());
            sub0.merge(|| Ok(()));
            assert!(pool.try_allocate_buffer(512).is_err());

            drop(child0);
            assert_eq!(callback_calls.load(Ordering::SeqCst), 1);
            assert!(pool.try_allocate_buffer(2048).is_ok());
        }

        // (c) Async `SubHandle::merge(Err)` after `Dispatched`, plus dropping a sibling
        // `SubHandle` inside `on_complete` (verifying `state` lock is not held across callback).
        {
            let parent = pool.allocate_buffer_sync_owned(2048);
            let callback_calls = Arc::new(AtomicUsize::new(0));
            let callback_calls_clone = callback_calls.clone();
            let sibling_sub_slot: Arc<Mutex<Option<SubHandle>>> = Arc::new(Mutex::new(None));
            let sibling_sub_slot_clone = sibling_sub_slot.clone();
            let mut child0_opt = None;
            let mut child1_opt = None;
            let mut sub1_opt = None;

            parent
                .split(
                    |splittable| {
                        let (child0, sub0) = splittable.take_prefix(1024);
                        let (child1, sub1) = splittable.take_prefix(1024);
                        *sibling_sub_slot.lock() = Some(sub0);
                        child0_opt = Some(child0);
                        child1_opt = Some(child1);
                        sub1_opt = Some(sub1);
                        Ok(())
                    },
                    move |res| {
                        assert!(res.is_err());
                        // Dropping `sub0` inside `on_complete` re-enters `SubHandle::drop` ->
                        // `inner.state.lock()`, proving `merge` released the lock first.
                        drop(sibling_sub_slot_clone.lock().take());
                        callback_calls_clone.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .unwrap();

            let child0 = child0_opt.unwrap();
            let child1 = child1_opt.unwrap();
            let sub1 = sub1_opt.unwrap();

            sub1.merge(|| Err(anyhow!("extent 1 media error")));
            drop(child1);
            assert_eq!(callback_calls.load(Ordering::SeqCst), 1);
            // `child0` is still in flight, so `parent` remains allocated in the pool.
            assert!(pool.try_allocate_buffer(512).is_err());

            drop(child0);
            assert_eq!(callback_calls.load(Ordering::SeqCst), 1);
            assert!(pool.try_allocate_buffer(2048).is_ok());
        }
    }

    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test]
    async fn test_splittable_buffer_keeps_dynamic_chunk_pinned_until_children_drop_on_errors() {
        let page_size = zx::system_get_page_size() as usize;
        let fake_bti = FakeBti::create().unwrap();
        // 1 pin for chunk 0 at init + 3 pins of chunk 1 across cases (a), (b), and (c).
        fake_bti.set_paddrs(&[page_size, 2 * page_size, 3 * page_size, 4 * page_size]);
        let source = BufferSource::new(2 * page_size);
        let allocator = Arc::new(PinnedBufferAllocator::with_chunk_size(
            BlockSize::SIZE_512B,
            source,
            fake_bti.duplicate_handle(Rights::SAME_RIGHTS).unwrap(),
            page_size as u64,
            page_size,
        ));
        // Hold chunk 0 full so every `parent` below allocates in dynamic chunk 1.
        let _chunk0_guard = allocator.allocate_buffer_sync_owned(page_size).unwrap();
        assert_eq!(fake_bti.info().unwrap().pmo_count, 1);
        let vmo = allocator.vmo().unwrap();
        let half = page_size / 2;

        // (a) `f` returns `Err` while `child0` is still in flight on chunk 1.
        {
            let parent = allocator.allocate_buffer_sync_owned(page_size).unwrap();
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);
            let mut child0_opt = None;
            let mut sub0_opt = None;

            let res: Result<(), _> = parent.split(
                |splittable| {
                    let (mut child0, sub0) = splittable.take_prefix(half);
                    child0.as_mut_ptr_slice().fill(0x5a);
                    child0_opt = Some(child0);
                    sub0_opt = Some(sub0);
                    Err(anyhow!("sync dispatch error on extent 1"))
                },
                |_| panic!("on_complete must not run when f returns Err"),
            );
            assert!(res.is_err());

            let child0 = child0_opt.unwrap();
            let sub0 = sub0_opt.unwrap();
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);
            assert!(fake_bti.get_pinned_vmo().find_phys(2 * page_size).is_some());
            let mut bytes = vec![0u8; half];
            vmo.read(&mut bytes, page_size as u64).unwrap();
            assert_eq!(bytes, vec![0x5au8; half]);

            sub0.merge(|| Ok(()));
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);

            drop(child0);
            assert_eq!(fake_bti.info().unwrap().pmo_count, 1);
            assert!(fake_bti.get_pinned_vmo().find_phys(2 * page_size).is_none());
        }

        // (b) `Pending { failed: Some }` during `f` while `child0` is still in flight on chunk 1.
        {
            let parent = allocator.allocate_buffer_sync_owned(page_size).unwrap();
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);
            let err_delivered = Arc::new(AtomicBool::new(false));
            let err_delivered_clone = err_delivered.clone();
            let mut child0_opt = None;
            let mut sub0_opt = None;

            parent
                .split(
                    |splittable| {
                        let (mut child0, sub0) = splittable.take_prefix(half);
                        let (child1, sub1) = splittable.take_prefix(half);
                        child0.as_mut_ptr_slice().fill(0x6b);
                        sub1.merge(|| Err(anyhow!("extent 1 failed synchronously during f")));
                        drop(child1);
                        child0_opt = Some(child0);
                        sub0_opt = Some(sub0);
                        Ok(())
                    },
                    move |res| {
                        assert!(res.is_err());
                        err_delivered_clone.store(true, Ordering::SeqCst);
                    },
                )
                .unwrap();
            assert!(err_delivered.load(Ordering::SeqCst));

            let child0 = child0_opt.unwrap();
            let sub0 = sub0_opt.unwrap();
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);
            assert!(fake_bti.get_pinned_vmo().find_phys(3 * page_size).is_some());
            let mut bytes = vec![0u8; half];
            vmo.read(&mut bytes, page_size as u64).unwrap();
            assert_eq!(bytes, vec![0x6bu8; half]);

            sub0.merge(|| Ok(()));
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);

            drop(child0);
            assert_eq!(fake_bti.info().unwrap().pmo_count, 1);
            assert!(fake_bti.get_pinned_vmo().find_phys(3 * page_size).is_none());
        }

        // (c) Async `SubHandle::merge(Err)` after `Dispatched` while `child0` is still in flight.
        {
            let parent = allocator.allocate_buffer_sync_owned(page_size).unwrap();
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);
            let err_delivered = Arc::new(AtomicBool::new(false));
            let err_delivered_clone = err_delivered.clone();
            let mut child0_opt = None;
            let mut sub0_opt = None;
            let mut child1_opt = None;
            let mut sub1_opt = None;

            parent
                .split(
                    |splittable| {
                        let (mut child0, sub0) = splittable.take_prefix(half);
                        let (child1, sub1) = splittable.take_prefix(half);
                        child0.as_mut_ptr_slice().fill(0x7c);
                        child0_opt = Some(child0);
                        sub0_opt = Some(sub0);
                        child1_opt = Some(child1);
                        sub1_opt = Some(sub1);
                        Ok(())
                    },
                    move |res| {
                        assert!(res.is_err());
                        err_delivered_clone.store(true, Ordering::SeqCst);
                    },
                )
                .unwrap();

            let child0 = child0_opt.unwrap();
            let sub0 = sub0_opt.unwrap();
            let child1 = child1_opt.unwrap();
            let sub1 = sub1_opt.unwrap();

            sub1.merge(|| Err(anyhow!("async media error on extent 1")));
            drop(child1);
            assert!(err_delivered.load(Ordering::SeqCst));

            // Chunk 1 must stay pinned and untouched while `child0` DMA is still active.
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);
            assert!(fake_bti.get_pinned_vmo().find_phys(4 * page_size).is_some());
            let mut bytes = vec![0u8; half];
            vmo.read(&mut bytes, page_size as u64).unwrap();
            assert_eq!(bytes, vec![0x7cu8; half]);

            sub0.merge(|| Err(anyhow!("subsequent error disarmed")));
            assert_eq!(fake_bti.info().unwrap().pmo_count, 2);

            drop(child0);
            assert_eq!(fake_bti.info().unwrap().pmo_count, 1);
            assert!(fake_bti.get_pinned_vmo().find_phys(4 * page_size).is_none());
        }
    }
}
