/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
First-principles FIDL v2 wire layout recomputation, translation validation of
`fidlc`'s precomputed `type_shape_v2` / `field_shape_v2` hints, RFC-0029 SHA-256
method ordinal validation, and soundness theorems connecting `validateIrLayouts`
and `validateIrOrdinals` to `FidlgenCurry.Lower.lowerIrToSchema` and
`Sdk.Vx.Tcb.Fidl.Schema` (`role = "proof"`, untrusted verification tooling).

* Zero `sorry`, zero `bv_decide`, zero `native_decide`, zero `partial`.
* `recomputeInlineLayout`, `recomputeTypeShape`, and `computeStructLayout` derive
  inline size, natural alignment, struct field offsets, inter-field and trailing
  struct padding, nesting depth, handle counts, out-of-line bounds, padding flags,
  and flexible-envelope flags strictly from FIDL v2 wire rules without reading
  `fidlc`'s precomputed `type_shape_v2` / `field_shape_v2`. Out-of-line recursive
  type cycles (`box`, `vector`, `table`, `union`) are supported with `0xffffffff`
  saturation on unbounded `depth` / `maxOutOfLine` / `maxHandles` (matching
  `fidlc`), while unboxed inline struct cycles are rejected.
* `validateIrLayouts` checks declaration-name uniqueness, every struct / table /
  union / enum / bits declaration (including loaded dependency declarations), and
  every protocol method payload against those recomputed first-principles layouts.
* `validateIrOrdinals` / `validateIrOrdinalsWith` verify pairwise per-protocol
  uniqueness, non-zero and `< 2^63` bounds, and exact RFC-0029 SHA-256 ordinal
  agreement on every protocol method.
-/
import tools.fidl.fidlgen_curry.verify.LayoutCheckCore
import tools.fidl.fidlgen_curry.verify.LayoutCheckSoundness
