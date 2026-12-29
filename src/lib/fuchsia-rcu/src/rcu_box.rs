// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::rcu_droppable::RcuDroppable;
use crate::rcu_ptr::{RcuPtr, RcuReadGuard};
use crate::rcu_read_scope::RcuReadScope;
use crate::state_machine::rcu_drop;
use std::ptr::NonNull;

/// Owns a displaced `Box<T>` allocation across the RCU grace period so `Box::from_raw` is not
/// called while concurrent readers may still hold `&T` references.
struct DeferredBox<T: RcuDroppable + Sync>(NonNull<T>);

// SAFETY: `T: RcuDroppable` implies `T: Send`, so transferring unique ownership of the displaced
// `Box<T>` allocation across threads is sound.
unsafe impl<T: RcuDroppable + Sync> Send for DeferredBox<T> {}

// SAFETY: `DeferredBox` exposes no `&self` access to `T`, and `Drop` runs uniquely after the
// RCU grace period.
unsafe impl<T: RcuDroppable + Sync> Sync for DeferredBox<T> {}

// SAFETY: `T: RcuDroppable` guarantees dropping `T` does not block and is safe from any thread.
unsafe impl<T: RcuDroppable + Sync> RcuDroppable for DeferredBox<T> {}

impl<T: RcuDroppable + Sync> Drop for DeferredBox<T> {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from `Box::into_raw`, and `rcu_drop_box` only drops `DeferredBox`
        // via `rcu_drop` so the RCU grace period has elapsed and no reader references remain.
        unsafe {
            drop(Box::from_raw(self.0.as_ptr()));
        }
    }
}

/// Schedules a raw `Box<T>` pointer for deferred deallocation after an RCU grace period.
///
/// Reconstructing `Box<T>` via `Box::from_raw` is deferred until the RCU grace period elapses so
/// unique ownership is not asserted while concurrent readers may still hold `&T` references.
///
/// Passing a null pointer is a no-op.
///
/// # Safety
///
/// If `ptr` is non-null:
/// - `ptr` must have been created by `Box::into_raw`.
/// - `ptr` must no longer be reachable by new RCU readers, and any remaining accesses to `*ptr`
///   must be shared accesses guarded by an `RcuReadScope` entered before calling `rcu_drop_box`.
/// - `ptr` must not be reclaimed more than once.
pub unsafe fn rcu_drop_box<T: RcuDroppable + Sync>(ptr: *mut T) {
    if let Some(ptr) = NonNull::new(ptr) {
        // Deferring `Box::from_raw` inside `DeferredBox::drop` via `rcu_drop` delays taking
        // unique ownership until after the RCU grace period.
        rcu_drop(DeferredBox(ptr));
    }
}

/// Atomically swaps `ptr` into `rcu_ptr` and schedules any displaced `Box<T>` allocation to be
/// reclaimed after the RCU grace period.
///
/// # Safety
///
/// - `ptr` and any non-null pointer stored in `rcu_ptr` must have been created by `Box::into_raw`
///   (or be `std::ptr::null_mut()`).
/// - `rcu_ptr` must be the sole publication point for any stored non-null pointer, so the
///   swapped-out pointer is no longer reachable by new RCU readers and is reclaimed only once.
/// - Any remaining accesses to the swapped-out pointer must be shared references guarded by an
///   active `RcuReadScope` or `RcuReadGuard` entered before calling `replace_box`.
pub(crate) unsafe fn replace_box<T: RcuDroppable + Sync>(rcu_ptr: &RcuPtr<T>, ptr: *mut T) {
    let old_ptr = rcu_ptr.replace(ptr);
    // SAFETY: If non-null, `old_ptr` was created by `Box::into_raw`, has been swapped out of
    // `rcu_ptr` so it is no longer reachable by new RCU readers, any remaining accesses are shared
    // references guarded by an active `RcuReadScope` or `RcuReadGuard` entered before this call,
    // and it is reclaimed once here.
    unsafe { rcu_drop_box(old_ptr) };
}

/// An RCU (Read-Copy-Update) wrapper around a `Box`.
///
/// The Box can be dereferenced from multiple threads concurrently without blocking.
/// When the Box is replaced, reads may continue to see the old Box pointer for some period of time.
#[derive(Debug)]
pub struct RcuBox<T: RcuDroppable + Sync> {
    ptr: RcuPtr<T>,
}

impl<T: RcuDroppable + Sync> RcuBox<T> {
    /// Create a new RCU wrapped Box from a value.
    pub fn new(data: T) -> Self {
        Self::from(Box::new(data))
    }

    /// Read the value of the wrapped Box.
    ///
    /// The object referenced by the Box will remain valid until the `RcuReadGuard` is dropped.
    /// However, another thread running concurrently might see a different object.
    pub fn read(&self) -> RcuReadGuard<T> {
        self.ptr.get()
    }

    /// Returns a reference to the value of the wrapped Box.
    ///
    /// The object referenced by the Box will remain valid until the `RcuReadScope` is dropped.
    /// However, another thread running concurrently might see a different object.
    pub fn as_ref<'a>(&self, scope: &'a RcuReadScope) -> &'a T {
        self.ptr.read(scope).as_ref().unwrap()
    }

    /// Write a new Boxed value to the RCU wrapper.
    ///
    /// Concurrent readers may continue to see the old boxed object until the RCU state machine has
    /// made sufficient progress to ensure that no concurrent readers are holding read guards.
    pub fn update(&self, data: T) {
        let ptr = Box::into_raw(Box::new(data));
        // SAFETY: `ptr` was created by `Box::into_raw`, matching `self.ptr`.
        unsafe { replace_box(&self.ptr, ptr) };
    }
}

impl<T: Clone + RcuDroppable + Sync> RcuBox<T> {
    /// Returns a clone of the value of the wrapped Box.
    ///
    /// The clone is detached from any RCU read scope.
    pub fn cloned(&self) -> T {
        self.as_ref(&RcuReadScope::new()).clone()
    }
}

impl<T: RcuDroppable + Sync> Drop for RcuBox<T> {
    fn drop(&mut self) {
        // SAFETY: Passing `std::ptr::null_mut()` clears `self.ptr` and schedules any displaced
        // `Box<T>` for deferred reclamation.
        unsafe { replace_box(&self.ptr, std::ptr::null_mut()) };
    }
}

impl<T: Default + RcuDroppable + Sync> Default for RcuBox<T> {
    fn default() -> Self {
        Self::new(T::default())
    }
}

impl<T: Clone + RcuDroppable + Sync> Clone for RcuBox<T> {
    fn clone(&self) -> Self {
        let value = self.read();
        Self::new(value.clone())
    }
}

impl<T: RcuDroppable + Sync> From<Box<T>> for RcuBox<T> {
    fn from(value: Box<T>) -> Self {
        Self { ptr: RcuPtr::new(Box::into_raw(value)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state_machine::rcu_run_callbacks;
    use std::ops::Deref;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn test_rcu_cell() {
        let value = RcuBox::new(42);
        assert_eq!(value.read().deref(), &42);
    }

    #[test]
    fn test_rcu_cell_set_deferred() {
        let value = RcuBox::new(42);
        let old_scope = RcuReadScope::new();
        let old_val = value.as_ref(&old_scope);
        value.update(43);
        assert_eq!(old_val, &42);
        assert_eq!(value.read().deref(), &43);
        drop(old_scope);
        rcu_run_callbacks();
    }

    #[test]
    fn test_rcu_cell_drop() {
        let value = RcuBox::new(42);
        drop(value);
    }

    #[test]
    fn test_rcu_drop_box_null_and_deferred() {
        #[derive(Debug)]
        struct DropCounter {
            value: usize,
            drops: Arc<AtomicUsize>,
        }

        // SAFETY: `DropCounter::drop` only increments an atomic counter.
        unsafe impl RcuDroppable for DropCounter {}

        impl Drop for DropCounter {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
            }
        }

        while rcu_run_callbacks() {}
        // SAFETY: Passing a null pointer is a documented no-op.
        unsafe { rcu_drop_box(std::ptr::null_mut::<DropCounter>()) };
        assert!(!rcu_run_callbacks());

        let drops = Arc::new(AtomicUsize::new(0));
        let ptr = Box::into_raw(Box::new(DropCounter { value: 7, drops: Arc::clone(&drops) }));
        {
            let _scope = RcuReadScope::new();
            // SAFETY: `ptr` points to a valid `DropCounter` that will not be reclaimed until after
            // `_scope` ends.
            let shared_ref = unsafe { &*ptr };
            // SAFETY: `ptr` came from `Box::into_raw`, is not reachable by new readers, any
            // remaining accesses are shared accesses guarded by `_scope`, and it is reclaimed once
            // here.
            unsafe { rcu_drop_box(ptr) };
            assert_eq!(shared_ref.value, 7);
            assert_eq!(drops.load(Ordering::SeqCst), 0);
        }

        assert!(rcu_run_callbacks());
        assert_eq!(drops.load(Ordering::SeqCst), 1);
    }
}
