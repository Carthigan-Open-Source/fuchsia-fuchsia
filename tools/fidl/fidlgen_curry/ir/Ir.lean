/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Pure total (fuel-bounded) parser from `fidlc` JSON IR (`*.fidl.json`)
into `IrLibrary` plus `--protocols` subset filtering (`role = "proof"`,
untrusted).

See `//tools/fidl/fidlgen_curry/README.md`.
-/

namespace FidlgenCurry.Ir

/-- Parsed `fidlc` JSON IR library (placeholder stub). -/
structure IrLibrary where
  name : String
  deriving BEq, DecidableEq, Repr

end FidlgenCurry.Ir
