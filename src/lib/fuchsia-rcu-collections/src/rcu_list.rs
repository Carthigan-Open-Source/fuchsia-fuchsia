// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![warn(unsafe_op_in_unsafe_fn)]

use crate::rcu_intrusive_list::{Link, RcuIntrusiveList, RcuIntrusiveListCursor, RcuListAdapter};
use fuchsia_rcu::subtle::{RcuPtr, RcuPtrRef, rcu_drop_box};
use fuchsia_rcu::{RcuDroppable, RcuReadScope};

/// An `RcuList` is a doubly-linked list that supports concurrent access via
/// read-copy-update (RCU) synchronization.
///
/// An `RcuList` can be safely read by multiple readers, even while a writer
/// is modifying the list. To read from the list, you will need to enter an
/// `RcuReadScope`.
///
/// To modify the list, you will need to use some external synchronization,
/// such as a `Mutex`, to exclude concurrent writers.
#[derive(Debug)]
pub struct RcuList<T: RcuDroppable + Sync, A: RcuListAdapter<T>> {
    list: RcuIntrusiveList<T, A>,
}

// SAFETY: RcuList drops all elements through its intrusive list nodes, which are of type T
// (implementing RcuDroppable).
unsafe impl<T: RcuDroppable + Sync, A: RcuListAdapter<T> + Send + Sync + 'static> RcuDroppable
    for RcuList<T, A>
{
}

impl<T: RcuDroppable + Sync, A: RcuListAdapter<T>> Default for RcuList<T, A> {
    fn default() -> Self {
        Self { list: RcuIntrusiveList::default() }
    }
}

impl<T: RcuDroppable + Sync, A: RcuListAdapter<T>> RcuList<T, A> {
    /// Creates a new list with the given head and tail.
    pub fn new(head: RcuPtr<Link>, tail: RcuPtr<Link>) -> Self {
        Self { list: RcuIntrusiveList::new(head, tail) }
    }

    /// Pushes a new element to the front of the list.
    ///
    /// # Safety
    ///
    /// Requires external synchronization to exclude concurrent writers.
    pub unsafe fn push_front<'a>(&self, scope: &'a RcuReadScope, data: T) -> RcuPtrRef<'a, T> {
        let node = alloc(scope, data);
        // SAFETY: Our caller promises to exclude concurrent writers.
        unsafe {
            self.list.push_front(scope, node);
        }
        node
    }

    /// Pushes a new element to the back of the list.
    ///
    /// # Safety
    ///
    /// Requires external synchronization to exclude concurrent writers.
    pub unsafe fn push_back<'a>(&self, scope: &'a RcuReadScope, data: T) -> RcuPtrRef<'a, T> {
        let node = alloc(scope, data);
        // SAFETY: Our caller promises to exclude concurrent writers.
        unsafe {
            self.list.push_back(scope, node);
        }
        node
    }

    /// Appends another list to the end of this list.
    ///
    /// # Safety
    ///
    /// Requires external synchronization to exclude concurrent writers.
    pub unsafe fn append(&self, scope: &RcuReadScope, other: Self) {
        // SAFETY: Our caller promises to exclude concurrent writers.
        unsafe {
            let items = other.list.split_off(scope, 0);
            self.list.append(scope, items);
        }
    }

    /// Splits the list into two lists at the given position.
    ///
    /// If the given position is past the end of the list, returns an empty list.
    ///
    /// # Safety
    ///
    /// Requires external synchronization to exclude concurrent writers.
    pub unsafe fn split_off(&self, scope: &RcuReadScope, pos: usize) -> Self {
        // SAFETY: Our caller promises to exclude concurrent writers.
        Self { list: unsafe { self.list.split_off(scope, pos) } }
    }

    /// Removes all elements from the list.
    ///
    /// Concurrent readers may continue to see the old value of the list until the RCU state machine
    /// has made sufficient progress to ensure that no concurrent readers are holding read guards.
    ///
    /// # Safety
    ///
    /// - Requires external synchronization to exclude concurrent writers.
    /// - If elements are also linked into secondary intrusive lists, they must be unlinked from
    ///   those lists before calling `clear`.
    pub unsafe fn clear(&self) {
        let scope = RcuReadScope::new();
        // SAFETY: Our caller promises to exclude concurrent writers and that no elements remain
        // reachable through secondary intrusive lists. Each node visited by `list.clear` was
        // allocated by `alloc` (`Box::into_raw`), has been unlinked from `self.list` so it is no
        // longer reachable by new RCU readers through this list or any secondary list, has any
        // remaining accesses limited to shared references guarded by an `RcuReadScope` entered
        // before this call, and is reclaimed once here.
        unsafe {
            self.list.clear(&scope, |node| {
                rcu_drop_box(node.as_mut_ptr());
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        let scope = RcuReadScope::new();
        self.list.is_empty(&scope)
    }

    /// Returns a cursor that can be used to traverse and modify the list.
    ///
    /// Concurrent readers may continue to see the old value of the list until the RCU state machine
    /// has made sufficient progress to ensure that no concurrent readers are holding read guards.
    pub fn cursor<'a>(&'a self, scope: &'a RcuReadScope) -> RcuListCursor<'a, T, A> {
        RcuListCursor { cursor: self.list.cursor(scope) }
    }

    /// Returns an iterator over the elements in the list.
    pub fn iter<'a>(&self, scope: &'a RcuReadScope) -> impl Iterator<Item = &'a T> {
        self.list.iter(scope)
    }
}

/// Allocates a new node.
///
/// The node must be deallocated using `rcu_drop_box`.
fn alloc<T>(scope: &RcuReadScope, data: T) -> RcuPtrRef<'_, T> {
    let ptr = Box::into_raw(Box::new(data));
    // SAFETY: All nodes must be deallocated using `rcu_drop_box`, which defers their deallocation
    // until all in-flight read operations have completed.
    unsafe { RcuPtrRef::new(scope, ptr) }
}

pub struct RcuListCursor<'a, T: RcuDroppable + Sync, A: RcuListAdapter<T>> {
    cursor: RcuIntrusiveListCursor<'a, T, A>,
}

impl<'a, T: RcuDroppable + Sync, A: RcuListAdapter<T>> RcuListCursor<'a, T, A> {
    /// Returns the element at the current cursor position.
    pub fn current(&self) -> Option<&T> {
        self.cursor.current()
    }

    /// Advances the cursor to the next element in the list.
    pub fn advance(&mut self) {
        self.cursor.advance();
    }

    /// Unlinks the element at the current cursor position, runs `on_unlink` on it, and then
    /// schedules the element for deferred deallocation.
    ///
    /// After calling `remove_with`, the cursor will be positioned at the next element in the list.
    /// If the cursor is at the end of the list, this is a no-op and `on_unlink` is not called.
    ///
    /// Use this instead of [`Self::remove`] when the node is also linked into secondary intrusive
    /// lists (such as `RcuIntrusiveList`) so `on_unlink` can unlink the node from all secondary
    /// lists before RCU retirement is scheduled.
    ///
    /// Concurrent readers may continue to see this entry in the list until the RCU state machine
    /// has made sufficient progress to ensure that no concurrent readers are holding read guards.
    ///
    /// # Safety
    ///
    /// - Requires external synchronization to exclude concurrent writers.
    /// - The cursor's current element (if any) must still be attached to this list (not already
    ///   removed via another cursor, `clear`, or `split_off`).
    /// - After `on_unlink` returns, the unlinked element must not remain reachable by new RCU
    ///   readers through any secondary list or other data structure.
    pub unsafe fn remove_with(&mut self, on_unlink: impl FnOnce(RcuPtrRef<'a, T>)) {
        // SAFETY: Our caller promises to exclude concurrent writers and that the cursor's current
        // element (if any) is still attached to this list.
        let removed = unsafe { self.cursor.remove() };
        if !removed.is_null() {
            on_unlink(removed);
            // SAFETY: `removed` was allocated by `alloc` (`Box::into_raw`), was unlinked from this
            // list above, our caller guarantees `on_unlink` made it unreachable by new RCU readers
            // through any secondary list or other data structure, any remaining accesses are
            // limited to shared references guarded by an `RcuReadScope` entered before this call,
            // and it is reclaimed once here because the element was still attached before removal.
            unsafe { rcu_drop_box(removed.as_mut_ptr()) };
        }
    }

    /// Removes and retires the element at the current cursor position.
    ///
    /// After calling `remove`, the cursor will be positioned at the next element in the list.
    /// If the cursor is at the end of the list, this is a no-op.
    ///
    /// Concurrent readers may continue to see this entry in the list until the RCU state machine
    /// has made sufficient progress to ensure that no concurrent readers are holding read guards.
    ///
    /// If the element is also linked into secondary intrusive lists, call [`Self::remove_with`]
    /// instead so secondary lists are unlinked before retirement is scheduled.
    ///
    /// # Safety
    ///
    /// - Requires external synchronization to exclude concurrent writers.
    /// - The cursor's current element (if any) must still be attached to this list (not already
    ///   removed via another cursor, `clear`, or `split_off`).
    /// - The removed element must not remain reachable by new RCU readers through any secondary
    ///   list or other data structure.
    pub unsafe fn remove(&mut self) {
        // SAFETY: Our caller promises to exclude concurrent writers, that the cursor's current
        // element (if any) is still attached to this list, and that the removed element is not
        // reachable through any secondary list.
        unsafe { self.remove_with(|_| {}) };
    }
}

impl<T: RcuDroppable + Sync, A: RcuListAdapter<T>> Drop for RcuList<T, A> {
    fn drop(&mut self) {
        // SAFETY: Exclusive `&mut self` excludes concurrent writers, any secondary intrusive list
        // links must already be unlinked (by the `unsafe` insertion contract on
        // `RcuIntrusiveList`), and `clear` defers node reclamation until all active read scopes
        // end.
        unsafe { self.clear() };
    }
}
