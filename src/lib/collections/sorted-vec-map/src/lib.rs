// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod sorted_vec_map;
pub use sorted_vec_map::SortedVecMap;

pub mod sorted_vec_set;
pub use sorted_vec_set::SortedVecSet;

/// Upper bound in bytes on upfront preallocation from an untrusted `serde` `size_hint()`,
/// mirroring `serde`'s cautious preallocation strategy.
const MAX_PREALLOC_BYTES: usize = 1024 * 1024;

/// Caps an untrusted `serde` `size_hint()` preallocation at `MAX_PREALLOC_BYTES`.
pub(crate) fn cautious_capacity<Element>(hint: Option<usize>) -> usize {
    let element_size = std::mem::size_of::<Element>();
    if element_size == 0 { 0 } else { hint.unwrap_or(0).min(MAX_PREALLOC_BYTES / element_size) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    #[test_case(None => 0; "none")]
    #[test_case(Some(0) => 0; "zero")]
    #[test_case(Some(16) => 16; "small")]
    #[test_case(Some(MAX_PREALLOC_BYTES / std::mem::size_of::<u64>()) => MAX_PREALLOC_BYTES / std::mem::size_of::<u64>(); "at_cap")]
    #[test_case(Some(MAX_PREALLOC_BYTES / std::mem::size_of::<u64>() + 1) => MAX_PREALLOC_BYTES / std::mem::size_of::<u64>(); "above_cap")]
    #[test_case(Some(usize::MAX) => MAX_PREALLOC_BYTES / std::mem::size_of::<u64>(); "usize_max")]
    fn test_cautious_capacity_u64(hint: Option<usize>) -> usize {
        cautious_capacity::<u64>(hint)
    }

    #[test_case(None => 0; "none")]
    #[test_case(Some(0) => 0; "zero")]
    #[test_case(Some(1) => 0; "one")]
    #[test_case(Some(usize::MAX) => 0; "usize_max")]
    fn test_cautious_capacity_zst(hint: Option<usize>) -> usize {
        assert_eq!(cautious_capacity::<((), ())>(hint), 0);
        cautious_capacity::<()>(hint)
    }

    #[test]
    fn test_cautious_capacity_pair_and_large_elements() {
        assert_eq!(
            cautious_capacity::<(u64, u64)>(Some(usize::MAX)),
            MAX_PREALLOC_BYTES / std::mem::size_of::<(u64, u64)>(),
        );
        assert_eq!(cautious_capacity::<[u8; MAX_PREALLOC_BYTES]>(Some(0)), 0);
        assert_eq!(cautious_capacity::<[u8; MAX_PREALLOC_BYTES]>(Some(usize::MAX)), 1);
        assert_eq!(cautious_capacity::<[u8; MAX_PREALLOC_BYTES + 1]>(Some(1)), 0);
        assert_eq!(cautious_capacity::<[u8; MAX_PREALLOC_BYTES + 1]>(Some(usize::MAX)), 0);
    }
}
