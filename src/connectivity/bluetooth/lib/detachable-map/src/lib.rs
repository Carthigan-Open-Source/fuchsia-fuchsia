// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fuchsia_sync::RwLock;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::hash::Hash;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};

// TODO(https://fxbug.dev/42154109): This would be so so much easier with Arc::new_cyclic.

type InnerMap<K, V> = HashMap<K, (Arc<V>, Arc<AtomicBool>)>;

/// A weak reference to an entry in a DetachableMap. This is a weak reference, if the entry is
/// detached or the map is dropped before it is upgraded, the entry can be gone.
pub struct DetachableWeak<K, V> {
    /// Weak reference to the value, upgrading this doesn't guarantee it's in the map, but usually
    /// it is.
    inner: Weak<V>,
    parent: Weak<RwLock<InnerMap<K, V>>>,
    /// Key reference, shared with all DetachableWeaks that reference the same entry in `parent`.
    /// false if anyone detached the entry or the key was replaced in `parent`, to prevent removing
    /// an entry at the same key.
    key_ref: Arc<AtomicBool>,
    /// A copy of `key` that can be used whenever.
    key: K,
}

impl<K: Clone, V> Clone for DetachableWeak<K, V> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            parent: self.parent.clone(),
            key_ref: self.key_ref.clone(),
            key: self.key.clone(),
        }
    }
}

impl<K: Hash + Eq, V> DetachableWeak<K, V> {
    fn new(
        item: &Arc<V>,
        parent: Weak<RwLock<InnerMap<K, V>>>,
        key: K,
        key_ref: Arc<AtomicBool>,
    ) -> Self {
        Self { inner: Arc::downgrade(item), parent, key, key_ref }
    }

    /// Attempt to upgrade the weak pointer to an Arc, extending the lifetime of the value if
    /// successful. Returns None if the item has been dropped (e.g. by another client detaching
    /// this or by the map being dropped).
    pub fn upgrade(&self) -> Option<Arc<V>> {
        self.inner.upgrade()
    }

    /// Destroys the original reference to this vended item.
    /// If other references to the item exist (from `upgrade`), it will not be dropped until those
    /// references are dropped.
    pub fn detach(self) {
        let Some(parent) = self.parent.upgrade() else {
            return;
        };
        let removed = {
            let mut lock = parent.write();
            if self.key_ref.swap(false, Ordering::Relaxed) {
                // Dropping this reference only frees the key_ref and value if no other references
                // are held.
                lock.remove(&self.key)
            } else {
                None
            }
        };
        // Drop the removed value outside the write lock in case its Drop impl accesses this map.
        drop(removed);
    }

    /// Get a reference to the key for this entry.
    pub fn key(&self) -> &K {
        &self.key
    }
}

pub struct LazyEntry<K, V> {
    parent: Weak<RwLock<InnerMap<K, V>>>,
    key: K,
}

impl<K: Clone, V> Clone for LazyEntry<K, V> {
    fn clone(&self) -> Self {
        Self { parent: self.parent.clone(), key: self.key.clone() }
    }
}

impl<K: Hash + Eq + Clone, V> LazyEntry<K, V> {
    fn new(parent: Weak<RwLock<InnerMap<K, V>>>, key: K) -> Self {
        Self { parent, key }
    }

    /// Get a reference to the key that this entry is built for.
    pub fn key(&self) -> &K {
        &self.key
    }

    /// Attempt to insert into the map at `key`. Returns a detachable weak entry if the value was
    /// inserted, and Err(value) if the item already existed or the map has been dropped.
    pub fn try_insert(&self, value: V) -> Result<DetachableWeak<K, V>, V> {
        let Some(parent) = self.parent.upgrade() else {
            return Err(value);
        };
        match parent.write().entry(self.key.clone()) {
            Entry::Occupied(_) => Err(value),
            Entry::Vacant(entry) => {
                let value = Arc::new(value);
                let key_ref = Arc::new(AtomicBool::new(true));
                let weak = DetachableWeak::new(
                    &value,
                    self.parent.clone(),
                    self.key.clone(),
                    key_ref.clone(),
                );
                let _ = entry.insert((value, key_ref));
                Ok(weak)
            }
        }
    }

    /// Attempt to resolve the entry to a weak reference, as returned by `DetachableMap::get`.
    /// Returns None if the key does not exist or the map has been dropped.
    pub fn get(&self) -> Option<DetachableWeak<K, V>> {
        let parent = self.parent.upgrade()?;
        parent.read().get(&self.key).and_then(|(v, key_ref)| {
            let map = self.parent.clone();
            let key_ref = key_ref.clone();
            let key = self.key.clone();
            Some(DetachableWeak::new(&v, map, key, key_ref))
        })
    }
}

/// A Map with detachable entries.  After retrieval, entries can be "detached", removing them from
/// the map, allowing any client to expire the key in the map.  They are weak, and can be upgraded
/// to a strong reference to the stored object.
pub struct DetachableMap<K, V> {
    /// The map. For each key, it holds a reference to the value, and a shared bool indicating if
    /// the paired value is still in the map.
    map: Arc<RwLock<InnerMap<K, V>>>,
}

impl<K: Hash + Eq + Clone, V> Default for DetachableMap<K, V> {
    fn default() -> Self {
        Self { map: Arc::new(RwLock::new(HashMap::new())) }
    }
}

impl<K: Hash + Eq + Clone, V> DetachableMap<K, V> {
    /// Creates an empty `DetachableMap`.   The map is initially empty.
    pub fn new() -> DetachableMap<K, V> {
        Default::default()
    }

    /// Inserts a new item into the map at `key`
    /// Returns a reference to the old item at `key` if one existed or None otherwise.
    pub fn insert(&mut self, key: K, value: V) -> Option<Arc<V>> {
        let mut lock = self.map.write();
        let new_pair = (Arc::new(value), Arc::new(AtomicBool::new(true)));
        if let Some((prev_val, old_key_ref)) = lock.insert(key, new_pair) {
            old_key_ref.store(false, Ordering::Relaxed);
            Some(prev_val)
        } else {
            None
        }
    }

    /// True if the map contains a value for the specified key  The key may be any borrowed form of
    /// the key's type, with `Hash` and `Eq` matching the type.
    pub fn contains_key<Q: ?Sized>(&self, key: &Q) -> bool
    where
        K: Borrow<Q>,
        Q: Hash + Eq,
    {
        self.map.read().contains_key(key)
    }

    /// Returns a detachable reference to the value at the given key, if it exists.
    pub fn get(&self, key: &K) -> Option<DetachableWeak<K, V>> {
        self.map.read().get(key).and_then(|(v, key_ref)| {
            let map = Arc::downgrade(&self.map);
            let key_ref = key_ref.clone();
            let key = key.clone();
            Some(DetachableWeak::new(&v, map, key, key_ref))
        })
    }

    /// Returns a lazy entry. Lazy Entries can be used later to attempt to insert into the map if
    /// the key doesn't exist.
    /// They can also be resolved to a detachable reference (as returned by `DetachableMap::get`) if
    /// the key already exists.
    pub fn lazy_entry(&self, key: &K) -> LazyEntry<K, V> {
        LazyEntry::new(Arc::downgrade(&self.map), key.clone())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[derive(Default, Debug, PartialEq)]
    struct TestStruct {
        data: u32,
    }

    #[test]
    fn contains_keys() {
        let mut map = DetachableMap::default();

        assert!(map.insert(0, TestStruct { data: 45 }).is_none());

        assert!(map.contains_key(&0));

        let detached = map.get(&0);
        assert!(detached.is_some());
        // Detaching removes it from the map.
        detached.unwrap().detach();

        assert_eq!(false, map.contains_key(&0));
    }

    #[test]
    fn upgrade_detached() {
        let mut map = DetachableMap::default();

        assert!(map.insert(0, TestStruct { data: 45 }).is_none());

        let detached = map.get(&0);
        assert!(detached.is_some());
        let detached = detached.unwrap();
        let detached_clone = detached.clone();

        let second = map.get(&0);
        assert!(second.is_some());
        let second = second.unwrap();

        let upgraded = detached.upgrade().expect("should be able to upgrade");

        // Detaching should mean we can't get it from the map anymore (and consumes second)
        second.detach();

        assert!(map.get(&0).is_none());

        // We can still upgrade because it's still around from the strong ref.
        let second_up = detached.upgrade().expect("should be able to upgrade");
        let third_up = detached_clone.upgrade().expect("should be able to upgrade");

        // Dropping all the strong refs means neither can upgrade anymore though.
        drop(upgraded);
        drop(second_up);
        drop(third_up);

        assert!(detached.upgrade().is_none());

        // Detaching twice doesn't do anything (and doesn't panic)
        detached.detach();
    }

    #[test]
    fn cant_detach_replaced_key() {
        let mut map = DetachableMap::default();

        assert!(map.insert(0, TestStruct { data: 12 }).is_none());

        let detached = map.get(&0).expect("key is in");

        // Replace the struct in the original map, keeping the data around.
        let replaced = map.insert(0, TestStruct { data: 34 });

        // Can still upgrade to the old data, since it's still alive.
        assert_eq!(TestStruct { data: 12 }, *detached.upgrade().expect("data is still alive"));

        // dropping the old data means upgrade fails though.
        drop(replaced);

        assert!(detached.upgrade().is_none());

        // Trying to detach from an earlier generation will not remove the new data.
        detached.detach();

        let new_detached = map.get(&0).expect("key was replaced");

        assert_eq!(TestStruct { data: 34 }, *new_detached.upgrade().expect("should be there"));

        // Detaching from a cloned one has no effect, even if the key was re-added before we try.
        let cloned = new_detached.clone();
        let another = map.get(&0).expect("still there");

        new_detached.detach();

        assert!(map.get(&0).is_none());

        // We don't replace any data, it got detached above.
        let replaced = map.insert(0, TestStruct { data: 45 });
        assert!(replaced.is_none());

        // This doesn't remove the new data either though.
        cloned.detach();
        assert!(map.get(&0).is_some());
        // Even if we didn't clone it from the same DetachedWeak.
        another.detach();
        assert!(map.get(&0).is_some());
    }

    #[test]
    fn lazy_entry() {
        let map = DetachableMap::default();

        // Should be able to get an entry before the key exists.
        let entry = map.lazy_entry(&1);

        // Can't get a reference if the key doesn't exist.
        assert!(entry.get().is_none());

        // We can insert though.
        let detachable =
            entry.try_insert(TestStruct { data: 45 }).expect("should be able to insert");

        // Can't insert if there's something there though.
        let second_val = TestStruct { data: 56 };
        let returned_val =
            entry.try_insert(second_val).err().expect("should get an error when trying to insert");
        assert_eq!(56, returned_val.data);

        assert!(entry.get().is_some());

        // If we detach though, the entry is empty again, and we can insert again.
        detachable.detach();

        assert!(entry.get().is_none());

        let new = entry.try_insert(returned_val).expect("should be able to insert after removal");

        // Deopping the new entry doesn't remove it from the map.
        drop(new);

        let still_there = map.get(&1).expect("should be there");
        assert!(still_there.upgrade().is_some());
    }

    #[derive(Debug)]
    struct DropTracker {
        dropped: Arc<AtomicBool>,
    }

    impl Drop for DropTracker {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }

    #[test]
    fn dropping_map_drops_entries_with_outstanding_weak() {
        let mut map = DetachableMap::default();
        let dropped_0 = Arc::new(AtomicBool::new(false));
        let dropped_1 = Arc::new(AtomicBool::new(false));

        assert!(map.insert(0, DropTracker { dropped: dropped_0.clone() }).is_none());
        assert!(map.insert(1, DropTracker { dropped: dropped_1.clone() }).is_none());

        let weak = map.get(&0).expect("key exists");
        drop(map);

        assert!(dropped_0.load(Ordering::Relaxed));
        assert!(dropped_1.load(Ordering::Relaxed));
        assert!(weak.upgrade().is_none());

        // Detaching after the map is dropped is a no-op and does not panic.
        weak.detach();
    }

    #[test]
    fn dropping_map_preserves_upgraded_arc_until_dropped() {
        let mut map = DetachableMap::default();
        let dropped = Arc::new(AtomicBool::new(false));

        assert!(map.insert(0, DropTracker { dropped: dropped.clone() }).is_none());

        let weak = map.get(&0).expect("key exists");
        let strong = weak.upgrade().expect("should upgrade");
        drop(map);

        // The upgraded Arc keeps the value alive even after the map is dropped.
        assert!(!dropped.load(Ordering::Relaxed));
        assert!(weak.upgrade().is_some());

        // Once all strong references are dropped, the value is dropped.
        drop(strong);
        assert!(dropped.load(Ordering::Relaxed));
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn dropping_map_invalidates_lazy_entry() {
        let mut map = DetachableMap::default();
        let dropped = Arc::new(AtomicBool::new(false));
        assert!(map.insert(0, DropTracker { dropped: dropped.clone() }).is_none());

        let existing_entry = map.lazy_entry(&0);
        let vacant_entry = map.lazy_entry(&1);
        drop(map);

        // Outstanding LazyEntries must not keep the map or its entries alive.
        assert!(dropped.load(Ordering::Relaxed));
        assert!(existing_entry.get().is_none());
        assert!(vacant_entry.get().is_none());

        // Inserting into a dropped map returns Err(value).
        let insert_dropped = Arc::new(AtomicBool::new(false));
        let returned = vacant_entry
            .try_insert(DropTracker { dropped: insert_dropped.clone() })
            .err()
            .expect("cannot insert into dropped map");
        assert!(!insert_dropped.load(Ordering::Relaxed));
        drop(returned);
        assert!(insert_dropped.load(Ordering::Relaxed));
    }

    struct DetachOnDrop {
        other: Option<DetachableWeak<u32, DetachOnDrop>>,
    }

    impl Drop for DetachOnDrop {
        fn drop(&mut self) {
            if let Some(other) = self.other.take() {
                other.detach();
            }
        }
    }

    #[test]
    fn detach_drops_value_outside_lock() {
        let mut map = DetachableMap::default();
        assert!(map.insert(1, DetachOnDrop { other: None }).is_none());
        let weak_1 = map.get(&1).expect("key 1 exists");

        assert!(map.insert(0, DetachOnDrop { other: Some(weak_1) }).is_none());
        let weak_0 = map.get(&0).expect("key 0 exists");

        // Detaching key 0 drops its value, which calls `detach()` on key 1.
        // This would deadlock if key 0's value were dropped while holding the write lock.
        weak_0.detach();

        assert!(!map.contains_key(&0));
        assert!(!map.contains_key(&1));
    }
}
