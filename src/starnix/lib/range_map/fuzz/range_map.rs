// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use arbitrary::Arbitrary;
use fuzz::fuzz;
use range_map::RangeMap;
use std::ops::{Bound, Range, RangeBounds};

/// `RangeMap` uses an 8-byte `Cursor` with 7 level indices (`B = 6`), which supports at least
/// `6^7` (`279,936`) entries. Cap the fuzzed key domain and operation count well within that
/// 7-level cursor capacity while still exercising multi-level B-tree splits, merges, and
/// rebalancing.
const DOMAIN: usize = 256;
const MAX_OPS: usize = 256;

#[derive(Arbitrary, Clone, Copy, Debug)]
enum FuzzBound {
    Unbounded,
    Included(u8),
    Excluded(u8),
}

impl FuzzBound {
    fn to_bound(self) -> Bound<u32> {
        match self {
            FuzzBound::Unbounded => Bound::Unbounded,
            FuzzBound::Included(x) => Bound::Included(u32::from(x)),
            FuzzBound::Excluded(x) => Bound::Excluded(u32::from(x)),
        }
    }
}

#[derive(Arbitrary, Debug)]
enum FuzzOp {
    Insert { start: u8, end: u8, val: u8 },
    Remove { start: u8, end: u8 },
    AppendNonOverlapping { start: u8, end: u8, val: u8 },
    UpdateExact { start: u8, end: u8, val: u8 },
    Get { key: u8 },
    RangeQuery { start: FuzzBound, end: FuzzBound },
    FindAtOrAfter { key: u8 },
    FindGapEnd { gap: u8, upper: u8 },
}

fn verify_against_model(map: &RangeMap<u32, u8>, model: &[Option<u8>; DOMAIN]) {
    let mut reconstructed = [None; DOMAIN];
    let mut prev: Option<(Range<u32>, u8)> = None;

    for (range, &val) in map.iter() {
        assert!(range.start < range.end, "empty or inverted range in map: {range:?}");
        assert!(range.end as usize <= DOMAIN, "range out of domain: {range:?}");
        if let Some((prev_range, prev_val)) = &prev {
            assert!(prev_range.end <= range.start, "overlapping or unsorted ranges");
            if prev_range.end == range.start {
                assert_ne!(*prev_val, val, "adjacent ranges with equal values were not merged");
            }
        }
        for slot in &mut reconstructed[range.start as usize..range.end as usize] {
            *slot = Some(val);
        }
        prev = Some((range.clone(), val));
    }

    assert_eq!(&reconstructed, model, "RangeMap diverged from reference model");
    assert_eq!(map.is_empty(), prev.is_none());
    assert_eq!(map.last_range().cloned(), prev.map(|(r, _)| r));
}

#[fuzz]
fn fuzz_range_map(ops: Vec<FuzzOp>) {
    let mut map = RangeMap::<u32, u8>::default();
    let mut model = [None; DOMAIN];

    for op in ops.into_iter().take(MAX_OPS) {
        match op {
            FuzzOp::Insert { start, end, val } => {
                let s = u32::from(start);
                let e = u32::from(end);
                let _ = map.insert(s..e, val);
                if s < e {
                    for slot in &mut model[s as usize..e as usize] {
                        *slot = Some(val);
                    }
                }
            }
            FuzzOp::Remove { start, end } => {
                let s = u32::from(start);
                let e = u32::from(end);
                let _ = map.remove(s..e);
                if s < e {
                    for slot in &mut model[s as usize..e as usize] {
                        *slot = None;
                    }
                }
            }
            FuzzOp::AppendNonOverlapping { start, end, val } => {
                let s = u32::from(start);
                let e = u32::from(end);
                if map.append_non_overlapping(s..e, val) {
                    assert!(s < e);
                    for slot in &mut model[s as usize..e as usize] {
                        assert!(
                            slot.is_none(),
                            "append_non_overlapping accepted overlapping range"
                        );
                        *slot = Some(val);
                    }
                }
            }
            FuzzOp::UpdateExact { start, end, val } => {
                let s = u32::from(start);
                let e = u32::from(end);
                let updated = map
                    .update_exact(&(s..e), |v| {
                        *v = val;
                        Ok::<(), ()>(())
                    })
                    .expect("infallible update closure");
                if updated {
                    assert!(s < e);
                    for slot in &mut model[s as usize..e as usize] {
                        *slot = Some(val);
                    }
                }
            }
            FuzzOp::Get { key } => {
                let k = u32::from(key);
                let got = map.get(k).map(|(r, &v)| {
                    assert!(r.contains(&k));
                    v
                });
                assert_eq!(got, model[key as usize]);
            }
            FuzzOp::RangeQuery { start, end } => {
                let bounds = (start.to_bound(), end.to_bound());
                let fwd: Vec<(Range<u32>, u8)> =
                    map.range(bounds).map(|(r, &v)| (r.clone(), v)).collect();
                let mut rev: Vec<(Range<u32>, u8)> =
                    map.range(bounds).rev().map(|(r, &v)| (r.clone(), v)).collect();
                rev.reverse();
                assert_eq!(fwd, rev, "forward and reverse range iteration disagreed");

                let expected: Vec<(Range<u32>, u8)> = map
                    .iter()
                    .filter(|(r, _)| (r.start..r.end).any(|k| bounds.contains(&k)))
                    .map(|(r, &v)| (r.clone(), v))
                    .collect();
                assert_eq!(fwd, expected, "range({bounds:?}) returned wrong overlapping ranges");
            }
            FuzzOp::FindAtOrAfter { key } => {
                let k = u32::from(key);
                let got = map.find_at_or_after(k).map(|(r, &v)| (r.clone(), v));
                let expected = map.iter().find(|(r, _)| k <= r.start).map(|(r, &v)| (r.clone(), v));
                assert_eq!(got, expected);
            }
            FuzzOp::FindGapEnd { gap, upper } => {
                let _ = map.find_gap_end(u64::from(gap), &u32::from(upper));
            }
        }
    }

    verify_against_model(&map, &model);
}
