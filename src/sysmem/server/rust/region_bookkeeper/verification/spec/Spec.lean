-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Assumptions
import Extracted

/-!
# Mathematical Specification of `sysmem_region_bookkeeper_core` (`spec/Spec.lean`)

This security-critical module (`spec/Spec.lean`, classified as High risk in
`RISK.md` and governed by `../REVIEW.md`) defines the byte-set semantics,
structural invariants (sortedness, disjointness, maximal coalescing, and
accounting), and best-fit allocation policy for `RegionBookkeeper`.
-/

namespace SysmemRegionBookkeeper.Spec

open Aeneas.Std
open sysmem_region_bookkeeper_core
open SysmemRegionBookkeeper.Assumptions

/--
**Informal**: Exclusive mathematical end offset (`base + size`) of a region `r`
in unbounded natural numbers.
-/
def RegionEnd (r : Region) : Nat :=
  r.base.val + r.size.val

/--
**Informal**: A region `r` is valid (`RegionValid`) iff it is non-empty
(`size > 0`) and its exclusive end offset `base + size` does not overflow `u64`.
-/
def RegionValid (r : Region) : Prop :=
  0 < r.size.val ∧ RegionEnd r ≤ U64.max

/--
**Informal**: Byte address `addr` belongs to the half-open region
`[r.base, r.base + r.size)`.
-/
def InRegion (r : Region) (addr : Nat) : Prop :=
  r.base.val ≤ addr ∧ addr < RegionEnd r

/--
**Informal**: Two regions `a` and `b` overlap (`RegionsOverlap`) iff both are
non-empty and their half-open intervals share at least one byte address.
-/
def RegionsOverlap (a b : Region) : Prop :=
  0 < a.size.val ∧ 0 < b.size.val ∧
  a.base.val < RegionEnd b ∧ b.base.val < RegionEnd a

/--
**Informal**: Byte address `addr` is covered by at least one region in list `rs`.
-/
def InRegionList (rs : List Region) (addr : Nat) : Prop :=
  ∃ r ∈ rs, InRegion r addr

/--
**Informal**: Sum of `size` fields across a list of regions in unbounded
natural numbers.
-/
def sumSizes : List Region → Nat
  | [] => 0
  | r :: rest => r.size.val + sumSizes rest

/--
**Informal**: A list of regions is strictly sorted and maximally coalesced
(`SortedCoalesced`) iff every region is valid and every adjacent pair has a
strictly positive gap (`r_i.end < r_{i+1}.base`), ensuring pairwise disjointness
and that no two entries touch.
-/
def SortedCoalesced : List Region → Prop
  | [] => True
  | [r] => RegionValid r
  | r₁ :: r₂ :: rest =>
      RegionValid r₁ ∧ RegionEnd r₁ < r₂.base.val ∧ SortedCoalesced (r₂ :: rest)

/--
**Informal**: A list of regions is sorted and pairwise disjoint
(`SortedDisjoint`) iff every region is valid and every adjacent pair satisfies
`r_i.end ≤ r_{i+1}.base` (regions may touch but never overlap).
-/
def SortedDisjoint : List Region → Prop
  | [] => True
  | [r] => RegionValid r
  | r₁ :: r₂ :: rest =>
      RegionValid r₁ ∧ RegionEnd r₁ ≤ r₂.base.val ∧ SortedDisjoint (r₂ :: rest)

/--
**Informal**: Every region in `avail` is disjoint from every region in `alloc`.
-/
def CrossDisjoint (avail alloc : List Region) : Prop :=
  ∀ a ∈ avail, ∀ b ∈ alloc, ¬ RegionsOverlap a b

/--
**Informal**: Full structural invariant of `RegionBookkeeper` (`ValidBookkeeper`):
`available` is sorted and maximally coalesced, `allocated` is sorted and
pairwise disjoint, `available` and `allocated` are mutually disjoint, and
`allocated_bytes` is at least the sum of sizes of all currently allocated
regions (it also includes bytes carved out via `subtract_region`).
-/
def ValidBookkeeper (bk : RegionBookkeeper) : Prop :=
  SortedCoalesced bk.available.val ∧
  SortedDisjoint bk.allocated.val ∧
  CrossDisjoint bk.available.val bk.allocated.val ∧
  sumSizes bk.allocated.val ≤ bk.allocated_bytes.val

/--
**Informal**: An available region `r` can accommodate an allocation of `size`
bytes aligned to `alignment` (`CanFitInRegion`) iff there exists an aligned
start address `alignedBase` with `r.base ≤ alignedBase`,
`alignedBase % alignment = 0`, and `alignedBase + size ≤ r.end`.
-/
def CanFitInRegion (r : Region) (size alignment : Nat) : Prop :=
  ∃ alignedBase : Nat,
    r.base.val ≤ alignedBase ∧
    alignedBase % alignment = 0 ∧
    alignedBase + size ≤ RegionEnd r

/--
**Informal**: Best-fit allocation criterion (`IsBestFit`): `chosen` is an
element of `avail` that can accommodate `(size, alignment)`, and no other
fitting region `other ∈ avail` has a strictly smaller size or an equal size
with a strictly smaller base address.
-/
def IsBestFit (avail : List Region) (size alignment : Nat) (chosen : Region) : Prop :=
  chosen ∈ avail ∧
  CanFitInRegion chosen size alignment ∧
  ∀ other ∈ avail, CanFitInRegion other size alignment →
    chosen.size.val < other.size.val ∨
    (chosen.size.val = other.size.val ∧ chosen.base.val ≤ other.base.val)

end SysmemRegionBookkeeper.Spec
