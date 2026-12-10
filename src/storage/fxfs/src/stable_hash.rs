// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Provides a set of stable, performant, non-cryptographic hash functions. The main purpose of this
//! module is to ensure consistency in calculating hashes for values persisted on disk. For
//! simplicity, this provides high-level [`stable_hash`], [`stable_hash_seeded`], and
//! [`StableHashSeed`] APIs.
//!
//! Currently uses the `rapidhash` v3 portable algorithm (`rapidhash::v3`).
//!
//! *WARNING*: These functions are **not** intended for use in security sensitive contexts.

use rapidhash::v3::{RapidSecrets, RapidStreamHasherV3, rapidhash_v3_inline};
use std::hash::{Hash, Hasher};

/// Randomly generated so that we have a different default seed and secrets than the underlying
/// library.
const SEED: u64 = 0x0E91685CC9C613AB;
const DEFAULT_SECRETS: RapidSecrets = RapidSecrets::seed(SEED);

/// Adapter implementing [`Hasher`] over [`RapidStreamHasherV3`] with fixed little-endian integer
/// encoding so hash outputs are independent of host endianness and pointer width.
struct StableHasher<'a>(RapidStreamHasherV3<'a>);

impl Hasher for StableHasher<'_> {
    #[inline(always)]
    fn finish(&self) -> u64 {
        self.0.finish()
    }

    #[inline(always)]
    fn write(&mut self, bytes: &[u8]) {
        self.0.write(bytes);
    }

    #[inline(always)]
    fn write_u8(&mut self, value: u8) {
        self.0.write(&[value]);
    }

    #[inline(always)]
    fn write_u16(&mut self, value: u16) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_u32(&mut self, value: u32) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_u64(&mut self, value: u64) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_u128(&mut self, value: u128) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_usize(&mut self, value: usize) {
        const _: () = assert!(std::mem::size_of::<usize>() <= std::mem::size_of::<u64>());
        self.0.write(&(value as u64).to_le_bytes());
    }

    #[inline(always)]
    fn write_i8(&mut self, value: i8) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_i16(&mut self, value: i16) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_i32(&mut self, value: i32) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_i64(&mut self, value: i64) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_i128(&mut self, value: i128) {
        self.0.write(&value.to_le_bytes());
    }

    #[inline(always)]
    fn write_isize(&mut self, value: isize) {
        const _: () = assert!(std::mem::size_of::<isize>() <= std::mem::size_of::<i64>());
        self.0.write(&(value as i64).to_le_bytes());
    }
}

/// Calculate the stable hash of `value`, where `value` implements [`Hash`].
#[inline(always)]
pub fn stable_hash(value: impl Hash) -> u64 {
    stable_hash_with_secrets(value, &DEFAULT_SECRETS)
}

/// Precomputed secrets for repeated seeded stable hashing with the same seed.
#[derive(Clone, Copy, Debug)]
pub struct StableHashSeed(RapidSecrets);

impl StableHashSeed {
    /// Derives reusable rapidhash v3 secrets from `seed`.
    #[inline]
    pub const fn new(seed: u64) -> Self {
        Self(RapidSecrets::seed(seed))
    }

    /// Calculates the stable hash of `value` using these precomputed secrets.
    #[inline(always)]
    pub fn hash(&self, value: impl Hash) -> u64 {
        stable_hash_with_secrets(value, &self.0)
    }

    /// Calculates the stable hash of a `u64` directly without constructing streaming hasher state.
    /// Produces identical output to [`Self::hash`].
    #[inline(always)]
    pub const fn hash_u64(&self, value: u64) -> u64 {
        rapidhash_v3_inline::<true, false, false>(&value.to_le_bytes(), &self.0)
    }
}

/// Calculate the stable hash of `value` using the given `seed`. `value` must implement [`Hash`].
#[inline(always)]
pub fn stable_hash_seeded(value: impl Hash, seed: u64) -> u64 {
    StableHashSeed::new(seed).hash(value)
}

#[inline(always)]
fn stable_hash_with_secrets(value: impl Hash, secrets: &RapidSecrets) -> u64 {
    let mut hasher = StableHasher(RapidStreamHasherV3::new(secrets));
    value.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests {
    use crate::stable_hash::{
        DEFAULT_SECRETS, SEED, StableHashSeed, stable_hash, stable_hash_seeded,
    };
    use rapidhash::v3::rapidhash_v3_seeded;
    use std::hash::{Hash, Hasher};

    const HASH_CHANGED_ERROR: &'static str = "ERROR: Hash calculation has changed!
This is a breaking change for the fxfs on-disk format and will result in filesystem corruption.
Please consult the storage team for further information, or see https://fxbug.dev/419133532.";

    /// Writes exact raw bytes to the hasher without `str::hash`'s trailing `0xff` terminator or
    /// `[u8]::hash`'s length prefix.
    struct RawBytes<'a>(&'a [u8]);

    impl Hash for RawBytes<'_> {
        fn hash<H: Hasher>(&self, state: &mut H) {
            state.write(self.0);
        }
    }

    /// Feeds multiple byte slices sequentially to test streaming chunk boundaries.
    struct ChunkedBytes<'a>(&'a [&'a [u8]]);

    impl Hash for ChunkedBytes<'_> {
        fn hash<H: Hasher>(&self, state: &mut H) {
            for chunk in self.0 {
                state.write(chunk);
            }
        }
    }

    /// Ensure hash stability for [`stable_hash`]. If this test fails, the hash algorithm
    /// has changed, and existing images will appear to be corrupt.
    ///
    /// See https://fxbug.dev/419133532 for details.
    #[test]
    fn hash_stability_default_seed() {
        const TEST_CASES_DEFAULT_SEED: [(&str, u64); 4] = [
            ("Hey, Mr. Tambourine Man, play a song for me", 0x3D1D0E6229CB764A),
            ("Take me on a trip upon your magic swirling ship", 0x03DD28912029EDDC),
            ("Far from the twisted reach of ..... sorrow", 0x72814C1496B3F750),
            ("Yes, to dance beneath the diamond sky", 0x1DBF745F22651D2A),
        ];

        for (input, expected_hash) in TEST_CASES_DEFAULT_SEED {
            let calculated_hash = stable_hash(input);
            assert_eq!(calculated_hash, expected_hash, "{}", HASH_CHANGED_ERROR);
            assert_eq!(stable_hash_seeded(input, SEED), expected_hash, "{}", HASH_CHANGED_ERROR);
        }
    }

    /// Ensure hash stability for [`stable_hash_seeded`] and [`StableHashSeed`]. If this test
    /// fails, the hash algorithm has changed, and existing images will appear to be corrupt.
    ///
    /// See https://fxbug.dev/419133532 for details.
    #[test]
    fn hash_stability_custom_seed() {
        const CUSTOM_SEED: u64 = 0x6090973e8c9301cf;
        const TEST_CASES_CUSTOM_SEED: [(&str, u64); 4] = [
            ("Don't carry the world upon your shoulders", 0x206FC53BE1CD053D),
            ("For, well, you know that it's a fool who plays it cool", 0x84B7EB4CFF9560D7),
            ("By making his world a little colder", 0x70D948268881AB58),
            ("Na-na-na-na-na, na-na-na-na", 0x20330EFDD1D35B77),
        ];

        let precomputed = StableHashSeed::new(CUSTOM_SEED);
        for (input, expected_hash) in TEST_CASES_CUSTOM_SEED {
            let calculated_hash = stable_hash_seeded(input, CUSTOM_SEED);
            assert_eq!(calculated_hash, expected_hash, "{}", HASH_CHANGED_ERROR);
            assert_eq!(precomputed.hash(input), expected_hash, "{}", HASH_CHANGED_ERROR);
        }
    }

    /// Ensure hash stability across exact rapidhash v3 internal length thresholds (0, <=3, <=16,
    /// 48, 112-byte chunk boundary, and 224-byte unrolled loop) and verify equivalence with bulk
    /// `rapidhash_v3_seeded`.
    #[test]
    fn hash_stability_boundary_lengths() {
        const BOUNDARY_CASES: [(usize, u64); 12] = [
            (0, 0xDD38156BD3ABA49D),
            (1, 0x987F7BB95A4E3065),
            (3, 0x67E7F9A62BA5F32A),
            (4, 0x1A244984E18242B4),
            (8, 0xC2F755555F5ED8A8),
            (16, 0xDF04D0BD558269FE),
            (17, 0x34720BBC0274145C),
            (48, 0xBA3E4A96C0B5068C),
            (112, 0x871F827E5CA6D684),
            (113, 0x71727E6E97BA784E),
            (224, 0x83C3F34B249F204F),
            (225, 0xF0D8183E8103376C),
        ];

        for (len, expected_hash) in BOUNDARY_CASES {
            let raw: Vec<u8> = (0..len).map(|i| b'a' + (i % 26) as u8).collect();
            assert_eq!(stable_hash(RawBytes(&raw)), expected_hash, "{}", HASH_CHANGED_ERROR);
            assert_eq!(
                rapidhash_v3_seeded(&raw, &DEFAULT_SECRETS),
                expected_hash,
                "{}",
                HASH_CHANGED_ERROR
            );
        }
    }

    /// Ensure multi-write streaming across rapidhash v3's 112-byte chunk boundaries produces
    /// identical hashes to single-shot hashing.
    #[test]
    fn hash_stability_multi_write_chunk_boundaries() {
        let raw: Vec<u8> = (0..256usize).map(|i| b'a' + (i % 26) as u8).collect();
        let expected = rapidhash_v3_seeded(&raw, &DEFAULT_SECRETS);
        assert_eq!(stable_hash(RawBytes(&raw)), expected, "{}", HASH_CHANGED_ERROR);

        let split_plans: &[&[usize]] = &[
            &[0, 112, 112, 32],
            &[1, 111, 1, 111, 32],
            &[50, 62, 112, 32],
            &[113, 143],
            &[3, 4, 9, 32, 64, 144],
        ];
        for plan in split_plans {
            let mut offset = 0;
            let chunks: Vec<&[u8]> = plan
                .iter()
                .map(|&len| {
                    let slice = &raw[offset..offset + len];
                    offset += len;
                    slice
                })
                .collect();
            assert_eq!(offset, raw.len());
            assert_eq!(stable_hash(ChunkedBytes(&chunks)), expected, "{}", HASH_CHANGED_ERROR);
        }

        // Single-byte writes across the entire 256-byte input.
        let byte_chunks: Vec<&[u8]> = raw.chunks(1).collect();
        assert_eq!(stable_hash(ChunkedBytes(&byte_chunks)), expected, "{}", HASH_CHANGED_ERROR);
    }

    /// Ensure hash stability for integers (used directly by bloom filter probing) and verify
    /// fixed-width little-endian encoding across all integer overrides, including `usize`/`isize`
    /// normalization.
    #[test]
    fn hash_stability_integers() {
        const CUSTOM_SEED: u64 = 0x6090973e8c9301cf;
        const INT_CASES: [(u64, u64, u64); 4] = [
            (0x0000000000000000u64, 0xA7FC123FBBEB1754, 0x5F80E7E333EA79B0),
            (0x0000000000000001u64, 0xB2C18B1893EE399C, 0x6B46965085FA5CCF),
            (0x0123456789ABCDEFu64, 0xBAD90DE97A971B05, 0xF4356E6F22CEE43F),
            (0xFFFFFFFFFFFFFFFFu64, 0xA23BAEC1A7450C34, 0xA8D256BABAD57011),
        ];

        let precomputed = StableHashSeed::new(CUSTOM_SEED);
        for (value, expected_default, expected_custom) in INT_CASES {
            assert_eq!(stable_hash(value), expected_default, "{}", HASH_CHANGED_ERROR);
            assert_eq!(
                stable_hash_seeded(value, CUSTOM_SEED),
                expected_custom,
                "{}",
                HASH_CHANGED_ERROR
            );
            assert_eq!(precomputed.hash(value), expected_custom, "{}", HASH_CHANGED_ERROR);
            assert_eq!(precomputed.hash_u64(value), expected_custom, "{}", HASH_CHANGED_ERROR);
        }

        assert_eq!(stable_hash(0xABu8), 0xA9A2FE74732D991D, "{}", HASH_CHANGED_ERROR);
        assert_eq!(stable_hash(0x0123u16), 0xE12DE018E006209E, "{}", HASH_CHANGED_ERROR);
        assert_eq!(stable_hash(0x01234567u32), 0x603F4D043CA92AD6, "{}", HASH_CHANGED_ERROR);
        assert_eq!(
            stable_hash(0x0123456789ABCDEF_FEDCBA9876543210u128),
            0xBA1E0FAF4CA6B7E3,
            "{}",
            HASH_CHANGED_ERROR
        );
        assert_eq!(stable_hash(-42i8), 0x64EEFA20DBDA6566, "{}", HASH_CHANGED_ERROR);
        assert_eq!(stable_hash(-12345i16), 0xAA9542C64476C521, "{}", HASH_CHANGED_ERROR);
        assert_eq!(stable_hash(-0x1234567i32), 0xEFF7BDFED7C302E9, "{}", HASH_CHANGED_ERROR);
        assert_eq!(stable_hash(-1i64), 0xA23BAEC1A7450C34, "{}", HASH_CHANGED_ERROR);
        assert_eq!(stable_hash(i32::MIN as i64), 0x624371AEA927419F, "{}", HASH_CHANGED_ERROR);
        assert_eq!(stable_hash(-1i128), 0x4BA8033F31B1BC3B, "{}", HASH_CHANGED_ERROR);

        for value in [0usize, 1, 0x1234_5678, u32::MAX as usize] {
            assert_eq!(stable_hash(value), stable_hash(value as u64), "{}", HASH_CHANGED_ERROR);
        }
        for value in [0isize, 1, -1, i32::MIN as isize, i32::MAX as isize] {
            assert_eq!(stable_hash(value), stable_hash(value as i64), "{}", HASH_CHANGED_ERROR);
        }
    }
}
