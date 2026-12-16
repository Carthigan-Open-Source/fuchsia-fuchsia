// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A [`SmallVec`]-backed store for [`litemap::LiteMap`].
//!
//! This crate provides [`SmallVecStore`], a transparent newtype around
//! `SmallVec<[(K, V); N]>` implementing the [`litemap::store`] traits, along
//! with the [`SmallVecLiteMap`] type alias.
//!
//! # Motivation
//!
//! [`LiteMap`] stores entries in a single sorted flat buffer, avoiding the
//! per-node allocations of `BTreeMap` and the bucket overhead of `HashMap`.
//! Pairing it with [`SmallVec`] lets callers store up to `N` entries inline
//! without any heap allocation, spilling to the heap only when inserting an
//! `(N + 1)`-th distinct key. This is especially useful when holding many
//! small maps (or sets, with `V = ()`) where most instances have at most `N`
//! entries.
//!
//! [`SmallVecStore`] is a newtype wrapper because Rust's orphan rule prevents
//! implementing [`litemap::store`] traits directly on [`SmallVec`] outside
//! both crates.
//!
//! # Complexity and Invariants
//!
//! - Lookup is `O(log n)` via binary search; single insertions and removals
//!   are `O(n)` due to element shifting.
//! - Bulk operations (`extend` and `from_iter`) insert directly into the
//!   inline array while the distinct key count stays within `N`, avoiding
//!   spurious heap spills on duplicate keys, and fall back to an
//!   `O((n + m) log(n + m))` sort and keep-last deduplication once spilled.
//! - Like [`Vec<(K, V)>`](Vec), [`SmallVecStore`] is an unchecked raw backing
//!   store; sortedness and key uniqueness are maintained by [`LiteMap`].
//!
//! # Example
//!
//! ```
//! use smallvec_litemap::SmallVecLiteMap;
//!
//! let mut map = SmallVecLiteMap::<u32, &str, 2>::new();
//! map.insert(2, "two");
//! map.insert(1, "one");
//! assert_eq!(map.get(&1), Some(&"one"));
//! assert_eq!(map.as_slice(), &[(1, "one"), (2, "two")]);
//! ```

use litemap::LiteMap;
use litemap::store::{
    Store, StoreBulkMut, StoreConstEmpty, StoreFromIterable, StoreFromIterator, StoreIntoIterator,
    StoreIterable, StoreIterableMut, StoreMut, StoreSlice,
};
use smallvec::SmallVec;
use std::cmp::Ordering;
use std::ops::Range;

/// A [`LiteMap`] backed by [`SmallVecStore`], storing up to `N` entries inline
/// before spilling to the heap.
pub type SmallVecLiteMap<K, V, const N: usize> = LiteMap<K, V, SmallVecStore<K, V, N>>;

/// Iterator over borrowed key-value pairs stored in a [`SmallVecStore`].
pub type KeyValueIter<'a, K, V> =
    std::iter::Map<std::slice::Iter<'a, (K, V)>, fn(&(K, V)) -> (&K, &V)>;

/// Iterator over borrowed keys and mutable values stored in a [`SmallVecStore`].
pub type KeyValueIterMut<'a, K, V> =
    std::iter::Map<std::slice::IterMut<'a, (K, V)>, fn(&mut (K, V)) -> (&K, &mut V)>;

#[inline]
fn map_f<K, V>(input: &(K, V)) -> (&K, &V) {
    (&input.0, &input.1)
}

#[inline]
fn map_f_mut<K, V>(input: &mut (K, V)) -> (&K, &mut V) {
    (&input.0, &mut input.1)
}

/// Newtype wrapper around [`SmallVec`] implementing the [`litemap::store`] traits.
///
/// Up to `N` `(K, V)` pairs are stored inline; inserting more than `N` distinct
/// keys spills to the heap.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(transparent)]
pub struct SmallVecStore<K, V, const N: usize>(SmallVec<[(K, V); N]>);

impl<K, V, const N: usize> SmallVecStore<K, V, N> {
    /// Creates an empty inline store.
    #[inline]
    pub const fn new() -> Self {
        Self(SmallVec::new_const())
    }

    /// Returns a slice of all stored key-value pairs.
    #[inline]
    pub fn as_slice(&self) -> &[(K, V)] {
        self.0.as_slice()
    }

    /// Consumes the store and returns the underlying [`SmallVec`].
    #[inline]
    pub fn into_inner(self) -> SmallVec<[(K, V); N]> {
        self.0
    }

    /// Returns `true` if the underlying [`SmallVec`] has spilled onto the heap.
    #[inline]
    pub fn spilled(&self) -> bool {
        self.0.spilled()
    }

    /// Sorts and deduplicates `self` assuming `self[..sorted_len]` was already
    /// sorted with unique keys before new items were appended.
    fn sort_and_dedup_suffix(&mut self, mut sorted_len: usize)
    where
        K: Ord,
    {
        let was_empty = sorted_len == 0;
        sorted_len += self.0[sorted_len.saturating_sub(1)..]
            .windows(2)
            .take_while(|w| w[0].0 < w[1].0)
            .count();
        if was_empty && !self.0.is_empty() {
            sorted_len += 1;
        }

        if sorted_len >= self.0.len() {
            return;
        }

        // Stable sort preserves relative order of duplicate keys so
        // `partition_dedup_keep_last` retains the last value seen for each key.
        self.0.sort_by(|a, b| a.0.cmp(&b.0));
        let new_len = partition_dedup_keep_last(self.0.as_mut_slice()).len();
        self.0.truncate(new_len);
    }
}

impl<K, V, const N: usize> Default for SmallVecStore<K, V, N> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl<K, V, const N: usize> AsRef<[(K, V)]> for SmallVecStore<K, V, N> {
    #[inline]
    fn as_ref(&self) -> &[(K, V)] {
        self.0.as_slice()
    }
}

impl<K, V, const N: usize> From<SmallVec<[(K, V); N]>> for SmallVecStore<K, V, N> {
    #[inline]
    fn from(values: SmallVec<[(K, V); N]>) -> Self {
        Self(values)
    }
}

impl<K, V, const N: usize> From<SmallVecStore<K, V, N>> for SmallVec<[(K, V); N]> {
    #[inline]
    fn from(store: SmallVecStore<K, V, N>) -> Self {
        store.0
    }
}

impl<K, V, const N: usize> FromIterator<(K, V)> for SmallVecStore<K, V, N> {
    #[inline]
    fn from_iter<T: IntoIterator<Item = (K, V)>>(iter: T) -> Self {
        Self(SmallVec::from_iter(iter))
    }
}

impl<K, V, const N: usize> StoreConstEmpty<K, V> for SmallVecStore<K, V, N> {
    const EMPTY: Self = Self::new();
}

impl<K, V, const N: usize> Store<K, V> for SmallVecStore<K, V, N> {
    #[inline]
    fn lm_len(&self) -> usize {
        self.0.len()
    }

    #[inline]
    fn lm_is_empty(&self) -> bool {
        self.0.is_empty()
    }

    #[inline]
    fn lm_get(&self, index: usize) -> Option<(&K, &V)> {
        self.0.get(index).map(map_f)
    }

    #[inline]
    fn lm_last(&self) -> Option<(&K, &V)> {
        self.0.last().map(map_f)
    }

    #[inline]
    fn lm_binary_search_by<F>(&self, mut cmp: F) -> Result<usize, usize>
    where
        F: FnMut(&K) -> Ordering,
    {
        self.0.binary_search_by(|(k, _)| cmp(k))
    }
}

impl<K, V, const N: usize> StoreSlice<K, V> for SmallVecStore<K, V, N> {
    type Slice = [(K, V)];

    #[inline]
    fn lm_get_range(&self, range: Range<usize>) -> Option<&Self::Slice> {
        self.0.get(range)
    }
}

impl<K, V, const N: usize> StoreMut<K, V> for SmallVecStore<K, V, N> {
    #[inline]
    fn lm_with_capacity(capacity: usize) -> Self {
        Self(SmallVec::with_capacity(capacity))
    }

    #[inline]
    fn lm_reserve(&mut self, additional: usize) {
        self.0.reserve(additional);
    }

    #[inline]
    fn lm_get_mut(&mut self, index: usize) -> Option<(&K, &mut V)> {
        self.0.get_mut(index).map(map_f_mut)
    }

    #[inline]
    fn lm_push(&mut self, key: K, value: V) {
        self.0.push((key, value));
    }

    #[inline]
    fn lm_insert(&mut self, index: usize, key: K, value: V) {
        self.0.insert(index, (key, value));
    }

    #[inline]
    fn lm_remove(&mut self, index: usize) -> (K, V) {
        self.0.remove(index)
    }

    #[inline]
    fn lm_clear(&mut self) {
        self.0.clear();
    }
}

impl<K: Ord, V, const N: usize> StoreBulkMut<K, V> for SmallVecStore<K, V, N> {
    #[inline]
    fn lm_retain<F>(&mut self, mut predicate: F)
    where
        F: FnMut(&K, &V) -> bool,
    {
        self.0.retain(|(k, v)| predicate(k, v));
    }

    #[inline]
    fn lm_extend<I>(&mut self, other: I)
    where
        I: IntoIterator<Item = (K, V)>,
    {
        let mut iter = other.into_iter();
        // While inline, insert into the sorted array directly so duplicate keys
        // never trigger a spurious heap spill when the distinct key count fits
        // within `N`.
        if !self.0.spilled() {
            while let Some((k, v)) = iter.next() {
                match self.0.binary_search_by(|(existing_k, _)| existing_k.cmp(&k)) {
                    Ok(idx) => {
                        self.0[idx] = (k, v);
                    }
                    Err(pos) if self.0.len() < N => {
                        self.0.insert(pos, (k, v));
                    }
                    Err(_) => {
                        // At least `N + 1` distinct keys exist; spill once and
                        // finish via the O((n + m) log(n + m)) bulk path.
                        let sorted_len = self.0.len();
                        self.0.reserve(iter.size_hint().0.saturating_add(1));
                        self.0.push((k, v));
                        self.0.extend(iter);
                        self.sort_and_dedup_suffix(sorted_len);
                        return;
                    }
                }
            }
            return;
        }

        let sorted_len = self.0.len();
        self.0.extend(iter);
        self.sort_and_dedup_suffix(sorted_len);
    }
}

/// Moves the *last* element of each consecutive run of equal keys to the front
/// of `v` and returns the deduplicated prefix slice.
#[inline]
fn partition_dedup_keep_last<K: Eq, V>(v: &mut [(K, V)]) -> &mut [(K, V)] {
    if v.len() <= 1 {
        return v;
    }

    let mut read_idx = 1;
    let mut write_idx = 1;

    while let Some((before_read, [read, ..])) = v.split_at_mut_checked(read_idx) {
        let prev_write = &mut before_read[write_idx - 1];
        if read.0 == prev_write.0 {
            std::mem::swap(read, prev_write);
        } else {
            if let Some(write) = before_read.get_mut(write_idx) {
                std::mem::swap(read, write);
            }
            write_idx += 1;
        }
        read_idx += 1;
    }

    &mut v[..write_idx]
}

impl<K: Ord, V, const N: usize> StoreFromIterable<K, V> for SmallVecStore<K, V, N> {
    #[inline]
    fn lm_sort_from_iter<I: IntoIterator<Item = (K, V)>>(iter: I) -> Self {
        let mut store = Self::new();
        store.lm_extend(iter);
        store
    }
}

impl<'a, K: 'a, V: 'a, const N: usize> StoreIterable<'a, K, V> for SmallVecStore<K, V, N> {
    type KeyValueIter = KeyValueIter<'a, K, V>;

    #[inline]
    fn lm_iter(&'a self) -> Self::KeyValueIter {
        self.0.as_slice().iter().map(map_f)
    }
}

impl<'a, K: 'a, V: 'a, const N: usize> StoreIterableMut<'a, K, V> for SmallVecStore<K, V, N> {
    type KeyValueIterMut = KeyValueIterMut<'a, K, V>;

    #[inline]
    fn lm_iter_mut(&'a mut self) -> Self::KeyValueIterMut {
        self.0.as_mut_slice().iter_mut().map(map_f_mut)
    }
}

impl<K, V, const N: usize> StoreIntoIterator<K, V> for SmallVecStore<K, V, N> {
    type KeyValueIntoIter = smallvec::IntoIter<[(K, V); N]>;

    #[inline]
    fn lm_into_iter(self) -> Self::KeyValueIntoIter {
        self.0.into_iter()
    }

    #[inline]
    fn lm_extend_end(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    #[inline]
    fn lm_extend_start(&mut self, other: Self) {
        self.0.insert_many(0, other.0);
    }
}

impl<K, V, const N: usize> StoreFromIterator<K, V> for SmallVecStore<K, V, N> {}

#[cfg(test)]
mod tests {
    use super::*;

    const SORTED_DATA: &[(u32, u64)] = &[
        (106, 4816),
        (147, 9864),
        (188, 8588),
        (252, 6031),
        (434, 2518),
        (574, 8500),
        (607, 3756),
        (619, 4965),
        (663, 2669),
        (724, 9211),
    ];

    const RANDOM_DATA: &[(u32, u64)] = &[
        (546, 7490),
        (273, 4999),
        (167, 8078),
        (176, 2101),
        (373, 1304),
        (339, 9613),
        (561, 3620),
        (301, 1214),
        (483, 4453),
        (704, 5359),
    ];

    fn assert_maps_equal<const N: usize>(
        small: &SmallVecLiteMap<u32, u64, N>,
        reference: &LiteMap<u32, u64>,
    ) {
        assert_eq!(small.len(), reference.len());
        assert_eq!(small.is_empty(), reference.is_empty());
        assert_eq!(small.first(), reference.first());
        assert_eq!(small.last(), reference.last());
        assert_eq!(small.as_slice(), reference.as_slice());
        assert_eq!(small.iter().collect::<Vec<_>>(), reference.iter().collect::<Vec<_>>());
        assert_eq!(
            small.iter().rev().collect::<Vec<_>>(),
            reference.iter().rev().collect::<Vec<_>>()
        );
        assert_eq!(
            small.clone().into_iter().collect::<Vec<_>>(),
            reference.clone().into_iter().collect::<Vec<_>>()
        );
        for (i, (k, v)) in reference.iter().enumerate() {
            assert_eq!(small.get_indexed(i), Some((k, v)));
            assert_eq!(small.get(k), Some(v));
        }
        assert_eq!(small.get_indexed(reference.len()), None);
    }

    fn run_full_equivalence_suite<const N: usize>() {
        let mut small: SmallVecLiteMap<u32, u64, N> = SmallVecLiteMap::new();
        let mut reference: LiteMap<u32, u64> = LiteMap::new();
        assert_maps_equal(&small, &reference);

        for &(k, v) in SORTED_DATA {
            assert_eq!(small.try_append(k, v), None);
            assert_eq!(reference.try_append(k, v), None);
        }
        assert_maps_equal(&small, &reference);

        for &(k, v) in RANDOM_DATA {
            assert_eq!(small.try_append(k, v), Some((k, v)));
            assert_eq!(reference.try_append(k, v), Some((k, v)));
        }
        for &(k, v) in RANDOM_DATA {
            assert_eq!(small.insert(k, v), reference.insert(k, v));
        }
        assert_maps_equal(&small, &reference);

        // Mutating values via `iter_mut` and `entry`.
        for (_, v) in small.iter_mut() {
            *v += 1;
        }
        for (_, v) in reference.iter_mut() {
            *v += 1;
        }
        assert_maps_equal(&small, &reference);

        // `extend_from_litemap` with full overlap, append, and prepend paths.
        let dup_small = small.clone();
        let dup_ref = reference.clone();
        let left_small = small.extend_from_litemap(dup_small).expect("duplicates");
        let left_ref = reference.extend_from_litemap(dup_ref).expect("duplicates");
        assert_maps_equal(&left_small, &left_ref);
        assert_maps_equal(&small, &reference);

        small.retain(|_, v| v % 2 == 0);
        reference.retain(|_, v| v % 2 == 0);
        assert_maps_equal(&small, &reference);

        // Prepend disjoint smaller keys and append disjoint larger keys.
        let lower_small: SmallVecLiteMap<u32, u64, N> = [(1, 10), (2, 20)].into_iter().collect();
        let lower_ref: LiteMap<u32, u64> = [(1, 10), (2, 20)].into_iter().collect();
        assert!(small.extend_from_litemap(lower_small).is_none());
        assert!(reference.extend_from_litemap(lower_ref).is_none());
        assert_maps_equal(&small, &reference);

        let upper_small: SmallVecLiteMap<u32, u64, N> =
            [(900, 90), (901, 91)].into_iter().collect();
        let upper_ref: LiteMap<u32, u64> = [(900, 90), (901, 91)].into_iter().collect();
        assert!(small.extend_from_litemap(upper_small).is_none());
        assert!(reference.extend_from_litemap(upper_ref).is_none());
        assert_maps_equal(&small, &reference);

        // `get_indexed_range` slice access.
        assert_eq!(small.get_indexed_range(1..4), reference.get_indexed_range(1..4));

        // `extend` with overlapping, unsorted, and duplicate keys (last wins).
        let extra = [(2, 22), (900, 9000), (900, 9001), (1, 11), (500, 50), (500, 51)];
        small.extend(extra);
        reference.extend(extra);
        assert_maps_equal(&small, &reference);

        // `remove` missing and present keys.
        assert_eq!(small.remove(&175), reference.remove(&175));
        assert_eq!(small.remove(&500), reference.remove(&500));
        assert_maps_equal(&small, &reference);

        // `clear`.
        small.clear();
        reference.clear();
        assert_maps_equal(&small, &reference);
    }

    #[test]
    fn test_equivalence_across_inline_capacities() {
        run_full_equivalence_suite::<0>();
        run_full_equivalence_suite::<1>();
        run_full_equivalence_suite::<2>();
        run_full_equivalence_suite::<4>();
        run_full_equivalence_suite::<32>();
    }

    #[test]
    fn test_inline_and_spill_semantics() {
        // Zero-sized value adds no layout overhead over `SmallVec<[K; N]>`.
        assert_eq!(
            std::mem::size_of::<SmallVecLiteMap<u64, (), 2>>(),
            std::mem::size_of::<SmallVec<[u64; 2]>>()
        );

        // `const` construction works via `StoreConstEmpty`.
        const EMPTY: SmallVecLiteMap<u32, u32, 2> = SmallVecLiteMap::new();
        assert!(EMPTY.is_empty());

        // Duplicate `lm_extend` / `lm_sort_from_iter` with <= N distinct keys
        // stays inline without spilling to the heap.
        let mut store = SmallVecStore::<u32, &str, 2>::lm_sort_from_iter([
            (2, "b1"),
            (1, "a1"),
            (2, "b2"),
            (1, "a2"),
        ]);
        assert!(!store.spilled());
        assert_eq!(store.as_slice(), &[(1, "a2"), (2, "b2")]);

        // Extending again with only duplicate keys keeps it inline and keeps last value.
        store.lm_extend([(2, "b3"), (1, "a3"), (2, "b4")]);
        assert!(!store.spilled());
        assert_eq!(store.as_slice(), &[(1, "a3"), (2, "b4")]);

        // Extending with a 3rd distinct key plus trailing duplicate keys transitions
        // cleanly to the heap and preserves last-value-wins ordering.
        store.lm_extend([(1, "a4"), (3, "c1"), (2, "b5"), (3, "c2"), (0, "z1")]);
        assert!(store.spilled());
        assert_eq!(store.as_slice(), &[(0, "z1"), (1, "a4"), (2, "b5"), (3, "c2")]);

        // `into_inner` and `From` round-trip.
        let sv: SmallVec<[(u32, &str); 2]> = store.clone().into();
        assert_eq!(SmallVecStore::from(sv), store);
    }

    #[test]
    fn test_zero_inline_capacity_extend_fast_and_slow_paths() {
        let mut map: SmallVecLiteMap<u32, &str, 0> = SmallVecLiteMap::default();
        assert!(map.is_empty());

        // Sorted distinct initial extend (fast path).
        map.extend([(1, "a"), (2, "b"), (3, "c")]);
        assert_eq!(map.as_slice(), &[(1, "a"), (2, "b"), (3, "c")]);

        // Unsorted + duplicate extend (slow path).
        map.extend([(2, "b2"), (0, "z"), (2, "b3")]);
        assert_eq!(map.as_slice(), &[(0, "z"), (1, "a"), (2, "b3"), (3, "c")]);
    }

    #[test]
    fn test_default_without_kv_default_bounds() {
        #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
        struct NoDefault(u32);

        let mut map: SmallVecLiteMap<NoDefault, NoDefault, 2> = SmallVecLiteMap::default();
        map.insert(NoDefault(2), NoDefault(20));
        map.insert(NoDefault(1), NoDefault(10));
        assert_eq!(map.get(&NoDefault(1)), Some(&NoDefault(10)));
    }

    #[test]
    fn test_extend_replaces_key_consistently_across_spill() {
        #[derive(Clone, Debug)]
        struct TaggedKey {
            id: u32,
            tag: u32,
        }
        impl PartialEq for TaggedKey {
            fn eq(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }
        impl Eq for TaggedKey {}
        impl PartialOrd for TaggedKey {
            fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
                Some(self.cmp(other))
            }
        }
        impl Ord for TaggedKey {
            fn cmp(&self, other: &Self) -> Ordering {
                self.id.cmp(&other.id)
            }
        }

        let mut small: SmallVecLiteMap<TaggedKey, u32, 2> = SmallVecLiteMap::new();
        let mut reference: LiteMap<TaggedKey, u32> = LiteMap::new();

        // Duplicate keys while staying inline replace the full `(K, V)` tuple.
        let batch1 = [
            (TaggedKey { id: 1, tag: 10 }, 1),
            (TaggedKey { id: 1, tag: 20 }, 2),
            (TaggedKey { id: 2, tag: 30 }, 3),
        ];
        small.extend(batch1.clone());
        reference.extend(batch1);
        let tags =
            |s: &[(TaggedKey, u32)]| s.iter().map(|(k, v)| (k.id, k.tag, *v)).collect::<Vec<_>>();
        assert_eq!(tags(small.as_slice()), tags(reference.as_slice()));
        assert_eq!(tags(small.as_slice()), vec![(1, 20, 2), (2, 30, 3)]);

        // Trigger spill mid-extend and verify inline + spilled duplicates match `Vec`.
        let batch2 = [
            (TaggedKey { id: 1, tag: 40 }, 4),
            (TaggedKey { id: 3, tag: 50 }, 5),
            (TaggedKey { id: 2, tag: 60 }, 6),
            (TaggedKey { id: 3, tag: 70 }, 7),
        ];
        small.extend(batch2.clone());
        reference.extend(batch2);
        assert_eq!(tags(small.as_slice()), tags(reference.as_slice()));
        assert_eq!(tags(small.as_slice()), vec![(1, 40, 4), (2, 60, 6), (3, 70, 7)]);
    }
}
