/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Generated Lean spec and proof emitters (`CleanSpec.lean`,
`CleanProof.lean`, `Arm64.lean`, `Arm64E2E.lean`) connecting compiled Rust
FIDL bindings and `.rodata` coding tables back to `Sdk.Vx.Specs.Fidl` and
`Sdk.Vx.Tcb.Fidl.Schema` (`role = "proof"`, untrusted).

Will be split into `codegen/lean_spec/`, `codegen/clean_proof/`, and
`arch/arm64/` once Curry's lifting and AArch64 proof libraries are upstreamed.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.specs.fidl.ValidatorContract
import sdk.vx.specs.fidl.PersistSpec
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.schema.Lower

namespace FidlgenCurry.Codegen.Proofs

open FidlgenCurry.Arch
open FidlgenCurry.Lower

/-- Planned per-library Lean proof emission configuration (placeholder stub). -/
structure ProofEmitConfig where
  targetAbi : TargetAbi := .arm64
  library : LoweredLibrary
  deriving BEq, DecidableEq, Repr

end FidlgenCurry.Codegen.Proofs
