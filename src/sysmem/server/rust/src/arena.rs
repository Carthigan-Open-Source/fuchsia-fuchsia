// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Generational arena with typed copyable handles.
//!
//! Used by `LogicalBufferCollection` to store the `NodeProperties` tree without self-referential
//! pointers or per-node `Rc<RefCell<_>>` wrappers. Because each handle carries a slot generation,
//! stale `NodeId` values held by in-flight async tasks or sibling references are detected in O(1)
//! after a subtree is failed or pruned.

use std::cmp::Ordering;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::marker::PhantomData;

/// Generational handle into an [`Arena<T, Tag>`].
///
/// `Tag` is a zero-sized marker type distinguishing arenas of different element kinds at compile
/// time (it does not distinguish separate `Arena<T, Tag>` instances sharing the same `Tag`, so
/// callers must only pass an `ArenaId` to the arena that minted it). `ArenaId` is `Copy`
/// regardless of whether `T` or `Tag` is `Copy`.
pub struct ArenaId<Tag> {
    index: u32,
    generation: u32,
    _tag: PhantomData<fn() -> Tag>,
}

impl<Tag> Copy for ArenaId<Tag> {}

impl<Tag> Clone for ArenaId<Tag> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<Tag> PartialEq for ArenaId<Tag> {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && self.generation == other.generation
    }
}

impl<Tag> Eq for ArenaId<Tag> {}

impl<Tag> PartialOrd for ArenaId<Tag> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<Tag> Ord for ArenaId<Tag> {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.index, self.generation).cmp(&(other.index, other.generation))
    }
}

impl<Tag> Hash for ArenaId<Tag> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.index.hash(state);
        self.generation.hash(state);
    }
}

impl<Tag> fmt::Debug for ArenaId<Tag> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ArenaId({}:{})", self.index, self.generation)
    }
}

#[cfg(test)]
impl<Tag> ArenaId<Tag> {
    /// Returns the raw slot index (for diagnostics/logging only).
    pub fn index(self) -> u32 {
        self.index
    }

    /// Returns the slot generation (for diagnostics/logging only).
    pub fn generation(self) -> u32 {
        self.generation
    }
}

struct Slot<T> {
    // Monotonically increasing generation for this slot. Incremented on every removal; if a slot
    // ever reaches `u32::MAX`, it is permanently retired (never pushed back to `free_list`) so
    // ABA reuse of a stale `ArenaId` is impossible.
    generation: u32,
    value: Option<T>,
}

/// Generational arena storing values of type `T` addressed by [`ArenaId<Tag>`].
pub struct Arena<T, Tag = T> {
    slots: Vec<Slot<T>>,
    free_list: Vec<u32>,
    len: usize,
    _tag: PhantomData<fn() -> Tag>,
}

impl<T, Tag> Default for Arena<T, Tag> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, Tag> Arena<T, Tag> {
    /// Creates an empty arena.
    pub fn new() -> Self {
        Self { slots: Vec::new(), free_list: Vec::new(), len: 0, _tag: PhantomData }
    }

    /// Returns the number of live elements currently stored in the arena.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the arena contains no live elements.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Inserts `value` and returns its generational [`ArenaId`].
    pub fn insert(&mut self, value: T) -> ArenaId<Tag> {
        self.insert_with(|_| value)
    }

    /// Allocates a slot, invokes `make_value` with the slot's [`ArenaId`], and stores the result.
    ///
    /// Useful for self-identifying tree nodes (e.g., `NodeProperties`) that store their own
    /// `NodeId` upon creation.
    pub fn insert_with(&mut self, make_value: impl FnOnce(ArenaId<Tag>) -> T) -> ArenaId<Tag> {
        if let Some(index) = self.free_list.pop() {
            let slot = &mut self.slots[index as usize];
            debug_assert!(slot.value.is_none());
            let id = ArenaId { index, generation: slot.generation, _tag: PhantomData };
            slot.value = Some(make_value(id));
            self.len += 1;
            id
        } else {
            let index =
                u32::try_from(self.slots.len()).expect("Arena exceeded u32::MAX slot capacity");
            let generation = 0;
            let id = ArenaId { index, generation, _tag: PhantomData };
            self.slots.push(Slot { generation, value: Some(make_value(id)) });
            self.len += 1;
            id
        }
    }

    /// Returns `true` if `id` refers to a currently live element.
    pub fn contains(&self, id: ArenaId<Tag>) -> bool {
        self.slots
            .get(id.index as usize)
            .is_some_and(|slot| slot.generation == id.generation && slot.value.is_some())
    }

    /// Returns a shared reference to the element identified by `id`, or `None` if removed/stale.
    pub fn get(&self, id: ArenaId<Tag>) -> Option<&T> {
        let slot = self.slots.get(id.index as usize)?;
        if slot.generation == id.generation { slot.value.as_ref() } else { None }
    }

    /// Returns a mutable reference to the element identified by `id`, or `None` if removed/stale.
    pub fn get_mut(&mut self, id: ArenaId<Tag>) -> Option<&mut T> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation == id.generation { slot.value.as_mut() } else { None }
    }

    /// Returns simultaneous mutable references to two distinct live elements, or `None` if either ID
    /// is stale or `a == b`.
    #[cfg(test)]
    pub fn get2_mut(&mut self, a: ArenaId<Tag>, b: ArenaId<Tag>) -> Option<(&mut T, &mut T)> {
        if a.index == b.index {
            return None;
        }
        let a_idx = a.index as usize;
        let b_idx = b.index as usize;
        if a_idx >= self.slots.len() || b_idx >= self.slots.len() {
            return None;
        }
        let (slot_a, slot_b) = if a_idx < b_idx {
            let (left, right) = self.slots.split_at_mut(b_idx);
            (&mut left[a_idx], &mut right[0])
        } else {
            let (left, right) = self.slots.split_at_mut(a_idx);
            (&mut right[0], &mut left[b_idx])
        };
        if slot_a.generation != a.generation || slot_b.generation != b.generation {
            return None;
        }
        match (slot_a.value.as_mut(), slot_b.value.as_mut()) {
            (Some(val_a), Some(val_b)) => Some((val_a, val_b)),
            _ => None,
        }
    }

    /// Removes and returns the element identified by `id`, invalidating `id` for all future lookups.
    pub fn remove(&mut self, id: ArenaId<Tag>) -> Option<T> {
        let slot = self.slots.get_mut(id.index as usize)?;
        if slot.generation != id.generation {
            return None;
        }
        let value = slot.value.take()?;
        self.len -= 1;
        if let Some(next_gen) = slot.generation.checked_add(1) {
            slot.generation = next_gen;
            self.free_list.push(id.index);
        }
        Some(value)
    }

    /// Iterates over all live `(ArenaId<Tag>, &T)` entries in slot-index order.
    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = (ArenaId<Tag>, &T)> {
        self.slots.iter().enumerate().filter_map(|(idx, slot)| {
            let value = slot.value.as_ref()?;
            // `insert_with` enforces `self.slots.len() <= u32::MAX`, so `idx as u32` never
            // truncates.
            let id = ArenaId { index: idx as u32, generation: slot.generation, _tag: PhantomData };
            Some((id, value))
        })
    }

    /// Iterates over all live `(ArenaId<Tag>, &mut T)` entries in slot-index order.
    #[cfg(test)]
    pub fn iter_mut(&mut self) -> impl Iterator<Item = (ArenaId<Tag>, &mut T)> {
        self.slots.iter_mut().enumerate().filter_map(|(idx, slot)| {
            let value = slot.value.as_mut()?;
            // `insert_with` enforces `self.slots.len() <= u32::MAX`, so `idx as u32` never
            // truncates.
            let id = ArenaId { index: idx as u32, generation: slot.generation, _tag: PhantomData };
            Some((id, value))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestTag;
    type TestId = ArenaId<TestTag>;

    #[fuchsia::test]
    fn insert_get_remove_and_generation_reuse() {
        let mut arena: Arena<String, TestTag> = Arena::new();
        assert!(arena.is_empty());

        let id0 = arena.insert("zero".to_string());
        let id1 = arena.insert_with(|id| format!("one-{:?}", id));
        assert_eq!(arena.len(), 2);
        assert!(arena.contains(id0));
        assert!(arena.contains(id1));
        assert_eq!(arena.get(id0).map(String::as_str), Some("zero"));
        assert!(arena.get(id1).unwrap().starts_with("one-"));

        assert_eq!(arena.remove(id0), Some("zero".to_string()));
        assert_eq!(arena.len(), 1);
        assert!(!arena.contains(id0));
        assert_eq!(arena.get(id0), None);
        assert_eq!(arena.remove(id0), None);

        // Next insert reuses slot 0 with a new generation, keeping stale `id0` invalid.
        let id2 = arena.insert("reused".to_string());
        assert_eq!(id2.index(), id0.index());
        assert_ne!(id2.generation(), id0.generation());
        assert_ne!(id2, id0);
        assert_eq!(arena.get(id0), None);
        assert_eq!(arena.get(id2).map(String::as_str), Some("reused"));
    }

    #[fuchsia::test]
    fn get2_mut_handles_both_orders_and_rejects_alias() {
        let mut arena: Arena<u32, TestTag> = Arena::new();
        let a: TestId = arena.insert(10);
        let b: TestId = arena.insert(20);

        assert!(arena.get2_mut(a, a).is_none());

        {
            let (va, vb) = arena.get2_mut(a, b).unwrap();
            *va += 1;
            *vb += 2;
        }
        {
            let (vb, va) = arena.get2_mut(b, a).unwrap();
            *vb += 3;
            *va += 4;
        }
        assert_eq!(arena.get(a), Some(&15));
        assert_eq!(arena.get(b), Some(&25));

        arena.remove(a);
        assert!(arena.get2_mut(a, b).is_none());
        assert!(arena.get2_mut(b, a).is_none());
    }

    #[fuchsia::test]
    fn iter_skips_removed_slots() {
        let mut arena: Arena<u32, TestTag> = Arena::new();
        let a = arena.insert(1);
        let b = arena.insert(2);
        let c = arena.insert(3);
        arena.remove(b);

        let items: Vec<(TestId, u32)> = arena.iter().map(|(id, &v)| (id, v)).collect();
        assert_eq!(items, vec![(a, 1), (c, 3)]);

        for (_, v) in arena.iter_mut() {
            *v *= 10;
        }
        assert_eq!(arena.get(a), Some(&10));
        assert_eq!(arena.get(c), Some(&30));
    }
}
