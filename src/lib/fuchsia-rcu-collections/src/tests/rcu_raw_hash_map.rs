// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::rcu_raw_hash_map::*;
use fuchsia_rcu::{RcuDroppable, RcuReadScope, rcu_run_callbacks};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};

#[test]
fn test_rcu_hash_map_custom_hasher() {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::BuildHasherDefault;
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    let map = RcuRawHashMap::with_capacity_and_hasher(10, hasher);
    let scope = RcuReadScope::new();
    unsafe {
        map.insert(&scope, 1, 10);
    }
    assert_eq!(map.get(&scope, &1), Some(&10));
}

#[test]
fn test_rcu_hash_map_insert_and_get() {
    let map = RcuRawHashMap::default();
    let scope = RcuReadScope::new();
    unsafe {
        map.insert(&scope, 1, 10);
        map.insert(&scope, 2, 20);
    }

    assert_eq!(map.get(&scope, &1), Some(&10));
    assert_eq!(map.get(&scope, &2), Some(&20));
    assert_eq!(map.get(&scope, &3), None);

    std::mem::drop(scope);
    rcu_run_callbacks();
}

#[test]
fn test_rcu_hash_map_remove() {
    let map = RcuRawHashMap::default();
    let scope = RcuReadScope::new();
    unsafe {
        map.insert(&scope, 1, 10);
        map.insert(&scope, 2, 20);
    }

    assert_eq!(map.get(&scope, &1), Some(&10));

    unsafe {
        assert_eq!(map.remove(&1), Some(10));
    }

    assert_eq!(map.get(&scope, &1), None);
    assert_eq!(map.get(&scope, &2), Some(&20));

    std::mem::drop(scope);
    rcu_run_callbacks();
}

#[test]
fn test_rcu_hash_map_insert_update() {
    let map = RcuRawHashMap::default();
    let scope = RcuReadScope::new();
    unsafe {
        map.insert(&scope, 1, 10);
    }

    assert_eq!(map.get(&scope, &1), Some(&10));

    let result = unsafe { map.insert(&scope, 1, 100) };
    assert!(matches!(result, InsertionResult::Updated(10)));

    assert_eq!(map.get(&scope, &1), Some(&100));

    std::mem::drop(scope);
    rcu_run_callbacks();
}

#[test]
fn test_rcu_hash_map_cursor() {
    let map = RcuRawHashMap::default();
    let scope = RcuReadScope::new();
    unsafe {
        map.insert(&scope, 1, 10);
        map.insert(&scope, 2, 20);
        map.insert(&scope, 3, 30);
    }

    let mut cursor = map.cursor(&scope);

    assert_eq!(cursor.current(), Some((&1, &10)));
    cursor.advance();
    assert_eq!(cursor.current(), Some((&2, &20)));

    unsafe {
        cursor.remove();
    }

    assert_eq!(cursor.current(), Some((&3, &30)));
    assert_eq!(map.get(&scope, &2), None);

    cursor.advance();
    assert_eq!(cursor.current(), None);

    std::mem::drop(scope);
    rcu_run_callbacks();
}

#[test]
fn test_rcu_hash_map_grow_maintains_order() {
    let map = RcuRawHashMap::default();
    let scope = RcuReadScope::new();
    let num_elements = INITIAL_CAPACITY * 3;
    let mut expected_order = Vec::new();

    for i in 0..num_elements {
        unsafe {
            map.insert(&scope, i, i * 10);
        }
        expected_order.push((i, i * 10));
    }

    let mut cursor = map.cursor(&scope);
    let mut actual_order = Vec::new();

    while let Some((key, value)) = cursor.current() {
        actual_order.push((*key, *value));
        cursor.advance();
    }

    assert_eq!(actual_order, expected_order);

    std::mem::drop(scope);
    rcu_run_callbacks();
}

#[test]
fn test_rcu_hash_map_grow_overwrites_maintain_order() {
    let map = RcuRawHashMap::default();
    let scope = RcuReadScope::new();
    let num_elements = INITIAL_CAPACITY * 3;
    let mut expected_order = Vec::new();

    for i in 0..num_elements {
        unsafe {
            map.insert(&scope, i, i * 10);
        }
        expected_order.push((i, i * 10));
    }

    // Overwrite some existing entries and add new ones
    unsafe {
        map.insert(&scope, 5, 500);
        map.insert(&scope, INITIAL_CAPACITY * 3, (INITIAL_CAPACITY * 3) * 10); // New entry
    }
    expected_order.retain(|(k, _)| *k != 5);
    expected_order.push((5, 500));
    expected_order.push((INITIAL_CAPACITY * 3, (INITIAL_CAPACITY * 3) * 10));

    let mut cursor = map.cursor(&scope);
    let mut actual_order = Vec::new();

    while let Some((key, value)) = cursor.current() {
        actual_order.push((*key, *value));
        cursor.advance();
    }

    assert_eq!(actual_order, expected_order);

    std::mem::drop(scope);
    rcu_run_callbacks();
}

#[test]
fn test_rcu_hash_map_grow() {
    let map = RcuRawHashMap::default();
    let scope = RcuReadScope::new();
    for i in 0..(INITIAL_CAPACITY * 3) {
        unsafe {
            map.insert(&scope, i, i * 10);
        }
    }

    for i in 0..(INITIAL_CAPACITY * 3) {
        assert_eq!(map.get(&scope, &i), Some(&(i * 10)));
    }

    std::mem::drop(scope);
    rcu_run_callbacks();
}

#[test]
fn test_rcu_hash_map_capacity_zero() {
    let map = RcuRawHashMap::with_capacity(0);
    let scope = RcuReadScope::new();

    assert_eq!(map.get(&scope, &1), None);

    unsafe {
        map.insert(&scope, 1, 10);
    }
    assert_eq!(map.get(&scope, &1), Some(&10));

    unsafe {
        assert_eq!(map.remove(&1), Some(10));
    }
    assert_eq!(map.get(&scope, &1), None);

    std::mem::drop(scope);
    rcu_run_callbacks();
}

#[test]
fn test_rcu_hash_map_bucket_lengths() {
    #[derive(Default)]
    struct ConstantHasher;
    impl std::hash::Hasher for ConstantHasher {
        fn finish(&self) -> u64 {
            0
        }
        fn write(&mut self, _bytes: &[u8]) {}
    }

    let hasher = std::hash::BuildHasherDefault::<ConstantHasher>::default();
    let map = RcuRawHashMap::with_capacity_and_hasher(10, hasher);
    let scope = RcuReadScope::new();

    assert_eq!(map.bucket_lengths(&scope).len(), 5);
    assert_eq!(map.bucket_lengths(&scope).sum::<usize>(), 0);

    unsafe {
        map.insert(&scope, 1, 10);
        map.insert(&scope, 2, 20);
        map.insert(&scope, 3, 30);
    }

    let lengths: Vec<usize> = map.bucket_lengths(&scope).collect();
    assert_eq!(lengths.len(), 5);
    assert_eq!(lengths.iter().sum::<usize>(), 3);
    assert_eq!(lengths.iter().filter(|&&len| len > 0).count(), 1);
    assert_eq!(lengths.iter().copied().max(), Some(3));

    std::mem::drop(scope);
    rcu_run_callbacks();
}

const LIVE_SENTINEL: u64 = 0x55AA_55AA_55AA_55AA;
const DROPPED_SENTINEL: u64 = 0xDEAD_BEEF_DEAD_BEEF;

#[derive(Debug)]
struct TrackedValue {
    state: AtomicU64,
    key: usize,
    generation: usize,
    payload: String,
    live_count: Arc<AtomicUsize>,
}

impl TrackedValue {
    fn new(key: usize, generation: usize, live_count: Arc<AtomicUsize>) -> Self {
        live_count.fetch_add(1, Ordering::SeqCst);
        Self {
            state: AtomicU64::new(LIVE_SENTINEL),
            key,
            generation,
            payload: format!("k={key},g={generation}"),
            live_count,
        }
    }

    fn assert_live(&self, expected_key: usize) {
        assert_eq!(
            self.state.load(Ordering::Acquire),
            LIVE_SENTINEL,
            "observed dropped TrackedValue for key {expected_key}"
        );
        assert_eq!(self.key, expected_key);
        assert!(self.payload.starts_with("k="));
    }
}

impl Clone for TrackedValue {
    fn clone(&self) -> Self {
        self.assert_live(self.key);
        self.live_count.fetch_add(1, Ordering::SeqCst);
        Self {
            state: AtomicU64::new(LIVE_SENTINEL),
            key: self.key,
            generation: self.generation,
            payload: self.payload.clone(),
            live_count: Arc::clone(&self.live_count),
        }
    }
}

impl Drop for TrackedValue {
    fn drop(&mut self) {
        let previous = self.state.swap(DROPPED_SENTINEL, Ordering::AcqRel);
        assert_eq!(previous, LIVE_SENTINEL, "TrackedValue dropped more than once");
        self.live_count.fetch_sub(1, Ordering::SeqCst);
    }
}

// SAFETY: `TrackedValue::drop` only updates atomics and frees its owned `String` without blocking
// or thread affinity.
unsafe impl RcuDroppable for TrackedValue {}

#[test]
fn test_rcu_hash_map_drop_accounting() {
    let live_count = Arc::new(AtomicUsize::new(0));
    let map = RcuRawHashMap::with_capacity(0);
    let before_grow = INITIAL_CAPACITY * 2;
    let num_entries = INITIAL_CAPACITY * 3;

    {
        let scope = RcuReadScope::new();
        for key in 0..before_grow {
            // SAFETY: Single-threaded test has exclusive writer access to `map`.
            let result = unsafe {
                map.insert(&scope, key, TrackedValue::new(key, 0, Arc::clone(&live_count)))
            };
            assert!(matches!(result, InsertionResult::Inserted(_)));
        }

        // Capture references before crossing the `grow()` threshold so they stay held across the
        // table resize and retirement of the old bucket table.
        assert_eq!(map.bucket_lengths(&scope).len(), INITIAL_CAPACITY);
        let observed_before_grow: Vec<_> = map.iter(&scope).collect();
        assert_eq!(observed_before_grow.len(), before_grow);

        for key in before_grow..num_entries {
            // SAFETY: Single-threaded test has exclusive writer access to `map`.
            let result = unsafe {
                map.insert(&scope, key, TrackedValue::new(key, 0, Arc::clone(&live_count)))
            };
            assert!(matches!(result, InsertionResult::Inserted(_)));
        }
        assert_eq!(map.bucket_lengths(&scope).len(), INITIAL_CAPACITY * 2);

        for (key, value) in &observed_before_grow {
            value.assert_live(**key);
        }

        // Hold references across update, remove, and clear to verify reclamation waits for `scope`.
        let observed_before: Vec<_> = map.iter(&scope).collect();
        assert_eq!(observed_before.len(), num_entries);

        // SAFETY: Single-threaded test has exclusive writer access to `map`.
        let updated =
            unsafe { map.insert(&scope, 0, TrackedValue::new(0, 1, Arc::clone(&live_count))) };
        assert!(matches!(updated, InsertionResult::Updated(old) if old.generation == 0));

        // SAFETY: Single-threaded test has exclusive writer access to `map`.
        let removed = unsafe { map.remove(&1) };
        assert!(matches!(removed, Some(old) if old.generation == 0));

        // SAFETY: Single-threaded test has exclusive writer access to `map`.
        unsafe { map.clear() };
        assert!(map.is_empty());

        for (key, value) in observed_before_grow {
            value.assert_live(*key);
        }
        for (key, value) in observed_before {
            value.assert_live(*key);
        }
    }

    drop(map);
    // Two callback passes drain both retired bucket tables and the entries cleared when those
    // bucket tables drop.
    rcu_run_callbacks();
    rcu_run_callbacks();
    assert_eq!(live_count.load(Ordering::SeqCst), 0);
}

#[test]
fn test_rcu_hash_map_concurrent_updates_removes_and_iter() {
    const NUM_READER_THREADS: usize = 4;
    const WRITER_ITERATIONS: usize = 2_000;
    const KEY_SPACE: usize = 64;
    const CLEAR_INTERVAL: usize = 500;

    struct SetDoneOnDrop<'a>(&'a AtomicBool);
    impl Drop for SetDoneOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Release);
        }
    }

    let live_count = Arc::new(AtomicUsize::new(0));
    let map = RcuRawHashMap::<usize, TrackedValue>::with_capacity(0);
    let done = AtomicBool::new(false);
    let start_barrier = Barrier::new(NUM_READER_THREADS + 2);

    std::thread::scope(|thread_scope| {
        for _ in 0..NUM_READER_THREADS {
            thread_scope.spawn(|| {
                start_barrier.wait();
                loop {
                    {
                        let scope = RcuReadScope::new();
                        for (key, value) in map.iter(&scope) {
                            value.assert_live(*key);
                        }
                        for key in map.keys(&scope) {
                            if let Some(value) = map.get(&scope, key) {
                                value.assert_live(*key);
                            }
                        }
                        for value in map.values(&scope) {
                            value.assert_live(value.key);
                        }
                    }
                    if done.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::yield_now();
                }
            });
        }

        thread_scope.spawn(|| {
            start_barrier.wait();
            while !done.load(Ordering::Acquire) {
                rcu_run_callbacks();
                std::thread::yield_now();
            }
        });

        start_barrier.wait();
        let _mark_done = SetDoneOnDrop(&done);
        for iteration in 0..WRITER_ITERATIONS {
            let scope = RcuReadScope::new();
            let primary_key = iteration % KEY_SPACE;
            let update_key = (iteration + 1) % KEY_SPACE;
            // SAFETY: This thread is the sole writer to `map`.
            unsafe {
                map.insert(
                    &scope,
                    primary_key,
                    TrackedValue::new(primary_key, iteration, Arc::clone(&live_count)),
                );
                map.insert(
                    &scope,
                    update_key,
                    TrackedValue::new(update_key, iteration, Arc::clone(&live_count)),
                );
                if iteration % 3 == 0 {
                    let remove_key = (iteration + 7) % KEY_SPACE;
                    let _ = map.remove(&remove_key);
                }
                if iteration > 0 && iteration % CLEAR_INTERVAL == 0 {
                    map.clear();
                }
            }
        }
    });

    drop(map);
    rcu_run_callbacks();
    rcu_run_callbacks();
    assert_eq!(live_count.load(Ordering::SeqCst), 0);
}
