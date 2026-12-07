// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Comprehensive host unit tests for Layer-2 `//sdk/vx/vx_std`
//! (`HashMap<u64, _>`, `HashMap<String, _>`, `HashMap<&str, _>`,
//! `HashMap<&[u8], _>`, `HashMap<Vec<u8>, _>`, `HashSet`, `RawU64Map`,
//! `RawBytesMap`, `prelude::v1`), backed by a thread-local leak-checking mock
//! `__vx_alloc` / `__vx_dealloc` / `__vx_hash_seed` runtime.

use std::alloc::{Layout as StdLayout, alloc as std_alloc, dealloc as std_dealloc};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::mem::{align_of, size_of};
use std::ptr;
use std::rc::Rc;

use vx_std::collections::{KeyRepr, RawBytesMap, RawU64Map, hash_bytes_seeded, hash_u64_seeded};
use vx_std::prelude::v1::{
    AllocError, Box as VxBox, HashMap, HashSet, Key, String as VxString, Vec as VxVec,
};

// ============================================================================
// Thread-Local Leak-Checking Mock Runtime (`__vx_alloc` / `__vx_dealloc` / `__vx_hash_seed`)
// ============================================================================

struct MockHeap {
    live: BTreeMap<usize, (usize, usize)>,
    live_bytes: usize,
    total_allocs: usize,
    total_frees: usize,
    fail_after: Option<usize>,
    hash_seed: u64,
}

impl MockHeap {
    const fn new() -> Self {
        Self {
            live: BTreeMap::new(),
            live_bytes: 0,
            total_allocs: 0,
            total_frees: 0,
            fail_after: None,
            hash_seed: 0x517c_c1b7_2722_0a95,
        }
    }

    fn reset(&mut self) {
        for (&addr, &(size, align)) in &self.live {
            let layout = StdLayout::from_size_align(size, align).expect("recorded layout valid");
            unsafe { std_dealloc(addr as *mut u8, layout) };
        }
        self.live.clear();
        self.live_bytes = 0;
        self.total_allocs = 0;
        self.total_frees = 0;
        self.fail_after = None;
        self.hash_seed = 0x517c_c1b7_2722_0a95;
    }

    fn assert_clean(&self) {
        assert_eq!(self.live.len(), 0, "leaked allocations: {:?}", self.live);
        assert_eq!(self.live_bytes, 0, "leaked bytes: {}", self.live_bytes);
        assert_eq!(self.total_allocs, self.total_frees, "alloc/free count mismatch");
    }
}

thread_local! {
    static MOCK_HEAP: RefCell<MockHeap> = const { RefCell::new(MockHeap::new()) };
}

fn runtime_reset() {
    MOCK_HEAP.with(|h| h.borrow_mut().reset());
}

fn runtime_set_fail_after(n: Option<usize>) {
    MOCK_HEAP.with(|h| h.borrow_mut().fail_after = n);
}

fn runtime_set_seed(seed: u64) {
    MOCK_HEAP.with(|h| h.borrow_mut().hash_seed = seed);
}

fn runtime_live_allocs() -> usize {
    MOCK_HEAP.with(|h| h.borrow().live.len())
}

fn runtime_total_allocs() -> usize {
    MOCK_HEAP.with(|h| h.borrow().total_allocs)
}

fn runtime_assert_clean() {
    MOCK_HEAP.with(|h| h.borrow().assert_clean());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vx_alloc(size: usize, align: usize) -> *mut u8 {
    assert!(size > 0, "__vx_alloc called with size == 0");
    assert!(align.is_power_of_two(), "__vx_alloc called with non-pow2 align {align}");

    MOCK_HEAP.with(|cell| {
        let mut heap = cell.borrow_mut();
        if let Some(rem) = heap.fail_after {
            if rem == 0 {
                return ptr::null_mut();
            }
            heap.fail_after = Some(rem - 1);
        }

        let layout = StdLayout::from_size_align(size, align).expect("valid layout");
        let ptr = unsafe { std_alloc(layout) };
        assert!(!ptr.is_null(), "host allocator returned null");
        assert_eq!((ptr as usize) & (align - 1), 0, "host alloc misaligned");
        unsafe { ptr::write_bytes(ptr, 0xA5, size) };

        let prev = heap.live.insert(ptr as usize, (size, align));
        assert!(prev.is_none(), "duplicate live pointer {:p}", ptr);
        heap.live_bytes += size;
        heap.total_allocs += 1;
        ptr
    })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn __vx_dealloc(ptr: *mut u8, size: usize, align: usize) {
    assert!(!ptr.is_null(), "__vx_dealloc called with null ptr");
    assert!(size > 0, "__vx_dealloc called with size == 0");
    assert!(align.is_power_of_two(), "__vx_dealloc called with non-pow2 align {align}");

    MOCK_HEAP.with(|cell| {
        let mut heap = cell.borrow_mut();
        let recorded = heap
            .live
            .remove(&(ptr as usize))
            .expect("__vx_dealloc on unknown or already-freed pointer");
        assert_eq!(recorded, (size, align), "__vx_dealloc (size, align) mismatch");
        unsafe { ptr::write_bytes(ptr, 0xDE, size) };
        let layout = StdLayout::from_size_align(size, align).expect("valid layout");
        unsafe { std_dealloc(ptr, layout) };
        heap.live_bytes -= size;
        heap.total_frees += 1;
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn __vx_hash_seed() -> u64 {
    MOCK_HEAP.with(|cell| cell.borrow().hash_seed)
}

#[unsafe(no_mangle)]
pub extern "C" fn __vx_exit(code: i32) -> ! {
    std::process::exit(code)
}

// ============================================================================
// Helper Types & Compile-Time Layout Assertions
// ============================================================================

const _: () = {
    assert!(size_of::<KeyRepr>() == 1);
    assert!(align_of::<KeyRepr>() == 1);
    assert!(size_of::<RawU64Map>() == 64);
    assert!(align_of::<RawU64Map>() == 8);
    assert!(size_of::<RawBytesMap>() == 64);
    assert!(align_of::<RawBytesMap>() == 8);
    assert!(size_of::<HashMap<u64, u64>>() == 64);
    assert!(size_of::<HashMap<VxString, VxVec<u8>>>() == 64);
    assert!(size_of::<HashSet<u64>>() == 64);
    assert!(size_of::<HashSet<VxString>>() == 64);
};

struct DropTracker {
    id: u32,
    drops: Rc<Cell<usize>>,
}

impl DropTracker {
    fn new(id: u32, drops: &Rc<Cell<usize>>) -> Self {
        Self { id, drops: Rc::clone(drops) }
    }
}

impl Drop for DropTracker {
    fn drop(&mut self) {
        self.drops.set(self.drops.get() + 1);
    }
}

struct DropZst;

thread_local! {
    static ZST_DROPS: Cell<usize> = const { Cell::new(0) };
}

impl Drop for DropZst {
    fn drop(&mut self) {
        ZST_DROPS.with(|c| c.set(c.get() + 1));
    }
}

#[repr(C, align(32))]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
struct Aligned32 {
    words: [u64; 4],
}

// ============================================================================
// KeyRepr & Seeded Hashing Tests
// ============================================================================

#[test]
fn test_key_repr_and_seeded_hashing() {
    assert_eq!(<u64 as Key>::REPR, KeyRepr::U64);
    assert_eq!(<u32 as Key>::REPR, KeyRepr::U64);
    assert_eq!(<i64 as Key>::REPR, KeyRepr::U64);
    assert_eq!(<usize as Key>::REPR, KeyRepr::U64);
    assert_eq!(<VxString as Key>::REPR, KeyRepr::Bytes);
    assert_eq!(<&str as Key>::REPR, KeyRepr::Bytes);
    assert_eq!(<&[u8] as Key>::REPR, KeyRepr::Bytes);
    assert_eq!(<VxVec<u8> as Key>::REPR, KeyRepr::Bytes);

    // Different seeds produce different digests for identical inputs.
    assert_ne!(hash_bytes_seeded(1, b"fuchsia"), hash_bytes_seeded(2, b"fuchsia"));
    assert_ne!(hash_u64_seeded(1, 42), hash_u64_seeded(2, 42));
}

// ============================================================================
// HashMap<u64, V> Tests (RawU64Map Core)
// ============================================================================

#[test]
fn test_u64_hashmap_insert_overwrite_rehash_remove_and_backward_shift() {
    runtime_reset();

    let mut map: HashMap<u64, i64> = HashMap::default();
    assert!(map.is_empty());
    assert_eq!(map.len(), 0);
    assert_eq!(map.capacity(), 0);
    assert_eq!(map.get(&1), None);
    assert_eq!(map.remove(&1), None);
    assert_eq!(runtime_total_allocs(), 0);

    // Insert 200 entries triggering multiple rehashes; verify <= 70% load.
    for k in 0u64..200 {
        assert_eq!(map.try_insert(k, (k as i64) * 13 - 7), Ok(None));
        assert_eq!(map.len(), (k + 1) as usize);
        assert!(map.len() <= map.capacity());
    }
    // Zero per-key allocations for RawU64Map (only 1 live allocation: the bucket table!).
    assert_eq!(runtime_live_allocs(), 1);

    for k in 0u64..200 {
        assert_eq!(map.get(&k), Some(&((k as i64) * 13 - 7)));
    }

    // Overwrite performs zero allocations (succeeds even under OOM).
    runtime_set_fail_after(Some(0));
    assert_eq!(map.try_insert(42, 9999), Ok(Some(42 * 13 - 7)));
    assert_eq!(map.get(&42), Some(&9999));
    *map.get_mut(&42).unwrap() += 1;
    assert_eq!(map.get(&42), Some(&10000));
    runtime_set_fail_after(None);

    // Remove all odd keys, verify even keys survive backward-shift deletion.
    for k in (1u64..200).step_by(2) {
        assert_eq!(map.remove(&k), Some((k as i64) * 13 - 7));
        assert_eq!(map.remove(&k), None);
    }
    assert_eq!(map.len(), 100);
    for k in 0u64..200 {
        if k % 2 == 0 {
            let expected = if k == 42 { 10000 } else { (k as i64) * 13 - 7 };
            assert_eq!(map.get(&k), Some(&expected));
        } else {
            assert_eq!(map.get(&k), None);
        }
    }

    // Signed integer key types also work cleanly.
    let mut signed: HashMap<i32, u32> = HashMap::new();
    signed.try_insert(-1, 10).unwrap();
    signed.try_insert(0, 20).unwrap();
    signed.try_insert(i32::MIN, 30).unwrap();
    assert_eq!(signed.get(&-1), Some(&10));
    assert_eq!(signed.get(&0), Some(&20));
    assert_eq!(signed.get(&i32::MIN), Some(&30));
    drop(signed);

    drop(map);
    runtime_assert_clean();
}

#[test]
fn test_u64_hashmap_collision_wraparound_and_backward_shift() {
    runtime_reset();
    let seed = 0x1234_5678_9abc_def0;
    runtime_set_seed(seed);

    let mut b7 = Vec::new();
    let mut b0 = Vec::new();
    let mut n = 0u64;
    while b7.len() < 4 || b0.len() < 2 {
        let bucket = (hash_u64_seeded(seed, n) as usize) & 7;
        if bucket == 7 && b7.len() < 4 {
            b7.push(n);
        } else if bucket == 0 && b0.len() < 2 {
            b0.push(n);
        }
        n += 1;
    }

    let mut map: HashMap<u64, u64> = HashMap::new();
    map.try_insert(b7[0], 70).unwrap();
    map.try_insert(b0[0], 100).unwrap();
    map.try_insert(b7[1], 71).unwrap();
    map.try_insert(b0[1], 101).unwrap();
    map.try_insert(b7[2], 72).unwrap();
    assert_eq!(map.capacity(), 5);

    // Delete head of wraparound cluster at slot 7.
    assert_eq!(map.remove(&b7[0]), Some(70));
    assert_eq!(map.get(&b7[0]), None);
    assert_eq!(map.get(&b0[0]), Some(&100));
    assert_eq!(map.get(&b7[1]), Some(&71));
    assert_eq!(map.get(&b0[1]), Some(&101));
    assert_eq!(map.get(&b7[2]), Some(&72));

    // Steady-state churn keeps usable capacity at 5 (8 buckets, zero tombstones).
    for r in 0u64..100 {
        assert_eq!(map.remove(&b7[2]), Some(72));
        assert_eq!(map.try_insert(10_000 + r, r), Ok(None));
        assert_eq!(map.capacity(), 5);
        assert_eq!(map.remove(&(10_000 + r)), Some(r));
        assert_eq!(map.try_insert(b7[2], 72), Ok(None));
    }
    assert_eq!(map.capacity(), 5);

    drop(map);
    runtime_assert_clean();
}

// ============================================================================
// HashMap<String, V> & HashMap<&[u8], V> Tests (RawBytesMap Core + Borrowed Lookup)
// ============================================================================

#[test]
fn test_bytes_hashmap_string_and_slice_keys_and_borrowed_queries() {
    runtime_reset();

    // Owned vx_alloc::String keys, queried by borrowed `&str`!
    let mut smap: HashMap<VxString, i64> = HashMap::try_with_capacity(12).unwrap();
    assert!(smap.capacity() >= 16);

    smap.try_insert(VxString::try_from_str("").unwrap(), 111).unwrap();
    smap.try_insert(VxString::try_from_str("alpha").unwrap(), 1).unwrap();
    smap.try_insert(VxString::try_from_str("beta").unwrap(), 2).unwrap();
    smap.try_insert(VxString::try_from_str("café 🦀").unwrap(), 3).unwrap();

    assert_eq!(smap.get(""), Some(&111));
    assert_eq!(smap.get("alpha"), Some(&1));
    assert_eq!(smap.get("beta"), Some(&2));
    assert_eq!(smap.get("café 🦀"), Some(&3));
    assert!(smap.contains_key("alpha"));
    assert!(!smap.contains_key("gamma"));

    // Overwrite existing key returns previous value.
    assert_eq!(smap.try_insert(VxString::try_from_str("alpha").unwrap(), 99), Ok(Some(1)));
    assert_eq!(smap.get("alpha"), Some(&99));

    // Remove by borrowed `&str`.
    assert_eq!(smap.remove("beta"), Some(2));
    assert_eq!(smap.get("beta"), None);
    assert_eq!(smap.len(), 3);

    // Clear frees all key buffers, retaining only the bucket table.
    let cap = smap.capacity();
    smap.clear();
    assert_eq!(smap.len(), 0);
    assert_eq!(smap.capacity(), cap);
    assert_eq!(runtime_live_allocs(), 1);
    drop(smap);
    runtime_assert_clean();

    // Byte-slice keys (`HashMap<&[u8], Aligned32>`), including over-aligned values.
    let owned_keys: Vec<String> = (0u64..40).map(|i| format!("bin\x00key_{i}")).collect();
    let mut bmap: HashMap<&[u8], Aligned32> = HashMap::new();
    for (i, key) in owned_keys.iter().enumerate() {
        let i = i as u64;
        let val = Aligned32 { words: [i, i + 1, i + 2, i + 3] };
        assert_eq!(bmap.try_insert(key.as_bytes(), val), Ok(None));
        let r = bmap.get(key.as_bytes()).unwrap();
        assert_eq!((r as *const Aligned32 as usize) & 31, 0);
        assert_eq!(*r, val);
    }
    for key in &owned_keys {
        assert!(bmap.contains_key(key.as_bytes()));
    }
    drop(bmap);
    runtime_assert_clean();
}

// ============================================================================
// Non-Copy `Drop` Value Tracking (Overwrite, Remove, Clear, Drop, Nested, ZST)
// ============================================================================

#[test]
fn test_hashmap_non_copy_drop_values_on_both_cores() {
    runtime_reset();
    let drops = Rc::new(Cell::new(0));

    // 1. RawU64Map core with DropTracker values.
    {
        let mut m: HashMap<u64, DropTracker> = HashMap::new();
        for i in 0u64..20 {
            assert!(m.try_insert(i, DropTracker::new(i as u32, &drops)).unwrap().is_none());
        }
        assert_eq!(drops.get(), 0);

        // Overwrite returns displaced value; dropping it increments drops.
        let displaced = m.try_insert(5, DropTracker::new(500, &drops)).unwrap().unwrap();
        assert_eq!(displaced.id, 5);
        assert_eq!(drops.get(), 0);
        drop(displaced);
        assert_eq!(drops.get(), 1);

        // Remove returns value; dropping it increments drops.
        let removed = m.remove(&6).unwrap();
        assert_eq!(removed.id, 6);
        assert_eq!(drops.get(), 1);
        drop(removed);
        assert_eq!(drops.get(), 2);

        // Clear drops all 19 remaining values in place!
        m.clear();
        assert_eq!(drops.get(), 21);
        assert!(m.is_empty());

        // Re-populate and drop map: remaining 3 values dropped in Drop!
        m.try_insert(100, DropTracker::new(100, &drops)).unwrap();
        m.try_insert(101, DropTracker::new(101, &drops)).unwrap();
        m.try_insert(102, DropTracker::new(102, &drops)).unwrap();
    }
    assert_eq!(drops.get(), 24);
    runtime_assert_clean();

    // 2. RawBytesMap core with deeply nested heap-owning values:
    //    `HashMap<VxString, VxVec<VxBox<DropTracker>>>`!
    {
        let mut nested: HashMap<VxString, VxVec<VxBox<DropTracker>>> = HashMap::new();
        for k in 0u32..12 {
            let mut vec = VxVec::new();
            for j in 0u32..3 {
                vec.try_push(VxBox::try_new(DropTracker::new(k * 10 + j, &drops)).unwrap())
                    .unwrap();
            }
            let key = VxString::try_from_str(&format!("group_{k}")).unwrap();
            assert!(nested.try_insert(key, vec).unwrap().is_none());
        }
        assert_eq!(drops.get(), 24);
        assert_eq!(nested.get("group_3").unwrap().len(), 3);
        assert_eq!(nested.get("group_3").unwrap()[2].id, 32);

        // Drop `nested`: must recursively drop every Vec, every Box, every DropTracker,
        // every key copy, and the bucket table with ZERO leaks!
    }
    assert_eq!(drops.get(), 24 + 36);
    runtime_assert_clean();

    // 3. ZST `Drop` values on HashMap.
    ZST_DROPS.with(|c| c.set(0));
    {
        let mut zm: HashMap<&str, DropZst> = HashMap::new();
        zm.try_insert("a", DropZst).unwrap();
        zm.try_insert("b", DropZst).unwrap();
        zm.try_insert("c", DropZst).unwrap();
        zm.clear();
        assert_eq!(ZST_DROPS.with(|c| c.get()), 3);
        zm.try_insert("d", DropZst).unwrap();
    }
    assert_eq!(ZST_DROPS.with(|c| c.get()), 4);
    runtime_assert_clean();
}

// ============================================================================
// Exhaustive OOM Rollback Sweep (Zero Leaks, Value Drop, State Preservation)
// ============================================================================

#[test]
fn test_hashmap_oom_rollback_every_alloc_point() {
    for fail_at in 0usize..=45 {
        runtime_reset();
        let drops = Rc::new(Cell::new(0));
        runtime_set_fail_after(Some(fail_at));

        let mut map: HashMap<VxString, DropTracker> = HashMap::new();
        let mut committed: Vec<(String, u32)> = Vec::new();
        let mut rejected_count = 0usize;

        for i in 0u32..25 {
            let k = format!("oom_key_{i}");
            let len_before = map.len();
            let cap_before = map.capacity();
            match map.try_insert_ref(k.as_str(), DropTracker::new(i, &drops)) {
                Ok(None) => committed.push((k, i)),
                Ok(Some(_)) => panic!("unexpected duplicate"),
                Err(AllocError) => {
                    rejected_count += 1;
                    assert_eq!(drops.get(), rejected_count);
                    assert_eq!(map.len(), len_before);
                    assert_eq!(map.capacity(), cap_before);
                    assert!(map.get(k.as_str()).is_none());
                    break;
                }
            }
        }

        assert_eq!(map.len(), committed.len());
        for (k, id) in &committed {
            assert_eq!(map.get(k.as_str()).map(|t| t.id), Some(*id));
        }

        // Lift OOM and verify recovery.
        runtime_set_fail_after(None);
        assert!(map.try_insert_ref("recovered", DropTracker::new(999, &drops)).unwrap().is_none());
        let expected_total = committed.len() + 1 + rejected_count;
        drop(map);
        assert_eq!(drops.get(), expected_total);
        runtime_assert_clean();
    }
}

// ============================================================================
// HashSet<T> Tests
// ============================================================================

#[test]
fn test_hashset_u64_and_string() {
    runtime_reset();

    let mut iset: HashSet<u64> = HashSet::default();
    assert!(iset.is_empty());
    assert_eq!(iset.try_insert(10), Ok(true));
    assert_eq!(iset.try_insert(20), Ok(true));
    assert_eq!(iset.try_insert(10), Ok(false));
    assert_eq!(iset.len(), 2);
    assert!(iset.contains(&10));
    assert!(iset.contains(&20));
    assert!(!iset.contains(&30));
    assert!(iset.remove(&10));
    assert!(!iset.remove(&10));
    assert_eq!(iset.len(), 1);
    iset.clear();
    assert!(iset.is_empty());
    drop(iset);
    runtime_assert_clean();

    let mut sset: HashSet<VxString> = HashSet::try_with_capacity(8).unwrap();
    assert_eq!(sset.try_insert(VxString::try_from_str("one").unwrap()), Ok(true));
    assert_eq!(sset.try_insert(VxString::try_from_str("two").unwrap()), Ok(true));
    assert_eq!(sset.try_insert(VxString::try_from_str("one").unwrap()), Ok(false));
    assert!(sset.contains("one"));
    assert!(sset.contains("two"));
    assert!(!sset.contains("three"));
    assert!(sset.remove("one"));
    assert!(!sset.contains("one"));
    drop(sset);
    runtime_assert_clean();

    // Invalid dynamic layouts rejected cleanly.
    assert!(RawU64Map::new(8, 0).is_none());
    assert!(RawU64Map::new(8, 3).is_none());
    assert!(RawBytesMap::new(8, 0).is_none());
    assert!(RawBytesMap::new(8, 5).is_none());
    runtime_assert_clean();
}

/// Ported from upstream Fuchsia `//sdk/vx/vx_std/tests/vx_std_test.rs`.
#[test]
fn hash_map_and_hash_set_operations_leak_free() {
    runtime_reset();
    runtime_set_seed(0x1234_5678_9abc_def0);
    {
        let mut map: HashMap<u64, u32> = HashMap::new();
        for k in 0..40u64 {
            assert_eq!(map.try_insert(k, (k as u32) * 10).unwrap(), None);
        }
        assert_eq!(map.len(), 40);
        assert_eq!(map.try_insert(5, 999).unwrap(), Some(50));
        assert_eq!(map.get(&5), Some(&999));
        assert_eq!(map.remove(&5), Some(999));
        assert!(!map.contains_key(&5));
        assert_eq!(map.len(), 39);

        let mut smap: HashMap<VxString, u32> = HashMap::new();
        smap.try_insert(VxString::try_from_str("alpha").unwrap(), 1).unwrap();
        smap.try_insert(VxString::try_from_str("beta").unwrap(), 2).unwrap();
        assert_eq!(smap.get("alpha"), Some(&1));
        assert_eq!(smap.remove("beta"), Some(2));
        assert_eq!(smap.get("beta"), None);

        let mut set: HashSet<u64> = HashSet::new();
        assert!(set.try_insert(7).unwrap());
        assert!(!set.try_insert(7).unwrap());
        assert!(set.contains(&7));
        assert!(set.remove(&7));
        assert!(!set.contains(&7));
    }
    runtime_assert_clean();
}

#[test]
fn test_opaque_const_constructors_and_sealed_map_set_lifecycle() {
    runtime_reset();

    // Verify const-evaluation backward compatibility for non-inlined constructors & accessors.
    const EMPTY_U64_MAP: RawU64Map = RawU64Map::new(8, 8).unwrap();
    const EMPTY_BYTES_MAP: RawBytesMap = RawBytesMap::new(8, 8).unwrap();
    const EMPTY_HASH_MAP: HashMap<u64, u64> = HashMap::new();
    const EMPTY_HASH_SET: HashSet<u64> = HashSet::new();
    assert!(EMPTY_U64_MAP.is_empty());
    assert_eq!(EMPTY_U64_MAP.len(), 0);
    assert_eq!(EMPTY_U64_MAP.capacity(), 0);
    assert!(EMPTY_BYTES_MAP.is_empty());
    assert_eq!(EMPTY_BYTES_MAP.len(), 0);
    assert_eq!(EMPTY_BYTES_MAP.capacity(), 0);
    assert!(EMPTY_HASH_MAP.is_empty());
    assert_eq!(EMPTY_HASH_MAP.len(), 0);
    assert_eq!(EMPTY_HASH_MAP.capacity(), 0);
    assert!(EMPTY_HASH_SET.is_empty());
    assert_eq!(EMPTY_HASH_SET.len(), 0);
    assert_eq!(EMPTY_HASH_SET.capacity(), 0);

    // Self-sealing RawU64Map and RawBytesMap with idempotent sealed_drop.
    {
        let mut raw_u64 = RawU64Map::new(8, 8).unwrap();
        let v: u64 = 0xCAFE_BABE;
        unsafe {
            assert_eq!(
                raw_u64.try_insert_raw(7, &v as *const u64 as *const u8, ptr::null_mut()),
                Ok(false)
            );
        }
        assert_eq!(raw_u64.len(), 1);
        assert!(raw_u64.capacity() >= 8);
        raw_u64.sealed_drop();
        assert!(raw_u64.is_empty());
        assert_eq!(raw_u64.capacity(), 0);
        assert_eq!(runtime_live_allocs(), 0);

        let mut raw_bytes = RawBytesMap::new(8, 8).unwrap();
        unsafe {
            assert_eq!(
                raw_bytes.try_insert_raw(b"opaque", &v as *const u64 as *const u8, ptr::null_mut()),
                Ok(false)
            );
        }
        assert_eq!(raw_bytes.len(), 1);
        assert_eq!(runtime_live_allocs(), 2);
        raw_bytes.sealed_drop();
        assert!(raw_bytes.is_empty());
        assert_eq!(raw_bytes.capacity(), 0);
        assert_eq!(runtime_live_allocs(), 0);
    }
    runtime_assert_clean();

    // HashMap<VxString, DropTracker> and HashSet<VxString> drop cleanly.
    let drops = Rc::new(Cell::new(0));
    {
        let mut smap: HashMap<VxString, DropTracker> = HashMap::new();
        smap.try_insert_ref("a", DropTracker::new(1, &drops)).unwrap();
        smap.try_insert_ref("b", DropTracker::new(2, &drops)).unwrap();
        assert_eq!(smap.len(), 2);

        let mut sset: HashSet<VxString> = HashSet::new();
        assert_eq!(sset.try_insert_ref("x"), Ok(true));
        assert_eq!(sset.try_insert_ref("y"), Ok(true));
        assert_eq!(sset.len(), 2);
    }
    assert_eq!(drops.get(), 2);
    runtime_assert_clean();
}
