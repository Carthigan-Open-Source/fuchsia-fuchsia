// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::lsm_tree::types::{FuzzyHash, MaybeContainsKey};
use crate::stable_hash::{StableHashSeed, stable_hash_seeded};
use anyhow::{Error, Result};
use bit_vec::BitVec;
use std::marker::PhantomData;
use storage_ptr_slice::PtrByteSlice;

/// A bloom filter provides a probabilistic means of determining if a layer file *might* contain
/// records related to a given key.
///
/// A bloom filter is a bitmap with two associated constants `m` and `k`.  The bitmap is `m` bits
/// wide, and there are `k` associated hash functions with the filter.
///
/// There are two operations for a bloom filter:
/// - Adding a new entry.  Each of the `k` hash functions is computed for the entry, and this hash
///   corresponds to a single bit in the bitmap.  All `k` of these bits are set to 1.
/// - Querying for an entry.  Each of the `k` hash functions is computed for the entry, and if any
///   of the corresponding bits in the bitmap are set to 0, the bloom filter returns false, which
///   means the layer file definitely does not contain records for that key.  Note that false
///   positives are possible by design; all bits may have been set by unrelated entries, in which
///   case the query returns true.
///
/// # Efficiency & Tuning
///
/// As mentioned above, there are two parameters `k` and `m` which we can tune to optimize the
/// BloomFilter.  There are three factors to consider:
/// - How much space we use for the bloom filter (i.e. `m`).
/// - How efficient the operations are (i.e. `k`, since we have to compute `k` hashes for each
///   insert/query).
/// - Minimizing false positive rate.  Increasing `k` or `m` will both reduce the false positive
///   rate.
///
/// For simplicity we fix a target false-positive rate and derive `k` and `m`.  See estimate_params.

// Returns a tuple (bloom_filter_size_bits, num_hashes).  The bloom filter will always be sized up
// to the nearest power-of-two, which makes its usage later a bit more efficient (since we take
// indexes modulo the size of the filter).
// We target a false positive rate of 0.1%, from which we can derive the constants via relationships
// described in https://en.wikipedia.org/wiki/Bloom_filter#Optimal_number_of_hash_functions.
fn estimate_params(num_items: usize) -> (usize, usize) {
    if num_items == 0 {
        return (0, 0);
    }
    const TARGET_FP_RATE: f64 = 0.001;
    use std::f64::consts::LN_2;

    let n = num_items as f64;
    let bits = ((n * TARGET_FP_RATE.ln()) / (-LN_2 * LN_2)).ceil() as u64;
    // Round up to a power-of-two number of bytes.
    let bits = std::cmp::max(bits, 8).next_power_of_two();
    let m = bits as f64;

    // The false positive rate when using `k` hashes.
    let fp_rate = |k: usize| (1f64 - (-(k as f64) / (m / n)).exp()).powf(k as f64);

    // Then, find the smallest `k` such that the probability of FP is <= TARGET_FP_RATE.
    //
    // As `k` grows, the FP rate falls until it reaches a minimum and then rises again.  Usually
    // the target is met before reaching the minimum, but occasionally (e.g. for 291,725 items)
    // the filter size is so close to the limit that no `k` meets the target.  In that case, we
    // stop at the minimum, which is the best we can do.
    let mut k = 1;
    while fp_rate(k) > TARGET_FP_RATE && fp_rate(k + 1) < fp_rate(k) {
        k += 1;
    }
    (bits as usize, k)
}

// Stop building a bloom filter once its expected false-positive rate reaches 50%.
const MAX_WRITE_FP_RATE: f64 = 0.5;

// Ignore pre-existing on-disk bloom filters once their empirical false-positive rate reaches 90%.
// Higher than `MAX_WRITE_FP_RATE` so mildly degraded legacy layers still skip disk seeks and keep
// `fsck` corruption sensitivity until they are rewritten by compaction.
const MAX_READ_FP_RATE: f64 = 0.9;

// Cap per-key fuzzy-hash partitions on insert (64 GiB at 1 MiB/bucket) so a single wide sparse
// extent inside a large minor compaction cannot run millions of un-yielded hashes on an executor
// thread.
const MAX_INSERT_HASH_PARTITIONS: usize = 65_536;

// Maximum number of fuzzy-hash inserts before `(1 - exp(-k * h / m))^k` reaches
// `MAX_WRITE_FP_RATE`.
fn max_hashes_for_filter(bits: usize, num_hashes: usize) -> usize {
    if bits == 0 || num_hashes == 0 {
        return 0;
    }
    let max_load = -(1.0 - MAX_WRITE_FP_RATE.powf(1.0 / num_hashes as f64)).ln();
    ((bits as f64 * max_load) / num_hashes as f64).floor() as usize
}

// Cap precomputed per-probe rapidhash secrets so a corrupted on-disk `num_hashes` cannot trigger an
// unbounded allocation. `estimate_params` produces at most 10 hashes in practice; if
// `estimate_params` or on-disk metadata ever exceeds this cap, remaining probes fall back to
// deriving secrets dynamically on the fly, producing identical hashes at a small extra CPU cost.
const MAX_CACHED_SEEDS: usize = 16;

fn cached_seeds(seed: u64, num_hashes: usize) -> Box<[StableHashSeed]> {
    (0..num_hashes.min(MAX_CACHED_SEEDS))
        .map(|i| StableHashSeed::new(seed.wrapping_add(i as u64)))
        .collect()
}

/// A read-only handle to a bloom filter.  To create a bloom filter, use `BloomFilterWriter`.
/// Note that the bloom filter is *not* versioned; this must be managed by the caller.
pub struct BloomFilterReader<V> {
    data: BitVec,
    seed: u64,
    num_hashes: usize,
    cached_seeds: Box<[StableHashSeed]>,
    _type: PhantomData<V>,
}

pub struct BloomFilterStats {
    pub size: usize,
    pub num_hashes: usize,
    // The percentage (rounded up to the nearest whole) of the bits which are set.
    pub fill_percentage: usize,
    saturated: bool,
}

impl BloomFilterStats {
    /// Returns true if the filter's empirical false-positive rate `(ones / bits)^k` is at or above
    /// `MAX_READ_FP_RATE` (including empty bitmaps, zero hash functions, and all-ones bitmaps).
    pub fn is_saturated(&self) -> bool {
        self.saturated
    }
}

/// The maximum number of fuzzy hash partitions that will be checked in a bloom filter query before
/// falling back to returning true.
pub const MAX_HASH_PARTITIONS: usize = 4;

impl<V: FuzzyHash> BloomFilterReader<V> {
    /// Creates a BloomFilterReader by reading the serialized contents from `buf`.
    /// `seed` and `num_hashes` must match the values passed into BloomFilterWriter.
    pub fn read(buf: PtrByteSlice<'_>, seed: u64, num_hashes: usize) -> Result<Self, Error> {
        Ok(Self::from_bytes(&buf.to_vec(), seed, num_hashes))
    }

    /// Creates a BloomFilterReader from a byte slice.
    /// `seed` and `num_hashes` must match the values passed into BloomFilterWriter.
    pub fn from_bytes(bytes: &[u8], seed: u64, num_hashes: usize) -> Self {
        Self {
            data: BitVec::from_bytes(bytes),
            seed,
            num_hashes,
            cached_seeds: cached_seeds(seed, num_hashes),
            _type: PhantomData::default(),
        }
    }

    /// Returns whether the bloom filter *might* contain the given value (or any part of it, for
    /// range-based keys).
    pub fn maybe_contains(&self, value: &V) -> MaybeContainsKey {
        let hashes = value.fuzzy_hash();
        if hashes.len() == 0 {
            return MaybeContainsKey::Maybe;
        }
        if hashes.len() > MAX_HASH_PARTITIONS {
            return MaybeContainsKey::RangeKeyTooLarge;
        }
        for hash in hashes {
            if self.maybe_contains_inner(hash) {
                return MaybeContainsKey::Maybe;
            }
        }
        MaybeContainsKey::False
    }

    fn maybe_contains_inner(&self, initial_hash: u64) -> bool {
        for seed in &self.cached_seeds {
            let hash = seed.hash_u64(initial_hash);
            let idx = hash as usize % self.data.len();
            if !self.data.get(idx).unwrap() {
                return false;
            }
        }
        for i in self.cached_seeds.len()..self.num_hashes {
            let seed = self.seed.wrapping_add(i as u64);
            let hash = stable_hash_seeded(initial_hash, seed);
            let idx = hash as usize % self.data.len();
            if !self.data.get(idx).unwrap() {
                return false;
            }
        }
        true
    }

    /// Call sparingly; this is expensive to compute.
    /// Note that the return value can be trivially cached since the reader is immutable.
    pub fn stats(&self) -> BloomFilterStats {
        let bits = self.data.len();
        let ones = self.data.count_ones();
        let fill_percentage =
            if bits == 0 { 0 } else { (100 * ones).div_ceil(bits as u64) as usize };
        let saturated = bits == 0
            || (ones as f64 / bits as f64).powf(self.num_hashes as f64) >= MAX_READ_FP_RATE;
        BloomFilterStats {
            size: bits.div_ceil(8),
            num_hashes: self.num_hashes,
            fill_percentage,
            saturated,
        }
    }

    #[cfg(test)]
    fn new_empty(num_items: usize) -> Self {
        let (bits, num_hashes) = estimate_params(num_items);
        Self {
            data: BitVec::from_elem(bits, false),
            seed: 0,
            num_hashes,
            cached_seeds: cached_seeds(0, num_hashes),
            _type: PhantomData::default(),
        }
    }

    #[cfg(test)]
    fn new_full(num_items: usize) -> Self {
        let (bits, num_hashes) = estimate_params(num_items);
        Self {
            data: BitVec::from_elem(bits, true),
            seed: 0,
            num_hashes,
            cached_seeds: cached_seeds(0, num_hashes),
            _type: PhantomData::default(),
        }
    }
}

/// A helper to build a bloom filter in-memory before serializing it.
/// Note that the bloom filter is *not* versioned; this must be managed by the caller.
pub struct BloomFilterWriter<V> {
    data: BitVec,
    seed: u64,
    num_hashes: usize,
    cached_seeds: Box<[StableHashSeed]>,
    remaining_hashes: usize,
    _type: PhantomData<V>,
}

impl<V: FuzzyHash> BloomFilterWriter<V> {
    /// Creates a new bloom filter suitable for the given input size.  See module comments for the
    /// heuristics used.
    /// `seed` is a value which is mixed into hashes in the bloom filter.  Note that it is not used
    /// in a secure manner so should not contain any secrets.  It should be unpredictable to prevent
    /// timing attacks.
    pub fn new(seed: u64, num_items: usize) -> Self {
        let (bits, num_hashes) = estimate_params(num_items);
        Self {
            data: BitVec::from_elem(bits, false),
            seed,
            num_hashes,
            cached_seeds: cached_seeds(seed, num_hashes),
            remaining_hashes: max_hashes_for_filter(bits, num_hashes),
            _type: PhantomData::default(),
        }
    }

    /// Returns the size the bloom filter will occupy when serialized.
    pub fn serialized_size(&self) -> usize {
        self.data.len() / 8
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn num_hashes(&self) -> usize {
        self.num_hashes
    }

    pub fn write<W>(&self, writer: &mut W) -> Result<(), Error>
    where
        W: std::io::Write,
    {
        Ok(writer.write_all(&self.data.to_bytes()[..])?)
    }

    /// Inserts `value`'s fuzzy hashes into the filter.
    ///
    /// Returns `false` without inserting anything if `value` would exceed the filter's hash budget
    /// or `MAX_INSERT_HASH_PARTITIONS`. The caller must discard the filter when `false` is
    /// returned to avoid false negatives.
    #[must_use]
    pub fn insert(&mut self, value: &V) -> bool {
        let hashes = value.fuzzy_hash();
        let count = hashes.len();
        if count > self.remaining_hashes || count > MAX_INSERT_HASH_PARTITIONS {
            return false;
        }
        self.remaining_hashes -= count;
        for hash in hashes {
            self.insert_inner(hash);
        }
        true
    }

    fn insert_inner(&mut self, initial_hash: u64) {
        for seed in &self.cached_seeds {
            let hash = seed.hash_u64(initial_hash);
            let idx = hash as usize % self.data.len();
            self.data.set(idx, true);
        }
        for i in self.cached_seeds.len()..self.num_hashes {
            let seed = self.seed.wrapping_add(i as u64);
            let hash = stable_hash_seeded(initial_hash, seed);
            let idx = hash as usize % self.data.len();
            self.data.set(idx, true);
        }
    }

    // Clear the bits in the bloom filter. Intended to be used for testing, e.g., to create an
    // invalid bloom filter.
    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.data.fill(false);
    }
}

#[cfg(test)]
impl<T> From<BloomFilterWriter<T>> for BloomFilterReader<T> {
    fn from(writer: BloomFilterWriter<T>) -> Self {
        Self {
            data: writer.data,
            seed: writer.seed,
            num_hashes: writer.num_hashes,
            cached_seeds: writer.cached_seeds,
            _type: PhantomData::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::lsm_tree::bloom_filter::{
        BloomFilterReader, BloomFilterWriter, MAX_CACHED_SEEDS, estimate_params,
    };
    use crate::lsm_tree::types::{FuzzyHash, MaybeContainsKey};
    use crate::object_store::allocator::AllocatorKey;
    use crate::object_store::{AttributeId, ObjectKey};
    use crate::stable_hash::stable_hash_seeded;
    use bit_vec::BitVec;
    use storage_ptr_slice::PtrByteSlice;

    #[test]
    fn estimated_params() {
        // Compare to https://hur.st/bloomfilter (keeping in mind the rounding-up of the size of the
        // bloom filter).
        assert_eq!(estimate_params(0), (0, 0));
        assert_eq!(estimate_params(1), (16, 6));
        assert_eq!(estimate_params(5000), (131072, 4));
        assert_eq!(estimate_params(50000), (1048576, 4));
        assert_eq!(estimate_params(5_000_000), (134217728, 4));
    }

    #[test]
    fn estimated_params_target_fp_rate_unreachable() {
        // For these counts, no number of hashes meets the target FP rate, so the best (10) is used.
        // These used to loop forever.
        assert_eq!(estimate_params(291_725), (4194304, 10));
        assert_eq!(estimate_params(583_449), (8388608, 10));
        assert_eq!(estimate_params(583_450), (8388608, 10));
        assert_eq!(estimate_params(1_166_897), (16777216, 10));
        assert_eq!(estimate_params(9_335_205), (134217728, 10));
    }

    const TEST_KEYS: [i32; 4] = [0, 65535, i32::MAX, i32::MIN];

    #[test]
    fn test_empty() {
        let filter = BloomFilterReader::new_empty(TEST_KEYS.len());
        for key in &TEST_KEYS {
            assert_eq!(filter.maybe_contains(key), MaybeContainsKey::False);
        }
    }

    #[test]
    fn test_full() {
        let filter = BloomFilterReader::new_full(TEST_KEYS.len());
        for key in &TEST_KEYS {
            assert_eq!(filter.maybe_contains(key), MaybeContainsKey::Maybe);
        }
    }

    #[test]
    fn test_insert() {
        for key in &TEST_KEYS {
            // Use a new filter each time so we don't get false positives.
            let mut filter = BloomFilterWriter::new(0, TEST_KEYS.len());
            assert!(filter.insert(key));
            let filter = BloomFilterReader::from(filter);
            assert_eq!(filter.maybe_contains(key), MaybeContainsKey::Maybe);
        }
    }

    #[test]
    fn test_range_key() {
        let mut filter = BloomFilterWriter::new(0, 2);
        assert!(filter.insert(&ObjectKey::extent(1, AttributeId::TEST_ID, 0..2097152)));
        assert!(filter.insert(&ObjectKey::extent(1, AttributeId::TEST_ID, 4194304..4194816)));
        let filter = BloomFilterReader::from(filter);

        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, AttributeId::TEST_ID, 0..512)),
            MaybeContainsKey::Maybe
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, AttributeId::TEST_ID, 2096640..2097152)),
            MaybeContainsKey::Maybe
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, AttributeId::TEST_ID, 2097152..2097664)),
            MaybeContainsKey::False
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, AttributeId::TEST_ID, 3145216..3145728)),
            MaybeContainsKey::False
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, AttributeId::TEST_ID, 4193792..4194816)),
            MaybeContainsKey::Maybe
        );

        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, AttributeId::TEST_ID, 0..2097664)),
            MaybeContainsKey::Maybe
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, AttributeId::TEST_ID, 2097152..4194816)),
            MaybeContainsKey::Maybe
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(
                1,
                AttributeId::TEST_ID,
                104857600..104858112
            )),
            MaybeContainsKey::False
        );
    }

    #[test]
    fn test_serde() {
        for key in &TEST_KEYS {
            // Use a new filter each time so we don't get false positives.
            let mut filter = BloomFilterWriter::new(0, 1);
            assert!(filter.insert(key));
            let num_hashes = filter.num_hashes();
            let mut buf = vec![];
            {
                let mut cursor = std::io::Cursor::new(&mut buf);
                filter.write(&mut cursor).expect("write failed");
            }
            let filter = BloomFilterReader::read(PtrByteSlice::from(&buf[..]), 0, num_hashes)
                .expect("read failed");
            assert_eq!(filter.maybe_contains(key), MaybeContainsKey::Maybe);
        }
    }

    #[test]
    fn test_excessive_partitions() {
        let mut filter = BloomFilterWriter::new(0, 1);
        assert!(filter.insert(&ObjectKey::extent(1, AttributeId::TEST_ID, 0..512)));
        let filter = BloomFilterReader::from(filter);

        // A range with > MAX_HASH_PARTITIONS partitions (e.g. 5 MiB = 5 partitions) that does not
        // match should defensively return RangeKeyTooLarge without panicking.
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(
                1,
                AttributeId::TEST_ID,
                104857600..110100480
            )),
            MaybeContainsKey::RangeKeyTooLarge
        );
    }

    #[test]
    fn test_object_extent_key_full_range() {
        const MIB: u64 = 1024 * 1024;
        let attr0 = AttributeId(0);
        let attr1 = AttributeId(1);
        let start = 512 * 1024;
        let end = 8 * MIB + 512 * 1024;

        // Size for 100 items so the bitmap is 2048 bits (`< 2%` fill for 9 buckets) and
        // deterministic with `seed = 0`. Inserting a single 8 MiB unaligned `ObjectKey::extent`
        // (`512 KiB..8.5 MiB`) must populate all 9 overlapping 1 MiB buckets (`[0..9 MiB)`), even
        // though 9 exceeds `MAX_HASH_PARTITIONS` (4).
        let mut filter = BloomFilterWriter::new(0, 100);
        assert!(filter.insert(&ObjectKey::extent(1, attr0, start..end)));
        let filter = BloomFilterReader::from(filter);

        // Queries at the exact start, exact end, and inside every 1 MiB bucket `0..9` must return
        // `Maybe`.
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, attr0, start..(start + 4096))),
            MaybeContainsKey::Maybe
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, attr0, (end - 4096)..end)),
            MaybeContainsKey::Maybe
        );
        for bucket in 0..9 {
            let probe_offset = bucket * MIB + 16 * 1024;
            assert_eq!(
                filter.maybe_contains(&ObjectKey::extent(
                    1,
                    attr0,
                    probe_offset..(probe_offset + 4096)
                )),
                MaybeContainsKey::Maybe,
                "expected hit in bucket {bucket}"
            );
        }

        // A 4-bucket (`== MAX_HASH_PARTITIONS`) query overlapping only the last bucket
        // (`[8..9 MiB)`) must still return `Maybe`.
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, attr0, (8 * MIB)..(12 * MIB))),
            MaybeContainsKey::Maybe
        );

        // Non-overlapping byte ranges, different object IDs, and different attribute IDs must
        // return `False`.
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, attr0, (9 * MIB)..(9 * MIB + 4096))),
            MaybeContainsKey::False
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, attr0, (9 * MIB)..(13 * MIB))),
            MaybeContainsKey::False
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(2, attr0, MIB..(MIB + 4096))),
            MaybeContainsKey::False
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, attr1, MIB..(MIB + 4096))),
            MaybeContainsKey::False
        );

        // Queries spanning `> MAX_HASH_PARTITIONS` (4) buckets must return `RangeKeyTooLarge`.
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, attr0, 0..(5 * MIB))),
            MaybeContainsKey::RangeKeyTooLarge
        );
        assert_eq!(
            filter.maybe_contains(&ObjectKey::extent(1, attr0, (10 * MIB)..(15 * MIB))),
            MaybeContainsKey::RangeKeyTooLarge
        );
    }

    #[test]
    fn test_empty_fuzzy_hash() {
        // Keys with an empty `FuzzyHash` iterator (such as `AllocatorKey`, e.g. when opening an
        // existing allocator layer file that still contains a bloom filter) must conservatively
        // return `Maybe` rather than `False`.
        let filter = BloomFilterReader::<AllocatorKey>::new_empty(16);
        assert_eq!(
            filter.maybe_contains(&AllocatorKey { device_range: (0..4096).into() }),
            MaybeContainsKey::Maybe
        );
    }

    #[test]
    fn test_uncached_num_hashes_fallback() {
        const SEED: u64 = 0x1234_5678_9ABC_DEF0;
        const NUM_HASHES: usize = MAX_CACHED_SEEDS + 4;
        const BITS: usize = 4096;
        let key: i32 = 42;
        let initial_hash = key.fuzzy_hash().next().unwrap();

        let mut bits = BitVec::from_elem(BITS, false);
        let probe_indices: Vec<usize> = (0..NUM_HASHES)
            .map(|i| stable_hash_seeded(initial_hash, SEED.wrapping_add(i as u64)) as usize % BITS)
            .collect();
        for &idx in &probe_indices {
            bits.set(idx, true);
        }

        let reader = BloomFilterReader::<i32>::from_bytes(&bits.to_bytes(), SEED, NUM_HASHES);
        assert_eq!(reader.cached_seeds.len(), MAX_CACHED_SEEDS);
        assert_eq!(reader.maybe_contains(&key), MaybeContainsKey::Maybe);

        // Clear a bit probed strictly by the uncached fallback path (not colliding with any cached
        // probe index) and verify `maybe_contains` returns `False`.
        let uncached_only_idx = probe_indices[MAX_CACHED_SEEDS..]
            .iter()
            .copied()
            .find(|idx| !probe_indices[..MAX_CACHED_SEEDS].contains(idx))
            .expect("expected an uncached probe index distinct from cached probes");
        bits.set(uncached_only_idx, false);
        let reader = BloomFilterReader::<i32>::from_bytes(&bits.to_bytes(), SEED, NUM_HASHES);
        assert_eq!(reader.maybe_contains(&key), MaybeContainsKey::False);
    }
}
