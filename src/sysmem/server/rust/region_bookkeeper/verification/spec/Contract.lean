-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Assumptions
import Spec
import Proof
import Extracted

/-!
# Top-Level Verified Contract for `sysmem_region_bookkeeper_core` (`spec/Contract.lean`)

This security-critical module (`spec/Contract.lean`, classified as High risk in
`RISK.md` and governed by `../REVIEW.md`) states the top-level theorems for
`//src/sysmem/server/rust/region_bookkeeper/core`, delegates each proof body to
`SysmemRegionBookkeeper.Proof`, and audits the transitive axiom footprint of
every theorem using `#print axioms`.
-/

namespace SysmemRegionBookkeeper.Contract

open Aeneas.Std
open sysmem_region_bookkeeper_core
open SysmemRegionBookkeeper.Assumptions
open SysmemRegionBookkeeper.Spec

/--
**Informal**: `RegionBookkeeper.new` never panics and returns a valid, empty
bookkeeper with zero available regions, zero allocated regions, and
`allocated_bytes = 0`.
-/
theorem new_valid :
    ∃ bk, RegionBookkeeper.new = .ok bk ∧
      ValidBookkeeper bk ∧
      bk.available.val = [] ∧
      bk.allocated.val = [] ∧
      bk.allocated_bytes.val = 0 := by
  exact SysmemRegionBookkeeper.Proof.new_valid

#print axioms new_valid

/--
**Informal**: `Region.intersect a b` never panics or overflows on any inputs
`a` and `b`. If `a` and `b` do not overflow `u64` and share at least one byte,
it returns `some c` with `RegionValid c` covering the exact byte-wise
intersection of `a` and `b`; otherwise it returns `none`.
-/
theorem intersect_spec (a b : Region) :
    ∃ res, Region.intersect a b = .ok res ∧
      match res with
      | none =>
          ¬ (RegionEnd a ≤ U64.max ∧ RegionEnd b ≤ U64.max ∧ RegionsOverlap a b)
      | some c =>
          RegionEnd a ≤ U64.max ∧ RegionEnd b ≤ U64.max ∧ RegionValid c ∧
          ∀ addr, InRegion c addr ↔ (InRegion a addr ∧ InRegion b addr) := by
  exact SysmemRegionBookkeeper.Proof.intersect_spec a b

#print axioms intersect_spec

/--
**Informal**: `RegionBookkeeper.add_region` never panics on any valid
bookkeeper with capacity headroom (`CanGrow bk`) and any input `region`. It
always preserves `ValidBookkeeper`. On `Err`, the bookkeeper is unchanged; on
`Ok`, `region` is valid, `allocated` and `allocated_bytes` are unchanged, and
the available byte set is the exact union of the prior available byte set and
`region`.
-/
theorem add_region_spec
    (bk : RegionBookkeeper) (region : Region)
    (hvalid : ValidBookkeeper bk) (hcap : CanGrow bk) :
    ∃ res bk', RegionBookkeeper.add_region bk region = .ok (res, bk') ∧
      ValidBookkeeper bk' ∧
      match res with
      | .Err _ => bk' = bk
      | .Ok () =>
          RegionValid region ∧
          bk'.allocated.val = bk.allocated.val ∧
          bk'.allocated_bytes = bk.allocated_bytes ∧
          ∀ addr, InRegionList bk'.available.val addr ↔
            (InRegionList bk.available.val addr ∨ InRegion region addr) := by
  exact SysmemRegionBookkeeper.Proof.add_region_spec bk region hvalid hcap

#print axioms add_region_spec

/--
**Informal**: `RegionBookkeeper.subtract_region` never panics on any valid
bookkeeper with capacity headroom (`CanGrow bk`) and any input `region`. It
always preserves `ValidBookkeeper`. On `Err`, the bookkeeper is unchanged; on
`Ok`, `region` is valid and was previously wholly covered by `available`,
`allocated` is unchanged, `allocated_bytes` increases by `region.size`, and the
available byte set is the exact set difference of the prior available byte set
minus `region`.
-/
theorem subtract_region_spec
    (bk : RegionBookkeeper) (region : Region)
    (hvalid : ValidBookkeeper bk) (hcap : CanGrow bk) :
    ∃ res bk', RegionBookkeeper.subtract_region bk region = .ok (res, bk') ∧
      ValidBookkeeper bk' ∧
      match res with
      | .Err _ => bk' = bk
      | .Ok () =>
          RegionValid region ∧
          (∀ addr, InRegion region addr → InRegionList bk.available.val addr) ∧
          bk'.allocated.val = bk.allocated.val ∧
          bk'.allocated_bytes.val = bk.allocated_bytes.val + region.size.val ∧
          ∀ addr, InRegionList bk'.available.val addr ↔
            (InRegionList bk.available.val addr ∧ ¬ InRegion region addr) := by
  exact SysmemRegionBookkeeper.Proof.subtract_region_spec bk region hvalid hcap

#print axioms subtract_region_spec

/--
**Informal**: `RegionBookkeeper.get_region` never panics on any valid
bookkeeper with capacity headroom (`CanGrow bk`) and any `(size, alignment)`. It
always preserves `ValidBookkeeper`. On `Err`, the bookkeeper is unchanged; on
`Ok r`, `r` is valid with `r.size = size`, `alignment > 0` divides `r.base`,
`r` is in `bk'.allocated`, `allocated_bytes` increases by `size`, `r`'s bytes
are moved from `available` to `allocated`, and `r` was carved from a best-fit
available region (smallest size, tie-breaking by lowest base).
-/
theorem get_region_spec
    (bk : RegionBookkeeper) (size alignment : U64)
    (hvalid : ValidBookkeeper bk) (hcap : CanGrow bk) :
    ∃ res bk', RegionBookkeeper.get_region bk size alignment = .ok (res, bk') ∧
      ValidBookkeeper bk' ∧
      match res with
      | .Err _ => bk' = bk
      | .Ok r =>
          RegionValid r ∧
          r.size = size ∧
          0 < alignment.val ∧
          r.base.val % alignment.val = 0 ∧
          r ∈ bk'.allocated.val ∧
          bk'.allocated_bytes.val = bk.allocated_bytes.val + size.val ∧
          (∀ addr, InRegionList bk'.available.val addr ↔
            (InRegionList bk.available.val addr ∧ ¬ InRegion r addr)) ∧
          (∀ addr, InRegionList bk'.allocated.val addr ↔
            (InRegionList bk.allocated.val addr ∨ InRegion r addr)) ∧
          ∃ orig, IsBestFit bk.available.val size.val alignment.val orig ∧
            ∀ addr, InRegion r addr → InRegion orig addr := by
  exact SysmemRegionBookkeeper.Proof.get_region_spec bk size alignment hvalid hcap

#print axioms get_region_spec

/--
**Informal**: `RegionBookkeeper.return_region` never panics on any valid
bookkeeper with capacity headroom (`CanGrow bk`) and any input `region`. It
always preserves `ValidBookkeeper`. On `Err`, the bookkeeper is unchanged and
`region` was not in `allocated` (so returning any currently allocated region
always succeeds with `Ok ()`); on `Ok`, `region` was previously in `allocated`
and is removed from `allocated`, `allocated_bytes` decreases by `region.size`,
and `region`'s bytes move from `allocated` back to `available`.
-/
theorem return_region_spec
    (bk : RegionBookkeeper) (region : Region)
    (hvalid : ValidBookkeeper bk) (hcap : CanGrow bk) :
    ∃ res bk', RegionBookkeeper.return_region bk region = .ok (res, bk') ∧
      ValidBookkeeper bk' ∧
      match res with
      | .Err _ => bk' = bk ∧ region ∉ bk.allocated.val
      | .Ok () =>
          region ∈ bk.allocated.val ∧
          region ∉ bk'.allocated.val ∧
          bk'.allocated_bytes.val + region.size.val = bk.allocated_bytes.val ∧
          (∀ addr, InRegionList bk'.available.val addr ↔
            (InRegionList bk.available.val addr ∨ InRegion region addr)) ∧
          (∀ addr, InRegionList bk'.allocated.val addr ↔
            (InRegionList bk.allocated.val addr ∧ ¬ InRegion region addr)) := by
  exact SysmemRegionBookkeeper.Proof.return_region_spec bk region hvalid hcap

#print axioms return_region_spec

end SysmemRegionBookkeeper.Contract
