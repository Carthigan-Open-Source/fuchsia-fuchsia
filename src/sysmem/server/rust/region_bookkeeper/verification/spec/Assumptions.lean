-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Extracted

/-!
# Formal Assumptions for `sysmem_region_bookkeeper_core` (`spec/Assumptions.lean`)

This security-critical module (`spec/Assumptions.lean`, classified as High risk
in `RISK.md` and governed by `../REVIEW.md`) defines the minimal capacity
assumption required for `Vec` growth in Aeneas's finite-`Usize` memory model.
No external traits or custom axioms are assumed.
-/

namespace SysmemRegionBookkeeper.Assumptions

open Aeneas.Std
open sysmem_region_bookkeeper_core

/--
**Informal**: Capacity headroom precondition (`CanGrow`): the bookkeeper's
`available` vector has room for at least 2 additional entries and its
`allocated` vector has room for at least 1 additional entry without exceeding
`usize::MAX` elements (a single split in `subtract_region` or `get_region`
removes 1 region and inserts at most 2 sub-regions, while `get_region` inserts
1 allocated region).
-/
def CanGrow (bk : RegionBookkeeper) : Prop :=
  bk.available.val.length + 2 ≤ Usize.max ∧
  bk.allocated.val.length + 1 ≤ Usize.max

end SysmemRegionBookkeeper.Assumptions
