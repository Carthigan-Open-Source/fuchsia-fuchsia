/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
End-to-end symbolic macro smoke test importing all four macro-generated Lean
libraries (`:echo_schema`, `:echo_schema_decoders`, `:echo_curry_coding_table`,
and `:echo_inline_curry_coding_table`) and verifying their generated definitions
and theorems in Lean's kernel.
-/
import tools.fidl.fidlgen_curry.tests.echo_schema_out.Schema
import tools.fidl.fidlgen_curry.tests.echo_schema_decoders_out.Decoders
import tools.fidl.fidlgen_curry.tests.echo_curry_out.CodingTable
import tools.fidl.fidlgen_curry.tests.echo_inline_curry_out.Schema
import tools.fidl.fidlgen_curry.tests.echo_inline_curry_out.CodingTable

namespace FidlgenCurry.Tests.MacroSmoke

theorem echo_macro_proofs_present : True := by
  have _ := @FidlGen.Tests.Echo.Table.table_wellFormed
  have _ : FidlGen.Tests.Echo.Table.codingTable.denotesMethods 2
      (FidlGen.Tests.Echo.protocols.flatMap (·.methods)) = true :=
    FidlGen.Tests.Echo.Table.table_denote
  have _ := @FidlGen.Tests.Echo.Table.codingBlob_eq
  have _ := @FidlGen.Tests.Echo.Table.codingMethodRoots_eq
  have _ := @FidlGen.Tests.Echo.Table.codingTypeRoots_eq
  have _ := @FidlGen.Tests.Echo.Table.codingTypeRoots_denote
  have _ := @FidlGen.Tests.EchoInline.Table.table_wellFormed
  have _ : FidlGen.Tests.EchoInline.Table.codingTable.denotesMethods 2
      (FidlGen.Tests.EchoInline.protocols.flatMap (·.methods)) = true :=
    FidlGen.Tests.EchoInline.Table.table_denote
  have _ := @FidlGen.Tests.EchoInline.Table.codingBlob_eq
  have _ := @FidlGen.Tests.EchoInline.Table.codingMethodRoots_eq
  have _ := @FidlGen.Tests.EchoInline.Table.codingTypeRoots_eq
  have _ := @FidlGen.Tests.EchoInline.Table.codingTypeRoots_denote
  trivial

theorem echo_macro_schemas_and_blobs_match :
    FidlGen.Tests.Echo.protocols.length = 1 /\
    FidlGen.Tests.EchoInline.protocols.length = 1 /\
    FidlGen.Tests.Echo.Table.codingBlob = FidlGen.Tests.EchoInline.Table.codingBlob :=
  ⟨rfl, rfl, rfl⟩

end FidlgenCurry.Tests.MacroSmoke
