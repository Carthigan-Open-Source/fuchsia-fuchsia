-- Copyright 2026 The Fuchsia Authors. All rights reserved.
-- Use of this source code is governed by a BSD-style license that can be
-- found in the LICENSE file.

import Extracted

/-!
# Formal Assumptions for `sysmem_protected_ranges_core` (`spec/Assumptions.lean`)

This security-critical module (`spec/Assumptions.lean`, classified as High risk
in `RISK.md` and governed by `../REVIEW.md`) defines the minimal capacity
assumption required for output `Vec` growth in `compute_unprotected_ranges`
under Aeneas's finite-`Usize` memory model. No external traits or custom axioms
are assumed.
-/

namespace SysmemProtectedRanges.Assumptions

open Aeneas.Std
open sysmem_protected_ranges_core

/--
**Informal**: Capacity headroom precondition (`CanEmitGaps`): the number of
active ranges plus 1 does not exceed `usize::MAX`, ensuring the output vector
of unprotected gaps returned by `compute_unprotected_ranges` (at most
`active_ranges.len() + 1` gaps) never overflows `usize`.
-/
def CanEmitGaps (active_ranges : Slice Range) : Prop :=
  active_ranges.val.length + 1 ≤ Usize.max

end SysmemProtectedRanges.Assumptions
