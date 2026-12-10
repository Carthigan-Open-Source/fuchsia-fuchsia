/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Architecture-neutral target ABI configuration (`arm64`, `x86_64`,
`riscv64`) isolating target-specific ABI contracts from the core generator
(`role = "proof"`, untrusted).

See `//tools/fidl/fidlgen_curry/README.md`.
-/

namespace FidlgenCurry.Arch

/-- Supported compilation targets for generated VX FIDL crates (stub). -/
inductive TargetAbi where
  | arm64
  | x86_64
  | riscv64
  deriving BEq, DecidableEq, Repr

end FidlgenCurry.Arch
