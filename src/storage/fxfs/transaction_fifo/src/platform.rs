// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Platform abstraction boundary isolating Fuchsia VMO/VMAR/signal/mutex primitives from Loom's
//! weak-memory model-checking equivalents.
//!
//! All production atomic orderings (`Acquire`, `Release`, `AcqRel`, `Relaxed`) and header/slot
//! protocol logic stay shared across both backends.

use crate::errors::FifoError;
use crate::header::MAX_CAPACITY_SLOTS;

#[cfg(loom)]
pub(crate) use loom::sync::atomic::AtomicU64;
#[cfg(not(loom))]
pub(crate) use std::sync::atomic::AtomicU64;

#[cfg(not(loom))]
mod imp {
    use super::{AtomicU64, FifoError, MAX_CAPACITY_SLOTS};
    use crate::header::{FIFO_STATE_OFFSET, HEADER_SIZE, METADATA_SPACE_OFFSET};
    use std::fmt;
    use std::sync::Arc;
    use storage_ptr_slice::{MutPtrByteSlice, PtrByteSlice};

    pub use fuchsia_sync::Mutex;
    pub use zx::{Signals, Vmo};

    #[inline]
    pub(crate) fn wait_one_infinite(
        vmo: &Vmo,
        mask: Signals,
    ) -> Result<Signals, zx_status::Status> {
        vmo.wait_one(mask, zx::MonotonicInstant::INFINITE).to_result()
    }

    #[inline]
    pub(crate) async fn wait_signals(
        vmo: &Vmo,
        mask: Signals,
    ) -> Result<Signals, zx_status::Status> {
        fuchsia_async::OnSignals::new(vmo, mask).await
    }

    /// Shared RAII wrapper around the VMAR-mapped FIFO VMO, header atomics, and slot byte slices.
    pub(crate) struct MappedFifoVmo {
        vmo: Arc<Vmo>,
        mapped_addr: usize,
        mapped_size: usize,
        capacity_slots: usize,
        slot_size_bytes: usize,
    }

    impl fmt::Debug for MappedFifoVmo {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("MappedFifoVmo")
                .field("vmo", &self.vmo)
                .field("mapped_addr", &self.mapped_addr)
                .field("mapped_size", &self.mapped_size)
                .field("capacity_slots", &self.capacity_slots)
                .field("slot_size_bytes", &self.slot_size_bytes)
                .finish()
        }
    }

    impl MappedFifoVmo {
        pub(crate) fn new(vmo: Vmo, capacity_slots: u32) -> Result<Self, FifoError> {
            if !capacity_slots.is_power_of_two()
                || capacity_slots == 0
                || capacity_slots > MAX_CAPACITY_SLOTS
            {
                return Err(FifoError::InvalidConfiguration);
            }
            let capacity_slots = capacity_slots as usize;
            let vmo_size = vmo.get_size()? as usize;
            if vmo_size <= HEADER_SIZE {
                return Err(FifoError::InvalidConfiguration);
            }
            let slot_size_bytes = (vmo_size - HEADER_SIZE) / capacity_slots;
            if slot_size_bytes < 4 {
                return Err(FifoError::InvalidConfiguration);
            }
            let mapped_addr = fuchsia_runtime::vmar_root_self().map(
                0,
                &vmo,
                0,
                vmo_size,
                zx::VmarFlags::PERM_READ
                    | zx::VmarFlags::PERM_WRITE
                    | zx::VmarFlags::REQUIRE_NON_RESIZABLE,
            )?;
            Ok(Self {
                vmo: Arc::new(vmo),
                mapped_addr,
                mapped_size: vmo_size,
                capacity_slots,
                slot_size_bytes,
            })
        }

        #[inline]
        pub(crate) fn vmo(&self) -> &Vmo {
            &self.vmo
        }

        #[inline]
        pub(crate) fn vmo_arc(&self) -> Arc<Vmo> {
            Arc::clone(&self.vmo)
        }

        #[inline]
        pub(crate) fn capacity_slots(&self) -> usize {
            self.capacity_slots
        }

        #[inline]
        pub(crate) fn slot_size_bytes(&self) -> usize {
            self.slot_size_bytes
        }

        #[inline]
        pub(crate) fn reader_id(&self) -> usize {
            self.mapped_addr
        }

        #[inline]
        pub(crate) fn shared_state_atomic(&self) -> &AtomicU64 {
            // SAFETY: `mapped_addr` is page-aligned and points to offset 0 of a valid RW VMAR
            // mapping of size `mapped_size > HEADER_SIZE` that outlives `&self`.
            unsafe { AtomicU64::from_ptr(self.mapped_addr as *mut u64) }
        }

        #[inline]
        pub(crate) fn available_metadata_space_atomic(&self) -> &AtomicU64 {
            // SAFETY: `mapped_addr + METADATA_SPACE_OFFSET` (offset 8) is 8-byte aligned and within
            // the `HEADER_SIZE` (64-byte) header of our valid RW VMAR mapping.
            unsafe { AtomicU64::from_ptr((self.mapped_addr + METADATA_SPACE_OFFSET) as *mut u64) }
        }

        #[inline]
        pub(crate) fn fifo_state_atomic(&self) -> &AtomicU64 {
            // SAFETY: `mapped_addr + FIFO_STATE_OFFSET` (offset 16) is 8-byte aligned and within
            // the `HEADER_SIZE` (64-byte) header of our valid RW VMAR mapping.
            unsafe { AtomicU64::from_ptr((self.mapped_addr + FIFO_STATE_OFFSET) as *mut u64) }
        }

        #[inline]
        fn slot_slice(&self, slot_idx: usize) -> PtrByteSlice<'_> {
            assert!(slot_idx < self.capacity_slots);
            let slot_offset = HEADER_SIZE + slot_idx * self.slot_size_bytes;
            let ptr = (self.mapped_addr + slot_offset) as *const u8;
            let raw_slice = std::ptr::slice_from_raw_parts(ptr, self.slot_size_bytes);
            // SAFETY: `raw_slice` covers `self.slot_size_bytes` bytes at `slot_offset`, which is
            // in-bounds of our mapped VMAR range for `slot_idx < self.capacity_slots` (enforced
            // above).
            unsafe { PtrByteSlice::new(raw_slice) }
        }

        #[inline]
        fn slot_mut_slice(&mut self, slot_idx: usize) -> MutPtrByteSlice<'_> {
            assert!(slot_idx < self.capacity_slots);
            let slot_offset = HEADER_SIZE + slot_idx * self.slot_size_bytes;
            let ptr = (self.mapped_addr + slot_offset) as *mut u8;
            let raw_slice = std::ptr::slice_from_raw_parts_mut(ptr, self.slot_size_bytes);
            // SAFETY: `raw_slice` covers `self.slot_size_bytes` bytes at `slot_offset`, which is
            // in-bounds of our mapped VMAR range for `slot_idx < self.capacity_slots` (enforced
            // above).
            unsafe { MutPtrByteSlice::new(raw_slice) }
        }

        #[inline]
        pub(crate) fn write_slot(&mut self, slot_idx: usize, data: &[u8]) {
            let mut slot_slice = self.slot_mut_slice(slot_idx);
            slot_slice.subslice_mut(0..data.len()).copy_from_slice(data);
        }

        #[inline]
        pub(crate) fn read_slot_into(
            &self,
            slot_idx: usize,
            scratch_buf: &mut Vec<u8>,
        ) -> Result<(), FifoError> {
            let slot_slice = self.slot_slice(slot_idx);
            let raw_len = slot_slice.read::<u32>().ok_or(FifoError::InvalidConfiguration)?;
            let payload_len = u32::from_le(raw_len) as usize;
            if payload_len.checked_add(4).is_none_or(|total| total > self.slot_size_bytes) {
                return Err(FifoError::InvalidConfiguration);
            }
            scratch_buf.clear();
            slot_slice.subslice(4..4 + payload_len).append_to(scratch_buf);
            Ok(())
        }
    }

    impl Drop for MappedFifoVmo {
        fn drop(&mut self) {
            if self.mapped_addr != 0 {
                // SAFETY: We do not retain any references or slices to this mapping since all
                // accesses go through lifetime-bounded `storage_ptr_slice` views and header
                // `AtomicU64` refs.
                let _ = unsafe {
                    fuchsia_runtime::vmar_root_self().unmap(self.mapped_addr, self.mapped_size)
                };
            }
        }
    }
}

#[cfg(loom)]
mod imp {
    use super::{AtomicU64, FifoError, MAX_CAPACITY_SLOTS};
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc as StdArc;
    use std::sync::atomic::{AtomicUsize as StdAtomicUsize, Ordering as StdOrdering};
    use std::task::{Context, Poll, Waker};

    /// Loom-backed mutex matching `fuchsia_sync::Mutex::lock` ergonomics.
    #[derive(Debug)]
    pub struct Mutex<T>(loom::sync::Mutex<T>);

    impl<T> Mutex<T> {
        /// Creates a new unlocked mutex wrapping `value`.
        pub fn new(value: T) -> Self {
            Self(loom::sync::Mutex::new(value))
        }

        /// Acquires the mutex, blocking the current Loom fiber until unlocked.
        pub fn lock(&self) -> loom::sync::MutexGuard<'_, T> {
            self.0.lock().unwrap()
        }
    }

    bitflags::bitflags! {
        /// Loom-modeled Zircon user signals supporting sticky edge/level wakeups.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct Signals: u32 {
            const USER_0 = 1 << 24;
            const USER_1 = 1 << 25;
            const USER_4 = 1 << 28;
        }
    }

    #[derive(Debug)]
    struct SyncWaiter {
        id: usize,
        mask: Signals,
        latched: Option<Signals>,
    }

    #[derive(Debug)]
    struct AsyncWaiter {
        id: usize,
        mask: Signals,
        latched: Option<Signals>,
        waker: Option<Waker>,
    }

    #[derive(Debug)]
    struct SignalState {
        bits: Signals,
        next_waiter_id: usize,
        sync_waiters: Vec<SyncWaiter>,
        async_waiters: Vec<AsyncWaiter>,
    }

    #[derive(Debug)]
    struct SyncSlot(loom::cell::UnsafeCell<Box<[u8]>>);

    // SAFETY: Concurrent cross-thread slot accesses are coordinated via header atomics and checked
    // dynamically by `loom::cell::UnsafeCell` (`with` / `with_mut`), which panics on any data
    // race lacking C11 happens-before synchronization.
    unsafe impl Sync for SyncSlot {}

    #[derive(Debug)]
    struct MockVmoInner {
        capacity_slots: usize,
        slot_size_bytes: usize,
        shared_state: AtomicU64,
        available_metadata_space: AtomicU64,
        fifo_state: AtomicU64,
        slots: Box<[SyncSlot]>,
        signal_state: loom::sync::Mutex<SignalState>,
        condvar: loom::sync::Condvar,
        blocking_waits: StdAtomicUsize,
    }

    /// Loom mock of a shared Zircon VMO exposing header atomics, causal slot cells, and sticky
    /// signals with Zircon-faithful one-shot observer latching.
    #[derive(Clone, Debug)]
    pub struct Vmo {
        // Use `StdArc` here rather than `loom::sync::Arc` because Zircon VMO handles are
        // kernel-refcounted; duplicating/dropping handles must not add spurious DPOR branches.
        inner: StdArc<MockVmoInner>,
    }

    impl Vmo {
        /// Creates a zero-initialized shared mock VMO for Loom concurrency testing.
        pub fn create_for_loom(capacity_slots: u32, slot_size_bytes: usize) -> Self {
            assert!(
                capacity_slots.is_power_of_two()
                    && capacity_slots > 0
                    && capacity_slots <= MAX_CAPACITY_SLOTS
            );
            assert!(slot_size_bytes >= 4);
            let cap = capacity_slots as usize;
            let slots = (0..cap)
                .map(|_| {
                    SyncSlot(loom::cell::UnsafeCell::new(
                        vec![0u8; slot_size_bytes].into_boxed_slice(),
                    ))
                })
                .collect::<Vec<_>>()
                .into_boxed_slice();
            Self {
                inner: StdArc::new(MockVmoInner {
                    capacity_slots: cap,
                    slot_size_bytes,
                    shared_state: AtomicU64::new(0),
                    available_metadata_space: AtomicU64::new(0),
                    fifo_state: AtomicU64::new(0),
                    slots,
                    signal_state: loom::sync::Mutex::new(SignalState {
                        bits: Signals::empty(),
                        next_waiter_id: 0,
                        sync_waiters: Vec::new(),
                        async_waiters: Vec::new(),
                    }),
                    condvar: loom::sync::Condvar::new(),
                    blocking_waits: StdAtomicUsize::new(0),
                }),
            }
        }

        /// Returns a handle referring to the same underlying shared mock VMO.
        pub fn duplicate(&self) -> Self {
            self.clone()
        }

        /// Clears `clear_mask` and asserts `set_mask` atomically, latching observed signals onto
        /// any matching one-shot waiters and waking them.
        ///
        /// Invariant caveat for Loom tests: all signal bits share a single `loom::sync::Mutex`, so
        /// even clear-only `signal()` calls introduce Acquire/Release edges with prior `signal()`
        /// calls on unrelated bits. Tests verifying weak-memory ordering on shared header atomics
        /// must NOT call `vmo.signal()` on the consumer thread before the load under test.
        pub fn signal(
            &self,
            clear_mask: Signals,
            set_mask: Signals,
        ) -> Result<(), zx_status::Status> {
            let (notify_sync, wakers) = {
                let mut state = self.inner.signal_state.lock().unwrap();
                state.bits.remove(clear_mask);
                state.bits.insert(set_mask);
                if set_mask.is_empty() {
                    (false, Vec::new())
                } else {
                    let current_bits = state.bits;
                    let mut notify_sync = false;
                    for waiter in &mut state.sync_waiters {
                        if waiter.latched.is_none() && !(current_bits & waiter.mask).is_empty() {
                            waiter.latched = Some(current_bits);
                            notify_sync = true;
                        }
                    }
                    let mut wakers = Vec::new();
                    for waiter in &mut state.async_waiters {
                        if waiter.latched.is_none() && !(current_bits & waiter.mask).is_empty() {
                            waiter.latched = Some(current_bits);
                            if let Some(waker) = waiter.waker.take() {
                                wakers.push(waker);
                            }
                        }
                    }
                    (notify_sync, wakers)
                }
            };
            if notify_sync {
                self.inner.condvar.notify_all();
            }
            for waker in wakers {
                waker.wake();
            }
            Ok(())
        }

        /// Returns the currently asserted sticky signals on this mock VMO.
        pub fn observed_signals(&self) -> Signals {
            self.inner.signal_state.lock().unwrap().bits
        }

        /// Returns how many times a waiter observed no active signal bit and registered a
        /// blocking wait (rather than taking the immediate fast path).
        pub fn blocking_wait_count(&self) -> usize {
            self.inner.blocking_waits.load(StdOrdering::Relaxed)
        }

        /// Returns the shared `shared_state` atomic header word (e.g. for adversarial test setup).
        pub fn shared_state_atomic(&self) -> &AtomicU64 {
            &self.inner.shared_state
        }

        /// Returns the shared `available_metadata_space` atomic header word.
        pub fn available_metadata_space_atomic(&self) -> &AtomicU64 {
            &self.inner.available_metadata_space
        }

        /// Returns the shared `fifo_state` atomic header word.
        pub fn fifo_state_atomic(&self) -> &AtomicU64 {
            &self.inner.fifo_state
        }
    }

    pub(crate) fn wait_one_infinite(
        vmo: &Vmo,
        mask: Signals,
    ) -> Result<Signals, zx_status::Status> {
        let mut state = vmo.inner.signal_state.lock().unwrap();
        if !(state.bits & mask).is_empty() {
            return Ok(state.bits);
        }
        vmo.inner.blocking_waits.fetch_add(1, StdOrdering::Relaxed);
        let id = state.next_waiter_id;
        state.next_waiter_id += 1;
        state.sync_waiters.push(SyncWaiter { id, mask, latched: None });
        loop {
            state = vmo.inner.condvar.wait(state).unwrap();
            if let Some(idx) = state.sync_waiters.iter().position(|w| w.id == id)
                && let Some(observed) = state.sync_waiters[idx].latched
            {
                state.sync_waiters.swap_remove(idx);
                return Ok(observed);
            }
        }
    }

    struct MockOnSignals<'a> {
        vmo: &'a Vmo,
        mask: Signals,
        waiter_id: Option<usize>,
    }

    impl Future for MockOnSignals<'_> {
        type Output = Result<Signals, zx_status::Status>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            let mut old_waker = None;
            let result = {
                let mut state = self.vmo.inner.signal_state.lock().unwrap();
                if let Some(id) = self.waiter_id {
                    if let Some(idx) = state.async_waiters.iter().position(|w| w.id == id) {
                        if let Some(observed) = state.async_waiters[idx].latched {
                            let removed = state.async_waiters.swap_remove(idx);
                            old_waker = removed.waker;
                            self.waiter_id = None;
                            Poll::Ready(Ok(observed))
                        } else {
                            let waiter = &mut state.async_waiters[idx];
                            if !waiter.waker.as_ref().is_some_and(|w| w.will_wake(cx.waker())) {
                                old_waker = waiter.waker.replace(cx.waker().clone());
                            }
                            Poll::Pending
                        }
                    } else {
                        Poll::Pending
                    }
                } else if !(state.bits & self.mask).is_empty() {
                    Poll::Ready(Ok(state.bits))
                } else {
                    self.vmo.inner.blocking_waits.fetch_add(1, StdOrdering::Relaxed);
                    let id = state.next_waiter_id;
                    state.next_waiter_id += 1;
                    state.async_waiters.push(AsyncWaiter {
                        id,
                        mask: self.mask,
                        latched: None,
                        waker: Some(cx.waker().clone()),
                    });
                    self.waiter_id = Some(id);
                    Poll::Pending
                }
            };
            drop(old_waker);
            result
        }
    }

    impl Drop for MockOnSignals<'_> {
        fn drop(&mut self) {
            let Some(id) = self.waiter_id.take() else {
                return;
            };
            if std::thread::panicking() {
                return;
            }
            let removed = {
                let mut state = self.vmo.inner.signal_state.lock().unwrap();
                state
                    .async_waiters
                    .iter()
                    .position(|w| w.id == id)
                    .map(|idx| state.async_waiters.swap_remove(idx))
            };
            drop(removed);
        }
    }

    pub(crate) async fn wait_signals(
        vmo: &Vmo,
        mask: Signals,
    ) -> Result<Signals, zx_status::Status> {
        MockOnSignals { vmo, mask, waiter_id: None }.await
    }

    /// Loom mapping wrapper mirroring production `MappedFifoVmo`.
    #[derive(Debug)]
    pub(crate) struct MappedFifoVmo {
        // Use `StdArc` to avoid spurious DPOR refcount branches, matching `Vmo::inner`.
        vmo: StdArc<Vmo>,
        capacity_slots: usize,
        slot_size_bytes: usize,
    }

    impl MappedFifoVmo {
        pub(crate) fn new(vmo: Vmo, capacity_slots: u32) -> Result<Self, FifoError> {
            if !capacity_slots.is_power_of_two()
                || capacity_slots == 0
                || capacity_slots > MAX_CAPACITY_SLOTS
            {
                return Err(FifoError::InvalidConfiguration);
            }
            let cap = capacity_slots as usize;
            if cap != vmo.inner.capacity_slots {
                return Err(FifoError::InvalidConfiguration);
            }
            let slot_size_bytes = vmo.inner.slot_size_bytes;
            Ok(Self { vmo: StdArc::new(vmo), capacity_slots: cap, slot_size_bytes })
        }

        #[inline]
        pub(crate) fn vmo(&self) -> &Vmo {
            &self.vmo
        }

        #[inline]
        pub(crate) fn vmo_arc(&self) -> StdArc<Vmo> {
            StdArc::clone(&self.vmo)
        }

        #[inline]
        pub(crate) fn capacity_slots(&self) -> usize {
            self.capacity_slots
        }

        #[inline]
        pub(crate) fn slot_size_bytes(&self) -> usize {
            self.slot_size_bytes
        }

        #[inline]
        pub(crate) fn reader_id(&self) -> usize {
            StdArc::as_ptr(&self.vmo) as usize
        }

        #[inline]
        pub(crate) fn shared_state_atomic(&self) -> &AtomicU64 {
            &self.vmo.inner.shared_state
        }

        #[inline]
        pub(crate) fn available_metadata_space_atomic(&self) -> &AtomicU64 {
            &self.vmo.inner.available_metadata_space
        }

        #[inline]
        pub(crate) fn fifo_state_atomic(&self) -> &AtomicU64 {
            &self.vmo.inner.fifo_state
        }

        #[inline]
        pub(crate) fn write_slot(&mut self, slot_idx: usize, data: &[u8]) {
            assert!(slot_idx < self.capacity_slots);
            assert!(data.len() <= self.slot_size_bytes);
            self.vmo.inner.slots[slot_idx].0.with_mut(|ptr| {
                // SAFETY: `loom::cell::UnsafeCell::with_mut` has already verified exclusive causal
                // access to this slot cell for the duration of the closure.
                let slot = unsafe { &mut *ptr };
                slot[..data.len()].copy_from_slice(data);
            });
        }

        #[inline]
        pub(crate) fn read_slot_into(
            &self,
            slot_idx: usize,
            scratch_buf: &mut Vec<u8>,
        ) -> Result<(), FifoError> {
            assert!(slot_idx < self.capacity_slots);
            self.vmo.inner.slots[slot_idx].0.with(|ptr| {
                // SAFETY: `loom::cell::UnsafeCell::with` has already verified non-conflicting
                // causal access to this slot cell for the duration of the closure.
                let slot = unsafe { &*ptr };
                let raw_len: [u8; 4] = slot
                    .get(..4)
                    .and_then(|s| s.try_into().ok())
                    .ok_or(FifoError::InvalidConfiguration)?;
                let payload_len = u32::from_le_bytes(raw_len) as usize;
                let total = payload_len.checked_add(4).ok_or(FifoError::InvalidConfiguration)?;
                if total > self.slot_size_bytes {
                    return Err(FifoError::InvalidConfiguration);
                }
                scratch_buf.clear();
                scratch_buf.extend_from_slice(&slot[4..total]);
                Ok(())
            })
        }
    }
}

pub(crate) use imp::{MappedFifoVmo, wait_one_infinite, wait_signals};
pub use imp::{Mutex, Signals, Vmo};
