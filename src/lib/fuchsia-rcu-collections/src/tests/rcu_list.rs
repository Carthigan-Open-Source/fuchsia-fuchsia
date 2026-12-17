// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::rcu_intrusive_list::{Link, RcuListAdapter, rcu_list_adapter};
use crate::rcu_list::*;
use fuchsia_rcu::{RcuDroppable, RcuReadScope, rcu_run_callbacks};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Debug, RcuDroppable)]
struct TestNode {
    value: i64,
    link: Link,
}

impl TestNode {
    fn new(value: i64) -> Self {
        Self { value, link: Default::default() }
    }
}

impl RcuListAdapter<TestNode> for TestNode {
    rcu_list_adapter!(TestNode, link);
}

#[derive(Debug)]
struct DropCounter {
    id: usize,
    counter: Arc<AtomicUsize>,
    link: Link,
}

impl DropCounter {
    fn new(id: usize, counter: &Arc<AtomicUsize>) -> Self {
        Self { id, counter: Arc::clone(counter), link: Default::default() }
    }
}

// SAFETY: `DropCounter` only increments an atomic counter on drop.
unsafe impl RcuDroppable for DropCounter {}

impl RcuListAdapter<DropCounter> for DropCounter {
    rcu_list_adapter!(DropCounter, link);
}

impl Drop for DropCounter {
    fn drop(&mut self) {
        self.counter.fetch_add(1, Ordering::SeqCst);
    }
}

#[test]
fn test_rcu_list_push_front() {
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_front(&scope, TestNode::new(1));
            list.push_front(&scope, TestNode::new(2));
            list.push_front(&scope, TestNode::new(3));
        }

        let mut cursor = list.cursor(&scope);
        assert_eq!(cursor.current().map(|node| node.value), Some(3));
        cursor.advance();
        assert_eq!(cursor.current().map(|node| node.value), Some(2));
        cursor.advance();
        assert_eq!(cursor.current().map(|node| node.value), Some(1));
        cursor.advance();
        assert_eq!(cursor.current().map(|node| node.value), None);
    }
    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_push_back() {
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
        }

        let mut cursor = list.cursor(&scope);
        assert_eq!(cursor.current().map(|node| node.value), Some(1));
        cursor.advance();
        assert_eq!(cursor.current().map(|node| node.value), Some(2));
        cursor.advance();
        assert_eq!(cursor.current().map(|node| node.value), Some(3));
        cursor.advance();
        assert_eq!(cursor.current().map(|node| node.value), None);
    }
    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_clear() {
    let drop_count = Arc::new(AtomicUsize::new(0));
    let list = RcuList::<DropCounter, DropCounter>::default();

    {
        let scope = RcuReadScope::new();
        // SAFETY: Single-threaded test has exclusive writer access to `list`.
        unsafe {
            list.push_back(&scope, DropCounter::new(1, &drop_count));
            list.push_back(&scope, DropCounter::new(2, &drop_count));
            list.push_back(&scope, DropCounter::new(3, &drop_count));
        }

        // Hold shared references across `clear` so deferred reclamation waits for `scope`.
        let refs: Vec<&DropCounter> = list.iter(&scope).collect();
        assert_eq!(refs.iter().map(|node| node.id).collect::<Vec<_>>(), vec![1, 2, 3]);

        // SAFETY: Single-threaded test has exclusive writer access to `list`.
        unsafe { list.clear() };

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.id), None);
        assert_eq!(refs.iter().map(|node| node.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(drop_count.load(Ordering::SeqCst), 0);
    }

    // Once the read scope ends, running callbacks drops all cleared nodes while `list` stays alive.
    rcu_run_callbacks();
    assert_eq!(drop_count.load(Ordering::SeqCst), 3);

    drop(list);
    rcu_run_callbacks();
    assert_eq!(drop_count.load(Ordering::SeqCst), 3);
}

#[test]
fn test_rcu_list_drop_clears_objects() {
    let drop_count = Arc::new(AtomicUsize::new(0));
    {
        let scope = RcuReadScope::new();
        let list = RcuList::<DropCounter, DropCounter>::default();
        // SAFETY: Single-threaded test has exclusive writer access to `list`.
        unsafe {
            list.push_back(&scope, DropCounter::new(1, &drop_count));
            list.push_back(&scope, DropCounter::new(2, &drop_count));
            list.push_back(&scope, DropCounter::new(3, &drop_count));
        }

        // Hold shared references across dropping `list` so deferred reclamation waits for `scope`.
        let refs: Vec<&DropCounter> = list.iter(&scope).collect();
        drop(list);

        assert_eq!(refs.iter().map(|node| node.id).collect::<Vec<_>>(), vec![1, 2, 3]);
        assert_eq!(drop_count.load(Ordering::SeqCst), 0);
    }

    rcu_run_callbacks();

    // Once the read scope ends, the dropped list's contained objects should be dropped.
    assert_eq!(drop_count.load(Ordering::SeqCst), 3);
}

#[test]
fn test_rcu_list_iter() {
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
        }

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(2));
        assert_eq!(iter.next().map(|node| node.value), Some(3));
        assert_eq!(iter.next().map(|node| node.value), None);
    }

    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_remove() {
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
        }

        let mut cursor = list.cursor(&scope);
        cursor.advance(); // current is 2
        assert_eq!(cursor.current().map(|node| node.value), Some(2));
        unsafe { cursor.remove() };

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(3));
        assert_eq!(iter.next().map(|node| node.value), None);

        // Test removing head
        let mut cursor = list.cursor(&scope);
        unsafe { cursor.remove() };

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(3));
        assert_eq!(iter.next().map(|node| node.value), None);

        // Test removing tail
        let mut cursor = list.cursor(&scope);
        unsafe { cursor.remove() };

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), None);
    }

    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_remove_all() {
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
        }

        let mut cursor = list.cursor(&scope);
        while cursor.current().is_some() {
            unsafe { cursor.remove() };
        }

        assert_eq!(list.iter(&scope).next().map(|node| node.value), None);
    }

    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_append() {
    {
        let list1 = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list1.push_back(&scope, TestNode::new(1));
            list1.push_back(&scope, TestNode::new(2));
        }

        let list2 = RcuList::<TestNode, TestNode>::default();
        unsafe {
            list2.push_back(&scope, TestNode::new(3));
            list2.push_back(&scope, TestNode::new(4));
        }

        unsafe { list1.append(&scope, list2) };

        let mut iter = list1.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(2));
        assert_eq!(iter.next().map(|node| node.value), Some(3));
        assert_eq!(iter.next().map(|node| node.value), Some(4));
        assert_eq!(iter.next().map(|node| node.value), None);
    }

    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_append_empty() {
    // Append to an empty list.
    {
        let list1 = RcuList::<TestNode, TestNode>::default();
        let list2 = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list2.push_back(&scope, TestNode::new(1));
            list2.push_back(&scope, TestNode::new(2));
        }
        unsafe { list1.append(&scope, list2) };

        let mut iter = list1.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(2));
        assert_eq!(iter.next().map(|node| node.value), None);
    }
    rcu_run_callbacks();

    // Append an empty list.
    {
        let list1 = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list1.push_back(&scope, TestNode::new(1));
            list1.push_back(&scope, TestNode::new(2));
        }
        let list2 = RcuList::<TestNode, TestNode>::default();
        unsafe { list1.append(&scope, list2) };

        let mut iter = list1.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(2));
        assert_eq!(iter.next().map(|node| node.value), None);
    }
    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_is_empty() {
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        assert!(list.is_empty());

        unsafe {
            list.push_back(&scope, TestNode::new(1));
        }
        assert!(!list.is_empty());

        unsafe {
            list.clear();
        }
        assert!(list.is_empty());
    }

    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_split_off() {
    // Split at the beginning.
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
        }

        let new_list = unsafe { list.split_off(&scope, 0) };

        assert!(list.is_empty());
        let mut new_iter = new_list.iter(&scope);
        assert_eq!(new_iter.next().map(|node| node.value), Some(1));
        assert_eq!(new_iter.next().map(|node| node.value), Some(2));
        assert_eq!(new_iter.next().map(|node| node.value), Some(3));
        assert_eq!(new_iter.next().map(|node| node.value), None);
    }
    rcu_run_callbacks();

    // Split in the middle.
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
            list.push_back(&scope, TestNode::new(4));
        }

        let new_list = unsafe { list.split_off(&scope, 2) };

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(2));
        assert_eq!(iter.next().map(|node| node.value), None);

        let mut new_iter = new_list.iter(&scope);
        assert_eq!(new_iter.next().map(|node| node.value), Some(3));
        assert_eq!(new_iter.next().map(|node| node.value), Some(4));
        assert_eq!(new_iter.next().map(|node| node.value), None);
    }
    rcu_run_callbacks();

    // Split at the last element.
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
        }

        let new_list = unsafe { list.split_off(&scope, 2) };

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(2));
        assert_eq!(iter.next().map(|node| node.value), None);

        let mut new_iter = new_list.iter(&scope);
        assert_eq!(new_iter.next().map(|node| node.value), Some(3));
        assert_eq!(new_iter.next().map(|node| node.value), None);
    }
    rcu_run_callbacks();

    // Split one past the last element.
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
        }

        let new_list = unsafe { list.split_off(&scope, 3) };

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(2));
        assert_eq!(iter.next().map(|node| node.value), Some(3));
        assert_eq!(iter.next().map(|node| node.value), None);

        assert!(new_list.is_empty());
    }
    rcu_run_callbacks();

    // Split far past the end of the list.
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();
        unsafe {
            list.push_back(&scope, TestNode::new(1));
            list.push_back(&scope, TestNode::new(2));
            list.push_back(&scope, TestNode::new(3));
        }

        let new_list = unsafe { list.split_off(&scope, 10) };

        let mut iter = list.iter(&scope);
        assert_eq!(iter.next().map(|node| node.value), Some(1));
        assert_eq!(iter.next().map(|node| node.value), Some(2));
        assert_eq!(iter.next().map(|node| node.value), Some(3));
        assert_eq!(iter.next().map(|node| node.value), None);

        assert!(new_list.is_empty());
    }
    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_remove_null_cursor() {
    {
        let list = RcuList::<TestNode, TestNode>::default();
        let scope = RcuReadScope::new();

        // Removing at the end of an empty list must be a safe no-op returning null.
        let mut cursor = list.cursor(&scope);
        assert!(cursor.current().is_none());
        // SAFETY: Single-threaded test has exclusive writer access to `list`.
        let removed = unsafe { cursor.remove() };
        assert!(removed.is_null());

        // Advance past the end of a non-empty list and verify `remove` remains a no-op.
        // SAFETY: Single-threaded test has exclusive writer access to `list`.
        unsafe { list.push_back(&scope, TestNode::new(42)) };
        let mut cursor = list.cursor(&scope);
        cursor.advance();
        assert!(cursor.current().is_none());
        // SAFETY: Single-threaded test has exclusive writer access to `list`.
        let removed = unsafe { cursor.remove() };
        assert!(removed.is_null());
        assert_eq!(list.iter(&scope).map(|node| node.value).collect::<Vec<_>>(), vec![42]);
    }
    rcu_run_callbacks();
}

#[test]
fn test_rcu_list_remove_keeps_reader_reference_valid() {
    let drop_count = Arc::new(AtomicUsize::new(0));
    let list = RcuList::<DropCounter, DropCounter>::default();

    {
        let scope = RcuReadScope::new();
        // SAFETY: Single-threaded test has exclusive writer access to `list`.
        unsafe {
            list.push_back(&scope, DropCounter::new(1, &drop_count));
            list.push_back(&scope, DropCounter::new(2, &drop_count));
        }

        // Hold a shared reference across removal so deferred reclamation waits for `scope`.
        let first_ref = list.iter(&scope).next().unwrap();
        assert_eq!(first_ref.id, 1);

        let mut cursor = list.cursor(&scope);
        // SAFETY: Single-threaded test has exclusive writer access to `list`.
        let removed = unsafe { cursor.remove() };
        assert!(!removed.is_null());

        assert_eq!(first_ref.id, 1);
        assert_eq!(drop_count.load(Ordering::SeqCst), 0);
        assert_eq!(list.iter(&scope).map(|node| node.id).collect::<Vec<_>>(), vec![2]);
    }

    // Once the read scope ends, running callbacks drops the removed node while `list` stays alive.
    rcu_run_callbacks();
    assert_eq!(drop_count.load(Ordering::SeqCst), 1);

    drop(list);
    rcu_run_callbacks();
    assert_eq!(drop_count.load(Ordering::SeqCst), 2);
}
