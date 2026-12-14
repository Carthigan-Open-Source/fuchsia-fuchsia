/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Compiler lowering `Sdk.Vx.Tcb.Fidl.Schema` descriptors into a
coding-table word stream for `vx_fidl_walk` (`role = "proof"`, untrusted).

See `//tools/fidl/fidlgen_curry/README.md`.
-/
import sdk.vx.tcb.fidl.Schema
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower

namespace FidlgenCurry.Codegen.CodingTable

open FidlgenCurry.Ir

/-- Compiled coding table for a lowered FIDL library (placeholder stub). -/
structure CompiledCodingTable where
  libraryName : String
  deriving DecidableEq, Repr

/-- Placeholder coding-table compiler. -/
def compileLibrarySchema (lib : IrLibrary) : CompiledCodingTable :=
  { libraryName := lib.name }

end FidlgenCurry.Codegen.CodingTable
