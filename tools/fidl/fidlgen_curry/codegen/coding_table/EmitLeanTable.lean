/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import tools.fidl.fidlgen_curry.arch.Target
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.coding_table.EmitLeanTableHelpers
import tools.fidl.fidlgen_curry.codegen.lean.Ast
import tools.fidl.fidlgen_curry.codegen.lean.Print
import tools.fidl.fidlgen_curry.codegen.rust.Names

/-!
# Lean 4 Coding-Table & Denotation-Theorem Emitter (`EmitLeanTable`)

Emits a clean, architecture-neutral Lean 4 module from a `CompiledCodingTable` using
`FidlgenCurry.Codegen.Lean.{Ast, Print}`:

* `def codingTable : CodingTable` -- exact Lean twin of the Rust `CODING_TABLE` word stream.
* Optional `def codingBlob : CodingBlob` + `theorem codingBlob_eq : codingTable.encodeBlob = codingBlob`.
* Optional inline `def expectedMethods : List FidlMethod` (when not referencing an external schema module).
* `theorem table_wellFormed : codingTable.WellFormed`.
* `theorem table_denote : codingTable.denotesMethods <fuel> <expected> = true`.

For small tables (`nodes ≤ 48`, `methods ≤ 48`, `blob ≤ 128`), emits compact single-line
`by decide` proofs directly. For large tables (e.g. full `fuchsia.io`), splits large list
definitions into balanced `++` trees of `private` chunks and discharges `table_wellFormed`,
`table_denote`, and `codingBlob_eq` via chunked pure-kernel proofs (including DP fixed-point
short-circuiting for `runSummaryDP`) so every generated module elaborates fast under Lean 4's
default `maxRecDepth` using pure-kernel reduction only and preserves the exact public
`exportedSymbols`.
-/

namespace FidlgenCurry.Codegen.CodingTable

open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Specs.Fidl
open FidlgenCurry.Arch
open FidlgenCurry.Codegen.Lean
open FidlgenCurry.Codegen.Lean.Print

/-! ### Configuration -/

/-- Emission options for `EmitLeanTable`. -/
structure EmitLeanTableConfig where
  /-- Lean namespace wrapping all generated declarations (e.g. `"FidlGen.Echo.Table"`). -/
  namespaceName : String
  /-- Optional Lean module import supplying `expectedMethodsExpr` (e.g. schema module). -/
  schemaImport : Option String := none
  /-- Optional Lean expression for the expected `List FidlMethod` passed to `denotesMethods`.
      When `none`, emits an inline `def expectedMethods : List FidlMethod` so the generated
      file is completely self-contained. -/
  expectedMethodsExpr : Option String := none
  /-- Optional Lean expression for the expected `List (String × FidlType)` passed to
      `denotesTypeRoots` (e.g. `_root_.<SchemaNS>.types`), proving each `<TYPE>_CODING_ROOT_IDX`
      node denotes the `Schema.lean` type of the same name. -/
  expectedTypesExpr : Option String := none
  /-- Whether to also emit `def codingBlob : CodingBlob` and `theorem codingBlob_eq`. -/
  emitBlobWitness : Bool := true
  /-- Target pretty-printer line width in columns. -/
  lineWidth : Nat := 100
  deriving BEq, Repr

/-! ### Lean AST Builders for `CodingTable`, `FidlType`, and DP Witnesses -/

/-- Render a `FidlPrimType` as a dot-notation Lean constructor identifier. -/
def primTypeToLeanTerm : FidlPrimType → LeanTerm
  | .bool => .ident ".bool"
  | .int8 => .ident ".int8"
  | .uint8 => .ident ".uint8"
  | .int16 => .ident ".int16"
  | .uint16 => .ident ".uint16"
  | .int32 => .ident ".int32"
  | .uint32 => .ident ".uint32"
  | .int64 => .ident ".int64"
  | .uint64 => .ident ".uint64"
  | .float32 => .ident ".float32"
  | .float64 => .ident ".float64"

private def optNatToLeanTerm : Option Nat → LeanTerm
  | none => .ident "none"
  | some n => .app (.ident "some") [.nat n]

private def enumValToLeanTerm (n : Nat) : LeanTerm :=
  if n > 0xffff then .hex n else .nat n

private def handleSpecToLeanTerm (spec : FidlHandleSpec) : LeanTerm :=
  .structLit [
    ("objType", .ident s!"{spec.objType.toNat}#32"),
    ("rights", .bv 32 spec.rights.toNat),
    ("nullable", .bool spec.nullable)
  ]

private def codingFieldToLeanTerm (f : CodingFieldEntry) : LeanTerm :=
  .structLit [("offset", .nat f.offset), ("typeIdx", .nat f.typeIdx)]

private def codingOrdinalToLeanTerm (e : CodingOrdinalEntry) : LeanTerm :=
  .structLit [("ordinal", .nat e.ordinal), ("typeIdx", .nat e.typeIdx)]

/-- Convert a `CodingNode` into its canonical Lean 4 `LeanTerm` representation. -/
def codingNodeToLeanTerm : CodingNode → LeanTerm
  | .prim p => .app (.ident ".prim") [primTypeToLeanTerm p]
  | .string maxLen nullable =>
    .app (.ident ".string") [optNatToLeanTerm maxLen, .bool nullable]
  | .vector elemIdx maxLen nullable =>
    .app (.ident ".vector") [.nat elemIdx, optNatToLeanTerm maxLen, .bool nullable]
  | .array elemIdx count =>
    .app (.ident ".array") [.nat elemIdx, .nat count]
  | .struct inlineSize fields isResource =>
    .app (.ident ".struct") [
      .nat inlineSize,
      .list (fields.map codingFieldToLeanTerm),
      .bool isResource
    ]
  | .table fields isResource =>
    let fTerms := fields.map codingOrdinalToLeanTerm
    if isResource then .app (.ident ".table") [.list fTerms, .bool true]
    else .app (.ident ".table") [.list fTerms]
  | .union variants flexible nullable isResource =>
    let vTerms := variants.map codingOrdinalToLeanTerm
    if isResource then
      .app (.ident ".union") [.list vTerms, .bool flexible, .bool nullable, .bool true]
    else
      .app (.ident ".union") [.list vTerms, .bool flexible, .bool nullable]
  | .handle spec =>
    .app (.ident ".handle") [handleSpecToLeanTerm spec]
  | .strictEnum p members =>
    .app (.ident ".strictEnum") [primTypeToLeanTerm p, .list (members.map enumValToLeanTerm)]
  | .strictBits p mask =>
    .app (.ident ".strictBits") [primTypeToLeanTerm p, .hex mask]
  | .box innerIdx =>
    .app (.ident ".box") [.nat innerIdx]
  | .ref targetIdx name inlineSize =>
    .app (.ident ".ref") [.nat targetIdx, .str name, .nat inlineSize]

/-- Convert a `CodingMethodEntry` into its canonical Lean 4 `LeanTerm`. -/
def codingMethodToLeanTerm (m : CodingMethodEntry) : LeanTerm :=
  .structLit [
    ("ordinal", .bv 64 m.ordinal.toNat),
    ("strict", .bool m.strict),
    ("hasRequest", .bool m.hasRequest),
    ("hasResponse", .bool m.hasResponse),
    ("requestIdx", optNatToLeanTerm m.requestIdx),
    ("responseIdx", optNatToLeanTerm m.responseIdx)
  ]

/-- Convert a complete `CodingTable` into its canonical Lean 4 `LeanTerm`. -/
def codingTableToLeanTerm (tbl : CodingTable) : LeanTerm :=
  .structLit [
    ("nodes", .list (tbl.nodes.map codingNodeToLeanTerm)),
    ("methods", .list (tbl.methods.map codingMethodToLeanTerm))
  ]

/-- Convert a trusted `FidlType` into its canonical Lean 4 `LeanTerm` by structural recursion. -/
def fidlTypeToLeanTerm : FidlType → LeanTerm
  | .prim p => .app (.ident ".prim") [primTypeToLeanTerm p]
  | .string maxLen nullable =>
    .app (.ident ".string") [optNatToLeanTerm maxLen, .bool nullable]
  | .vector elem maxLen nullable =>
    .app (.ident ".vector") [
      fidlTypeToLeanTerm elem,
      optNatToLeanTerm maxLen,
      .bool nullable
    ]
  | .array elem count =>
    .app (.ident ".array") [fidlTypeToLeanTerm elem, .nat count]
  | .struct inlineSize fields isResource =>
    .app (.ident ".struct") [
      .nat inlineSize,
      .list (goFields fields),
      .bool isResource
    ]
  | .table fields isResource =>
    .app (.ident ".table") [.list (goTableFields fields), .bool isResource]
  | .union variants flexible nullable isResource =>
    .app (.ident ".union") [
      .list (goVariants variants),
      .bool flexible,
      .bool nullable,
      .bool isResource
    ]
  | .handle spec =>
    .app (.ident ".handle") [handleSpecToLeanTerm spec]
  | .strictEnum p members =>
    .app (.ident ".strictEnum") [primTypeToLeanTerm p, .list (members.map enumValToLeanTerm)]
  | .strictBits p mask =>
    .app (.ident ".strictBits") [primTypeToLeanTerm p, .hex mask]
  | .box inner =>
    .app (.ident ".box") [fidlTypeToLeanTerm inner]
  | .ref name inlineSize align =>
    .app (.ident ".ref") [.str name, .nat inlineSize, .nat align]
where
  fieldTerm : FidlField → LeanTerm
    | ⟨name, ty, offset⟩ =>
      .structLit [("name", .str name), ("ty", fidlTypeToLeanTerm ty), ("offset", .nat offset)]
  goFields : List FidlField → List LeanTerm
    | [] => []
    | f :: rest => fieldTerm f :: goFields rest
  tableFieldTerm : FidlTableField → LeanTerm
    | ⟨ordinal, name, ty⟩ =>
      .structLit [("ordinal", .nat ordinal), ("name", .str name), ("ty", fidlTypeToLeanTerm ty)]
  goTableFields : List FidlTableField → List LeanTerm
    | [] => []
    | f :: rest => tableFieldTerm f :: goTableFields rest
  variantTerm : FidlUnionVariant → LeanTerm
    | ⟨ordinal, name, ty⟩ =>
      .structLit [
        ("ordinal", .ident s!"{ordinal.toNat}#64"),
        ("name", .str name),
        ("ty", fidlTypeToLeanTerm ty)
      ]
  goVariants : List FidlUnionVariant → List LeanTerm
    | [] => []
    | v :: rest => variantTerm v :: goVariants rest
termination_by structural ty => ty

private def optFidlTypeToLeanTerm : Option FidlType → LeanTerm
  | none => .ident "none"
  | some ty => .app (.ident "some") [fidlTypeToLeanTerm ty]

private def fidlTypeEnvToLeanTerm (env : FidlTypeEnv) : LeanTerm :=
  .list (env.map (fun (name, ty) => .tuple [.str name, fidlTypeToLeanTerm ty]))

/-- Convert a `FidlMethodKind` into its canonical Lean 4 `LeanTerm`. -/
def fidlMethodKindToLeanTerm : FidlMethodKind → LeanTerm
  | .oneWay req =>
    .app (.ident ".oneWay") [optFidlTypeToLeanTerm req]
  | .twoWay req resp =>
    .app (.ident ".twoWay") [optFidlTypeToLeanTerm req, optFidlTypeToLeanTerm resp]
  | .event resp =>
    .app (.ident ".event") [optFidlTypeToLeanTerm resp]

/-- Convert a `FidlMethod` into its canonical Lean 4 `LeanTerm`. -/
def fidlMethodToLeanTerm (m : FidlMethod) : LeanTerm :=
  .structLit [
    ("name", .str m.name),
    ("ordinal", .bv 64 m.ordinal.toNat),
    ("strict", .bool m.strict),
    ("kind", fidlMethodKindToLeanTerm m.kind)
  ]

private def codingBlobToLeanTerm (blob : CodingBlob) : LeanTerm :=
  .list (blob.map (fun w => .bv 32 w.toNat))

private def optCodingWordToLeanTerm : Option CodingWord → LeanTerm
  | none => .ident "none"
  | some w => .app (.ident "some") [.bv 32 w.toNat]

private def codingMethodRootSummaryToLeanTerm (s : CodingMethodRootSummary) : LeanTerm :=
  .structLit [
    ("ordinal", .bv 64 s.ordinal.toNat),
    ("twoWay", .bool s.twoWay),
    ("flexible", .bool s.flexible),
    ("hasRequest", .bool s.hasRequest),
    ("hasResponse", .bool s.hasResponse),
    ("requestRoot", optCodingWordToLeanTerm s.requestRoot),
    ("responseRoot", optCodingWordToLeanTerm s.responseRoot)
  ]

private def codingMethodRootSummariesToLeanTerm (ss : List CodingMethodRootSummary) : LeanTerm :=
  .list (ss.map codingMethodRootSummaryToLeanTerm)

private def methodRootSummariesHelperDecls : List LeanDecl :=
  [ LeanDecl.mkTheorem "methodRootSummariesWith_append"
      (.raw "∀ (tbl : CodingTable) (offs : List Nat) (ms1 ms2 : List CodingMethodEntry) (rs1 rs2 : List CodingMethodRootSummary), tbl.methodRootSummariesWith offs ms1 = rs1 → tbl.methodRootSummariesWith offs ms2 = rs2 → tbl.methodRootSummariesWith offs (ms1 ++ ms2) = rs1 ++ rs2")
      (.byTactic [
        "intro tbl offs ms1 ms2 rs1 rs2 h1 h2",
        "unfold CodingTable.methodRootSummariesWith at h1 h2 ⊢",
        "rw [List.map_append, h1, h2]"
      ])
      (isPrivate := true) ]

private def buildMethodRootsTreeProof (offsTerm : LeanTerm) (thmPfx : String) :
    ChunkTree (SliceChunk CodingMethodEntry × SliceChunk CodingMethodRootSummary) →
    (LeanTerm × LeanTerm × LeanTerm)
  | .leaf (mc, rc) =>
    (.ident mc.name, .ident rc.name, .ident s!"{thmPfx}_{mc.chunkIdx}")
  | .node l r =>
    let (lm, lr, lPf) := buildMethodRootsTreeProof offsTerm thmPfx l
    let (rm, rr, rPf) := buildMethodRootsTreeProof offsTerm thmPfx r
    (.binOp "++" lm rm, .binOp "++" lr rr,
     .app (.ident "methodRootSummariesWith_append")
       [.ident "codingTable", offsTerm, lm, rm, lr, rr, lPf, rPf])

private def emitMethodRootsDecls (tbl : CodingTable) (haveNodeWordOffsetsEq : Bool)
    (methodTreeOpt : Option (ChunkTree (SliceChunk CodingMethodEntry))) : List LeanDecl :=
  let summaries := tbl.methodRootSummaries
  let offsTerm : LeanTerm :=
    if haveNodeWordOffsetsEq then .ident "nodeWordOffsetsVal"
    else .proj (.ident "codingTable") "nodeWordOffsets"
  let fallbackDecls : List LeanDecl :=
    let thmProof : LeanTerm :=
      if haveNodeWordOffsetsEq then
        .byTactic ["unfold CodingTable.methodRootSummaries", "rw [nodeWordOffsets_eq]", "decide"]
      else
        LeanTerm.byDecide
    [ LeanDecl.mkDef "codingMethodRoots" (codingMethodRootSummariesToLeanTerm summaries)
        (doc := ["Per-method `(ordinal, twoWay, flexible, requestRoot, responseRoot)` word offsets matching Rust constants."])
        (ty := some (.app (.ident "List") [.ident "CodingMethodRootSummary"])),
      LeanDecl.mkTheorem "codingMethodRoots_eq"
        (LeanTerm.eq (.proj (.ident "codingTable") "methodRootSummaries") (.ident "codingMethodRoots"))
        thmProof
        (doc := ["`codingTable.methodRootSummaries` matches the emitted Rust method ordinals and root word offsets."]) ]
  match methodTreeOpt with
  | none => fallbackDecls
  | some mt =>
    let rootChunks := makeSliceChunks "codingMethodRoots_chunk" methodChunkSize summaries
    match buildChunkTree rootChunks with
    | none => fallbackDecls
    | some rt =>
      match chunkTreeZip mt rt with
      | none => fallbackDecls
      | some zipped =>
        let chunkDefs := emitSliceChunkDefs
          (.app (.ident "List") [.ident "CodingMethodRootSummary"])
          codingMethodRootSummariesToLeanTerm rootChunks
        let rootsDef := LeanDecl.mkDef "codingMethodRoots" (chunkTreeAppendTerm (·.name) rt)
          (doc := ["Per-method `(ordinal, twoWay, flexible, requestRoot, responseRoot)` word offsets matching Rust constants."])
          (ty := some (.app (.ident "List") [.ident "CodingMethodRootSummary"]))
        let leafThms := (chunkTreeToList zipped).map (fun (mc, rc) =>
          LeanDecl.mkTheorem s!"codingMethodRoots_chunk_eq_{mc.chunkIdx}"
            (LeanTerm.eq
              (.app (.proj (.ident "codingTable") "methodRootSummariesWith")
                [offsTerm, .ident mc.name])
              (.ident rc.name))
            LeanTerm.byDecide (isPrivate := true))
        let (_, _, rootPf) := buildMethodRootsTreeProof offsTerm "codingMethodRoots_chunk_eq" zipped
        let rwStep : List String :=
          if haveNodeWordOffsetsEq then ["rw [nodeWordOffsets_eq]"] else []
        let eqThm := LeanDecl.mkTheorem "codingMethodRoots_eq"
          (LeanTerm.eq (.proj (.ident "codingTable") "methodRootSummaries") (.ident "codingMethodRoots"))
          (.byTactic (["unfold CodingTable.methodRootSummaries"] ++ rwStep ++ renderExactTactic rootPf))
          (doc := ["`codingTable.methodRootSummaries` matches the emitted Rust method ordinals and root word offsets."])
        methodRootSummariesHelperDecls ++ chunkDefs ++ [rootsDef] ++ leafThms ++ [eqThm]

private def typeRootConstNameLean (declName : String) : String :=
  s!"{FidlgenCurry.Codegen.Rust.Names.toScreamingSnakeCase (FidlgenCurry.Codegen.Rust.Names.shortName declName)}_CODING_ROOT_IDX"

private def dedupCompiledTypesForLean (seen : List String) :
    List CompiledType → List (String × CompiledType)
  | [] => []
  | ct :: rest =>
    let cname := typeRootConstNameLean ct.typeName
    if seen.contains cname then dedupCompiledTypesForLean seen rest
    else (cname, ct) :: dedupCompiledTypesForLean (cname :: seen) rest

private def codingTypeRootEntryToLeanTerm (e : CodingTypeRootEntry) : LeanTerm :=
  .structLit [
    ("constName", .str e.constName),
    ("typeName", .str e.typeName),
    ("nodeIdx", .nat e.nodeIdx)
  ]

private def codingTypeRootEntriesToLeanTerm (es : List CodingTypeRootEntry) : LeanTerm :=
  .list (es.map codingTypeRootEntryToLeanTerm)

private def codingTypeRootSummaryToLeanTerm (s : CodingTypeRootSummary) : LeanTerm :=
  .structLit [("constName", .str s.constName), ("rootIdx", .bv 32 s.rootIdx.toNat)]

private def codingTypeRootSummariesToLeanTerm (ss : List CodingTypeRootSummary) : LeanTerm :=
  .list (ss.map codingTypeRootSummaryToLeanTerm)

private def typeRootSummariesHelperDecls : List LeanDecl :=
  [ LeanDecl.mkTheorem "typeRootSummariesWith_append"
      (.raw "∀ (tbl : CodingTable) (offs : List Nat) (ts1 ts2 : List CodingTypeRootEntry) (rs1 rs2 : List CodingTypeRootSummary), tbl.typeRootSummariesWith offs ts1 = some rs1 → tbl.typeRootSummariesWith offs ts2 = some rs2 → tbl.typeRootSummariesWith offs (ts1 ++ ts2) = some (rs1 ++ rs2)")
      (.byTactic [
        "intro tbl offs ts1 ts2 rs1 rs2 h1 h2",
        "induction ts1 generalizing rs1 with",
        "| nil => simp [CodingTable.typeRootSummariesWith] at h1 ⊢; subst h1; exact h2",
        "| cons t rest ih =>",
        "  simp only [List.cons_append, CodingTable.typeRootSummariesWith] at h1 ⊢",
        "  cases hw : tbl.resolveWordOffset offs t.nodeIdx with",
        "  | none => simp [hw] at h1",
        "  | some w =>",
        "    cases hr : tbl.typeRootSummariesWith offs rest with",
        "    | none => simp [hw, hr] at h1",
        "    | some rs =>",
        "      simp [hw, hr] at h1; subst h1; rw [ih rs hr]; rfl"
      ])
      (isPrivate := true) ]

private def buildTypeRootsTreeProof (offsTerm : LeanTerm) (thmPfx : String) :
    ChunkTree (SliceChunk CodingTypeRootEntry × SliceChunk CodingTypeRootSummary) →
    (LeanTerm × LeanTerm × LeanTerm)
  | .leaf (ec, sc) =>
    (.ident ec.name, .ident sc.name, .ident s!"{thmPfx}_{ec.chunkIdx}")
  | .node l r =>
    let (le, ls, lPf) := buildTypeRootsTreeProof offsTerm thmPfx l
    let (re, rs, rPf) := buildTypeRootsTreeProof offsTerm thmPfx r
    (.binOp "++" le re, .binOp "++" ls rs,
     .app (.ident "typeRootSummariesWith_append")
       [.ident "codingTable", offsTerm, le, re, ls, rs, lPf, rPf])

private def consumeTypeRootsHelperDecls : List LeanDecl :=
  [ LeanDecl.mkTheorem "consumeTypeRoots_append"
      (.raw "∀ (tbl : CodingTable) (fuel : Nat) (es1 es2 : List CodingTypeRootEntry) (ts0 ts1 ts2 : List (String × FidlType)), tbl.consumeTypeRoots fuel es1 ts0 = some ts1 → tbl.consumeTypeRoots fuel es2 ts1 = some ts2 → tbl.consumeTypeRoots fuel (es1 ++ es2) ts0 = some ts2")
      (.byTactic [
        "intro tbl fuel es1 es2 ts0 ts1 ts2 h1 h2",
        "induction ts0 generalizing es1 with",
        "| nil =>",
        "  cases es1 with",
        "  | nil => simp only [CodingTable.consumeTypeRoots, Option.some.injEq] at h1; subst h1; exact h2",
        "  | cons _ _ => simp [CodingTable.consumeTypeRoots] at h1",
        "| cons p ts0 ih =>",
        "  cases p with",
        "  | mk tn ty =>",
        "    cases es1 with",
        "    | nil => simp only [CodingTable.consumeTypeRoots, Option.some.injEq] at h1; subst h1; exact h2",
        "    | cons e es1 =>",
        "      simp only [List.cons_append, CodingTable.consumeTypeRoots] at h1 ⊢",
        "      by_cases heq : (tn == e.typeName) = true",
        "      · simp only [heq, ↓reduceIte] at h1 ⊢",
        "        by_cases hok : tbl.denotesTypeRootEntry fuel e ty = true",
        "        · simp only [hok, ↓reduceIte] at h1 ⊢; exact ih es1 h1",
        "        · simp [hok] at h1",
        "      · simp only [heq, Bool.false_eq_true, ↓reduceIte] at h1 ⊢",
        "        exact ih (e :: es1) h1"
      ])
      (isPrivate := true) ]

/-- Advance `pos` past every `e.typeName` in `es` inside `schemaTypeNames` (in order). -/
private def advanceSchemaTypePos (schemaNames : List String) :
    Nat → List CodingTypeRootEntry → Option Nat
  | pos, [] => some pos
  | pos, e :: es =>
    let rec findNext (idx : Nat) : List String → Option Nat
      | [] => none
      | tn :: rest => if tn == e.typeName then some (idx + 1) else findNext (idx + 1) rest
    match findNext pos (schemaNames.drop pos) with
    | some nextPos => advanceSchemaTypePos schemaNames nextPos es
    | none => none

/-- Compute exact `[startPos, endPos)` spans in `schemaNames` for every chunk in `chunks`. -/
private def computeTypeRootSpans (schemaNames : List String) :
    Nat → List (SliceChunk CodingTypeRootEntry) →
    Option (List (SliceChunk CodingTypeRootEntry × Nat × Nat))
  | _, [] => some []
  | pos, c :: cs =>
    match advanceSchemaTypePos schemaNames pos c.elems with
    | none => none
    | some endPos =>
      (computeTypeRootSpans schemaNames endPos cs).map ((c, pos, endPos) :: ·)

private def buildTypeRootsDenoteTreeProof (fuel : Nat) (thmPfx : String) :
    ChunkTree (SliceChunk CodingTypeRootEntry × Nat × Nat) →
    (LeanTerm × Nat × Nat × LeanTerm)
  | .leaf (ec, startPos, endPos) =>
    (.ident ec.name, startPos, endPos, .ident s!"{thmPfx}_{ec.chunkIdx}")
  | .node l r =>
    let (le, lStart, lEnd, lPf) := buildTypeRootsDenoteTreeProof fuel thmPfx l
    let (re, _, rEnd, rPf) := buildTypeRootsDenoteTreeProof fuel thmPfx r
    (.binOp "++" le re, lStart, rEnd,
     .app (.ident "consumeTypeRoots_append")
       [ .ident "codingTable", .nat fuel, le, re,
         .app (.proj (.ident "expectedTypesTarget") "drop") [.nat lStart],
         .app (.proj (.ident "expectedTypesTarget") "drop") [.nat lEnd],
         .app (.proj (.ident "expectedTypesTarget") "drop") [.nat rEnd],
         lPf, rPf ])

private def emitTypeRootsDenoteDecls (typeDenoteFuel : Nat)
    (schemaTypeNames : List String)
    (entries : List CodingTypeRootEntry)
    (entryChunksOpt : Option (List (SliceChunk CodingTypeRootEntry)))
    (expectedTypesExpr : Option String) : List LeanDecl :=
  match expectedTypesExpr with
  | none => []
  | some expr =>
    let extTypesTerm : LeanTerm :=
      if expr.contains ' ' then .raw expr else .ident expr
    let fallbackThm : LeanDecl :=
      LeanDecl.mkTheorem "codingTypeRoots_denote"
        (LeanTerm.eq
          (.app (.proj (.ident "codingTable") "denotesTypeRoots")
            [.nat typeDenoteFuel, .ident "codingTypeRootEntries", extTypesTerm])
          (.bool true))
        LeanTerm.byDecide
        (doc := ["Each `<TYPE>_CODING_ROOT_IDX` node denotes its named type in the trusted FIDL schema."])
    match entryChunksOpt with
    | none => [fallbackThm]
    | some entryChunks =>
      if entries.isEmpty || schemaTypeNames.isEmpty then
        [fallbackThm]
      else
        match computeTypeRootSpans schemaTypeNames 0 entryChunks with
        | none => [fallbackThm]
        | some spanned =>
          match buildChunkTree spanned with
          | none => [fallbackThm]
          | some spanTree =>
            let targetDef := LeanDecl.mkDef "expectedTypesTarget" extTypesTerm
              (isPrivate := true)
              (ty := some (.app (.ident "List") [.raw "(String × FidlType)"]))
            let leafThms := spanned.map (fun (ec, sPos, ePos) =>
              LeanDecl.mkTheorem s!"codingTypeRoots_denote_chunk_{ec.chunkIdx}"
                (LeanTerm.eq
                  (.app (.proj (.ident "codingTable") "consumeTypeRoots")
                    [ .nat typeDenoteFuel, .ident ec.name,
                      .app (.proj (.ident "expectedTypesTarget") "drop") [.nat sPos] ])
                  (.app (.ident "some")
                    [.app (.proj (.ident "expectedTypesTarget") "drop") [.nat ePos]]))
                (.ident "rfl") (isPrivate := true))
            let (_, _, finalEnd, rootPf) :=
              buildTypeRootsDenoteTreeProof typeDenoteFuel "codingTypeRoots_denote_chunk" spanTree
            let rootThm := LeanDecl.mkTheorem "codingTypeRoots_denote"
              (LeanTerm.eq
                (.app (.proj (.ident "codingTable") "denotesTypeRoots")
                  [.nat typeDenoteFuel, .ident "codingTypeRootEntries", extTypesTerm])
                (.bool true))
              (.byTactic ([
                "unfold CodingTable.denotesTypeRoots",
                s!"have h : codingTable.consumeTypeRoots {typeDenoteFuel} codingTypeRootEntries (expectedTypesTarget.drop 0) = some (expectedTypesTarget.drop {finalEnd}) := by"
              ] ++ (renderExactTactic rootPf).map ("  " ++ ·) ++ [
                s!"change (codingTable.consumeTypeRoots {typeDenoteFuel} codingTypeRootEntries (expectedTypesTarget.drop 0)).isSome = true",
                "rw [h]",
                "rfl"
              ]))
              (doc := ["Each `<TYPE>_CODING_ROOT_IDX` node denotes its named type in the trusted FIDL schema."])
            consumeTypeRootsHelperDecls ++ [targetDef] ++ leafThms ++ [rootThm]

private def typeRootChunkThreshold : Nat := 16
private def typeRootChunkSize : Nat := 8

private def emitTypeRootsDecls (compiledTypes : List CompiledType)
    (typeDenoteFuel : Nat) (schemaTypeNames : List String)
    (haveNodeWordOffsetsEq : Bool) (expectedTypesExpr : Option String) : List LeanDecl :=
  let deduped := dedupCompiledTypesForLean [] compiledTypes
  let entries : List CodingTypeRootEntry :=
    deduped.map (fun (cn, ct) => { constName := cn, typeName := ct.typeName, nodeIdx := ct.nodeIdx })
  let summaries : List CodingTypeRootSummary :=
    deduped.map (fun (cn, ct) => { constName := cn, rootIdx := ct.rootIdx })
  let offsTerm : LeanTerm :=
    if haveNodeWordOffsetsEq then .ident "nodeWordOffsetsVal"
    else .proj (.ident "codingTable") "nodeWordOffsets"
  let fallbackDecls : List LeanDecl :=
    let thmProof : LeanTerm :=
      if haveNodeWordOffsetsEq then
        .byTactic ["unfold CodingTable.typeRootSummaries", "rw [nodeWordOffsets_eq]", "decide"]
      else
        LeanTerm.byDecide
    [ LeanDecl.mkDef "codingTypeRootEntries" (codingTypeRootEntriesToLeanTerm entries)
        (isPrivate := true)
        (ty := some (.app (.ident "List") [.ident "CodingTypeRootEntry"])),
      LeanDecl.mkDef "codingTypeRoots" (codingTypeRootSummariesToLeanTerm summaries)
        (doc := ["Per-type `<TYPE>_CODING_ROOT_IDX` word offsets matching Rust constants."])
        (ty := some (.app (.ident "List") [.ident "CodingTypeRootSummary"])),
      LeanDecl.mkTheorem "codingTypeRoots_eq"
        (LeanTerm.eq
          (.app (.proj (.ident "codingTable") "typeRootSummaries") [.ident "codingTypeRootEntries"])
          (.app (.ident "some") [.ident "codingTypeRoots"]))
        thmProof
        (doc := ["`codingTable.typeRootSummaries` matches the emitted Rust `<TYPE>_CODING_ROOT_IDX` constants."]) ] ++
    emitTypeRootsDenoteDecls typeDenoteFuel schemaTypeNames entries none expectedTypesExpr
  if entries.length ≤ typeRootChunkThreshold then
    fallbackDecls
  else
    let entryChunks := makeSliceChunks "codingTypeRootEntries_chunk" typeRootChunkSize entries
    let summaryChunks := makeSliceChunks "codingTypeRoots_chunk" typeRootChunkSize summaries
    match buildChunkTree entryChunks, buildChunkTree summaryChunks with
    | some et, some st =>
      match chunkTreeZip et st with
      | none => fallbackDecls
      | some zipped =>
        let entryChunkDefs := emitSliceChunkDefs
          (.app (.ident "List") [.ident "CodingTypeRootEntry"])
          codingTypeRootEntriesToLeanTerm entryChunks
        let entriesDef := LeanDecl.mkDef "codingTypeRootEntries" (chunkTreeAppendTerm (·.name) et)
          (isPrivate := true)
          (ty := some (.app (.ident "List") [.ident "CodingTypeRootEntry"]))
        let summaryChunkDefs := emitSliceChunkDefs
          (.app (.ident "List") [.ident "CodingTypeRootSummary"])
          codingTypeRootSummariesToLeanTerm summaryChunks
        let rootsDef := LeanDecl.mkDef "codingTypeRoots" (chunkTreeAppendTerm (·.name) st)
          (doc := ["Per-type `<TYPE>_CODING_ROOT_IDX` word offsets matching Rust constants."])
          (ty := some (.app (.ident "List") [.ident "CodingTypeRootSummary"]))
        let leafThms := (chunkTreeToList zipped).map (fun (ec, sc) =>
          LeanDecl.mkTheorem s!"codingTypeRoots_chunk_eq_{ec.chunkIdx}"
            (LeanTerm.eq
              (.app (.proj (.ident "codingTable") "typeRootSummariesWith")
                [offsTerm, .ident ec.name])
              (.app (.ident "some") [.ident sc.name]))
            LeanTerm.byDecide (isPrivate := true))
        let (_, _, rootPf) := buildTypeRootsTreeProof offsTerm "codingTypeRoots_chunk_eq" zipped
        let rwStep : List String :=
          if haveNodeWordOffsetsEq then ["rw [nodeWordOffsets_eq]"] else []
        let eqThm := LeanDecl.mkTheorem "codingTypeRoots_eq"
          (LeanTerm.eq
            (.app (.proj (.ident "codingTable") "typeRootSummaries") [.ident "codingTypeRootEntries"])
            (.app (.ident "some") [.ident "codingTypeRoots"]))
          (.byTactic (["unfold CodingTable.typeRootSummaries"] ++ rwStep ++ renderExactTactic rootPf))
          (doc := ["`codingTable.typeRootSummaries` matches the emitted Rust `<TYPE>_CODING_ROOT_IDX` constants."])
        typeRootSummariesHelperDecls ++ entryChunkDefs ++ [entriesDef] ++
          summaryChunkDefs ++ [rootsDef] ++ leafThms ++ [eqThm] ++
          emitTypeRootsDenoteDecls typeDenoteFuel schemaTypeNames entries (some entryChunks) expectedTypesExpr
    | _, _ => fallbackDecls

private def expectedMethodsArgTerm : Option String → LeanTerm
  | none => .ident "expectedMethods"
  | some expr =>
    if expr.contains ' ' then .raw expr else .ident expr

/-! ### Chunked Proof Builders -/

/-- Emit per-chunk `encodedBlobLenAux` leaf theorems in order, threading `cur`, plus root theorem. -/
private def emitBlobLenDecls (tbl : CodingTable) (chunks : List (SliceChunk α))
    (tree : ChunkTree (SliceChunk α)) : (Nat × List LeanDecl) :=
  let rec go (cur : Nat) : List (SliceChunk α) → (Nat × List LeanDecl)
    | [] => (cur, [])
    | c :: cs =>
      let cur' := encodedBlobLenAux tbl cur c.start c.count
      let decl := LeanDecl.mkTheorem s!"blobLen_chunk_{c.chunkIdx}"
        (LeanTerm.eq
          (.app (.ident "encodedBlobLenAux") [.ident "codingTable", .nat cur, .nat c.start, .nat c.count])
          (.nat cur'))
        LeanTerm.byDecide (isPrivate := true)
      let (fin, rest) := go cur' cs
      (fin, decl :: rest)
  let (totalLen, leafDecls) := go 0 chunks
  let (_, _, _, rootPf) := buildBlobLenTreeProof tbl "blobLen_chunk" 0 tree
  let rootDecl := LeanDecl.mkTheorem "encodedBlobLen_eq"
    (LeanTerm.eq (.proj (.ident "codingTable") "encodedBlobLen") (.nat totalLen))
    (.byTactic (["unfold CodingTable.encodedBlobLen", "rw [nodes_length_eq]"] ++ renderExactTactic rootPf))
    (isPrivate := true)
  (totalLen, leafDecls ++ [rootDecl])

/-- Type environments with more than this many entries emit chunked `expectedTypeEnv`
    and force chunked `table_wellFormed` (`RefEnvConsistent`). -/
private def envChunkThreshold : Nat := 16

/-- Maximum `(String × FidlType)` entries per `expectedTypeEnv` chunk. -/
private def envChunkSize : Nat := 8

private def refEnvHelperLemmaDecls : List LeanDecl :=
  [ LeanDecl.mkTheorem "codingRefEnvConsistentAux_append"
      (.raw "∀ (tbl : CodingTable) (denFuel : Nat) (env : FidlTypeEnv) (xs ys : List CodingNode), codingRefEnvConsistentAux tbl denFuel env (xs ++ ys) = (codingRefEnvConsistentAux tbl denFuel env xs && codingRefEnvConsistentAux tbl denFuel env ys)")
      (.byTactic [
        "intro tbl denFuel env xs ys",
        "induction xs with",
        "| nil => simp [codingRefEnvConsistentAux]",
        "| cons x rest ih => cases x <;> simp [codingRefEnvConsistentAux, ih, Bool.and_assoc]"
      ])
      (isPrivate := true),
    LeanDecl.mkTheorem "codingRefEnvConsistentAux_append_eq"
      (.raw "∀ (tbl : CodingTable) (denFuel : Nat) (env : FidlTypeEnv) {xs ys : List CodingNode}, codingRefEnvConsistentAux tbl denFuel env xs = true → codingRefEnvConsistentAux tbl denFuel env ys = true → codingRefEnvConsistentAux tbl denFuel env (xs ++ ys) = true")
      (.byTactic [
        "intro tbl denFuel env xs ys h1 h2",
        "rw [codingRefEnvConsistentAux_append, h1, h2]; rfl"
      ])
      (isPrivate := true) ]

private def buildRefEnvTreeProof (denFuel : Nat) (envTerm : LeanTerm) (thmPfx : String) :
    ChunkTree (SliceChunk CodingNode) → LeanTerm
  | .leaf c => .ident s!"{thmPfx}_{c.chunkIdx}"
  | .node l r =>
    .app (.ident "codingRefEnvConsistentAux_append_eq")
      [.ident "codingTable", .nat denFuel, envTerm,
       buildRefEnvTreeProof denFuel envTerm thmPfx l,
       buildRefEnvTreeProof denFuel envTerm thmPfx r]

private def natListToLeanTerm (xs : List Nat) : LeanTerm :=
  .list (xs.map LeanTerm.nat)

/-- Emit chunked pure-kernel proof of `table_wellFormed` for large tables. -/
private def emitChunkedWellFormedDecls (tbl : CodingTable)
    (hasRefs : Bool)
    (wfType : LeanTerm)
    (nodeTreeOpt : Option (ChunkTree (SliceChunk CodingNode)))
    (methodTreeOpt : Option (ChunkTree (SliceChunk CodingMethodEntry))) :
    Option (List LeanDecl) :=
  let n := tbl.nodes.length
  let m := tbl.methods.length
  let idxChunks := makeSliceChunks "nodeRange_chunk" nodeChunkSize (List.range n)
  match buildChunkTree idxChunks with
  | none => none
  | some idxTree =>
    let helpers := wfHelperLemmaDecls methodTreeOpt.isSome
    let nodesLenDecls : List LeanDecl :=
      match nodeTreeOpt with
      | none =>
        [ LeanDecl.mkTheorem "nodes_length_eq"
            (LeanTerm.eq (.proj (.proj (.ident "codingTable") "nodes") "length") (.nat n))
            LeanTerm.byDecide (isPrivate := true) ]
      | some nt =>
        let leafThms := (chunkTreeToList nt).map (fun c =>
          LeanDecl.mkTheorem s!"nodesLen_chunk_{c.chunkIdx}"
            (LeanTerm.eq (.proj (.ident c.name) "length") (.nat c.count))
            LeanTerm.byDecide (isPrivate := true))
        let (_, rootPf) := buildLengthTreeProof "nodesLen_chunk" nt
        leafThms ++ [
          LeanDecl.mkTheorem "nodes_length_eq"
            (LeanTerm.eq (.proj (.proj (.ident "codingTable") "nodes") "length") (.nat n))
            rootPf (isPrivate := true) ]
    let methodsLenDecls : List LeanDecl :=
      match methodTreeOpt with
      | none =>
        [ LeanDecl.mkTheorem "methods_length_eq"
            (LeanTerm.eq (.proj (.proj (.ident "codingTable") "methods") "length") (.nat m))
            LeanTerm.byDecide (isPrivate := true) ]
      | some mt =>
        let leafThms := (chunkTreeToList mt).map (fun c =>
          LeanDecl.mkTheorem s!"methodsLen_chunk_{c.chunkIdx}"
            (LeanTerm.eq (.proj (.ident c.name) "length") (.nat c.count))
            LeanTerm.byDecide (isPrivate := true))
        let (_, rootPf) := buildLengthTreeProof "methodsLen_chunk" mt
        leafThms ++ [
          LeanDecl.mkTheorem "methods_length_eq"
            (LeanTerm.eq (.proj (.proj (.ident "codingTable") "methods") "length") (.nat m))
            rootPf (isPrivate := true) ]
    let allNodesLeafThms := idxChunks.map (fun c =>
      LeanDecl.mkTheorem s!"allNodesWf_chunk_{c.chunkIdx}"
        (LeanTerm.eq
          (.app (.ident "allNodesWellFormedAux") [.ident "codingTable", .nat c.start, .nat c.count])
          (.bool true))
        LeanTerm.byDecide (isPrivate := true))
    let (_, _, allNodesPf) := buildAllNodesWfTreeProof "allNodesWf_chunk" idxTree
    let allNodesDecls := allNodesLeafThms ++ [
      LeanDecl.mkTheorem "allNodesWf_all"
        (LeanTerm.eq
          (.app (.ident "allNodesWellFormedAux") [.ident "codingTable", .nat 0, .nat n])
          (.bool true))
        allNodesPf (isPrivate := true) ]
    let methodsWfDecls : List LeanDecl :=
      match methodTreeOpt with
      | none =>
        [ LeanDecl.mkTheorem "methodsWf_all"
            (LeanTerm.eq
              (.app (.proj (.proj (.ident "codingTable") "methods") "all")
                [.app (.ident "CodingMethodEntry.isWellFormed") [.nat n]])
              (.bool true))
            LeanTerm.byDecide (isPrivate := true) ]
      | some mt =>
        let leafThms := (chunkTreeToList mt).map (fun c =>
          LeanDecl.mkTheorem s!"methodsWf_chunk_{c.chunkIdx}"
            (LeanTerm.eq
              (.app (.proj (.ident c.name) "all")
                [.app (.ident "CodingMethodEntry.isWellFormed") [.nat n]])
              (.bool true))
            LeanTerm.byDecide (isPrivate := true))
        leafThms ++ [
          LeanDecl.mkTheorem "methodsWf_all"
            (LeanTerm.eq
              (.app (.proj (.proj (.ident "codingTable") "methods") "all")
                [.app (.ident "CodingMethodEntry.isWellFormed") [.nat n]])
              (.bool true))
            (buildListAllTreeProof "methodsWf_chunk" mt) (isPrivate := true) ]
    let (_, blobLenDecls) := emitBlobLenDecls tbl idxChunks idxTree
    let refEnvTerm : LeanTerm := if hasRefs then .ident "expectedTypeEnv" else .list []
    let refEnvHelpers : List LeanDecl :=
      if nodeTreeOpt.isSome then refEnvHelperLemmaDecls else []
    let refEnvDecls : List LeanDecl :=
      match nodeTreeOpt with
      | none =>
        [ LeanDecl.mkTheorem "refEnvConsistent_all"
            (LeanTerm.eq
              (.app (.ident "codingRefEnvConsistentAux")
                [.ident "codingTable", .nat (n + 1), refEnvTerm,
                 .proj (.ident "codingTable") "nodes"])
              (.bool true))
            LeanTerm.byDecide (isPrivate := true) ]
      | some nt =>
        let leafThms := (chunkTreeToList nt).map (fun c =>
          LeanDecl.mkTheorem s!"refEnv_chunk_{c.chunkIdx}"
            (LeanTerm.eq
              (.app (.ident "codingRefEnvConsistentAux")
                [.ident "codingTable", .nat (n + 1), refEnvTerm, .ident c.name])
              (.bool true))
            LeanTerm.byDecide (isPrivate := true))
        leafThms ++ [
          LeanDecl.mkTheorem "refEnvConsistent_all"
            (LeanTerm.eq
              (.app (.ident "codingRefEnvConsistentAux")
                [.ident "codingTable", .nat (n + 1), refEnvTerm,
                 .proj (.ident "codingTable") "nodes"])
              (.bool true))
            (buildRefEnvTreeProof (n + 1) refEnvTerm "refEnv_chunk" nt)
            (isPrivate := true) ]
    let wfThm := LeanDecl.mkTheorem "table_wellFormed"
      wfType
      (.byTactic [
        "unfold CodingTable.WellFormed CodingTable.isWellFormed CodingTable.RefEnvConsistent CodingTable.isRefEnvConsistent",
        "rw [nodes_length_eq, methods_length_eq, allNodesWf_all, methodsWf_all, encodedBlobLen_eq]",
        "exact ⟨by decide, refEnvConsistent_all⟩"
      ])
      (doc := ["Static well-formedness (bounds, layouts, inline acyclicity, and ref targets)."])
    some (helpers ++ refEnvHelpers ++ nodesLenDecls ++ methodsLenDecls ++ allNodesDecls ++
      methodsWfDecls ++ blobLenDecls ++ refEnvDecls ++ [wfThm])

/-- Emit chunked `codingBlob` definition + pure-kernel `codingBlob_eq` proof for large blobs/tables. -/
private def emitChunkedBlobDecls (tbl : CodingTable) (blob : CodingBlob)
    (haveWfDecls : Bool) : Option (List LeanDecl) :=
  let n := tbl.nodes.length
  let blobChunks := partitionBlobNodeRanges tbl
  match buildChunkTree blobChunks with
  | none => none
  | some blobTree =>
    let needOffsetsChunked := n > nodeChunkThreshold
    let helpers := blobHelperLemmaDecls needOffsetsChunked haveWfDecls
    let nodesLenDecl : List LeanDecl :=
      if haveWfDecls then []
      else
        [ LeanDecl.mkTheorem "blob_nodes_length_eq"
            (LeanTerm.eq (.proj (.proj (.ident "codingTable") "nodes") "length") (.nat n))
            LeanTerm.byDecide (isPrivate := true) ]
    let nodesLenThmName := if haveWfDecls then "nodes_length_eq" else "blob_nodes_length_eq"
    let offsetsResult : Option (String × List LeanDecl) :=
      if !needOffsetsChunked then
        let offsetsDef := LeanDecl.mkDef "nodeWordOffsetsVal"
          (natListToLeanTerm tbl.nodeWordOffsets)
          (isPrivate := true) (ty := some (.app (.ident "List") [.ident "Nat"]))
        let offsetsThm := LeanDecl.mkTheorem "nodeWordOffsets_eq"
          (LeanTerm.eq (.proj (.ident "codingTable") "nodeWordOffsets") (.ident "nodeWordOffsetsVal"))
          LeanTerm.byDecide (isPrivate := true)
        some ("nodeWordOffsetsVal", [offsetsDef, offsetsThm])
      else
        let offChunks := makeSliceChunks "nodeWordOffsets_chunk" nodeChunkSize tbl.nodeWordOffsets
        match buildChunkTree offChunks with
        | none => none
        | some offTree =>
          let offDefs := emitSliceChunkDefs (.app (.ident "List") [.ident "Nat"]) natListToLeanTerm offChunks ++
            [ LeanDecl.mkDef "nodeWordOffsetsVal" (chunkTreeAppendTerm (·.name) offTree)
                (isPrivate := true) (ty := some (.app (.ident "List") [.ident "Nat"])) ]
          let rec mkOffLeafThms (cur : Nat) : List (SliceChunk Nat) → List LeanDecl
            | [] => []
            | c :: cs =>
              let cur' := encodedBlobLenAux tbl cur c.start c.count
              let lenThms : List LeanDecl :=
                if haveWfDecls then []
                else
                  [ LeanDecl.mkTheorem s!"blobLen_chunk_{c.chunkIdx}"
                      (LeanTerm.eq
                        (.app (.ident "encodedBlobLenAux")
                          [.ident "codingTable", .nat cur, .nat c.start, .nat c.count])
                        (.nat cur'))
                      LeanTerm.byDecide (isPrivate := true) ]
              let offThm := LeanDecl.mkTheorem s!"nodeWordOffsets_eq_chunk_{c.chunkIdx}"
                (LeanTerm.eq
                  (.app (.ident "codingNodeWordOffsetsAux")
                    [.ident "codingTable", .nat cur, .nat c.start, .nat c.count])
                  (.ident c.name))
                LeanTerm.byDecide (isPrivate := true)
              lenThms ++ [offThm] ++ mkOffLeafThms cur' cs
          let offLeafThms := mkOffLeafThms 0 offChunks
          let (_, _, _, _, _, offRootPf) :=
            buildOffsetsTreeProof tbl "nodeWordOffsets_eq_chunk" "blobLen_chunk" 0 offTree
          let offRootDecl := LeanDecl.mkTheorem "nodeWordOffsets_eq"
            (LeanTerm.eq (.proj (.ident "codingTable") "nodeWordOffsets") (.ident "nodeWordOffsetsVal"))
            (.byTactic (["unfold CodingTable.nodeWordOffsets", s!"rw [{nodesLenThmName}]"] ++
              renderExactTactic offRootPf)) (isPrivate := true)
          some ("nodeWordOffsetsVal", offDefs ++ offLeafThms ++ [offRootDecl])
    match offsetsResult with
    | none => none
    | some (offsIdent, offsDecls) =>
      let blobChunkDefs := emitSliceChunkDefs (.ident "CodingBlob") codingBlobToLeanTerm blobChunks
      let blobDef := LeanDecl.mkDef "codingBlob" (chunkTreeAppendTerm (·.name) blobTree)
        (doc := [s!"Flat `{blob.length}`-word `[u32]` blob matching Rust `CODING_TABLE`."])
        (ty := some (.ident "CodingBlob"))
      let encLeafThms := blobChunks.map (fun c =>
        LeanDecl.mkTheorem s!"encodeBlob_chunk_{c.chunkIdx}"
          (LeanTerm.eq
            (.app (.ident "encodeCodingNodesAux")
              [.ident "codingTable", .ident offsIdent, .nat c.start, .nat c.count])
            (.ident c.name))
          LeanTerm.byDecide (isPrivate := true))
      let (_, _, _, encRootPf) := buildEncodeBlobTreeProof offsIdent "encodeBlob_chunk" blobTree
      let blobEqThm := LeanDecl.mkTheorem "codingBlob_eq"
        (LeanTerm.eq (.proj (.ident "codingTable") "encodeBlob") (.ident "codingBlob"))
        (.byTactic (["unfold CodingTable.encodeBlob", s!"rw [{nodesLenThmName}, nodeWordOffsets_eq]", "dsimp only"] ++
          renderExactTactic encRootPf))
        (doc := ["`codingTable.encodeBlob` matches the emitted `CODING_TABLE` words exactly."])
      some (helpers ++ nodesLenDecl ++ offsDecls ++ blobChunkDefs ++ [blobDef] ++
        encLeafThms ++ [blobEqThm])

/-- Emit chunked pure-kernel proof of `table_denote` when `methods` and inline `expectedMethods`
    are both chunked with matching `ChunkTree` shape. -/
private def emitChunkedDenoteDecls (fuel : Nat)
    (methodTree : ChunkTree (SliceChunk CodingMethodEntry))
    (expTree : ChunkTree (SliceChunk FidlMethod)) : Option (List LeanDecl) :=
  match chunkTreeZip methodTree expTree with
  | none => none
  | some zipped =>
    let leafThms := (chunkTreeToList zipped).map (fun (mc, ec) =>
      LeanDecl.mkTheorem s!"table_denote_chunk_{mc.chunkIdx}"
        (LeanTerm.eq
          (.app (.ident "denotesMethodSlice")
            [.ident "codingTable", .nat fuel, .ident mc.name, .ident ec.name])
          (.bool true))
        LeanTerm.byDecide (isPrivate := true))
    let (_, _, rootPf) := buildDenoteTreeProof fuel "table_denote_chunk" zipped
    let denoteThm := LeanDecl.mkTheorem "table_denote"
      (LeanTerm.eq
        (.app (.proj (.ident "codingTable") "denotesMethods")
          [.nat fuel, .ident "expectedMethods"])
        (.bool true))
      (.byTactic ([
        "rw [denotesMethods_eq_slice]"
      ] ++ renderExactTactic rootPf))
      (doc := ["Denotation of `codingTable` matches the trusted FIDL schema methods."])
    some (denoteHelperLemmaDecls ++ leafThms ++ [denoteThm])

private def externalDenoteSliceHelperDecls : List LeanDecl :=
  let mkH (name sig : String) (tactics : List String) : LeanDecl :=
    LeanDecl.mkTheorem name (.raw sig) (.byTactic tactics) (isPrivate := true)
  [ mkH "take_append_drop_eq"
      "∀ {α : Type} (a : Nat) (ys : List α), ys.take a ++ ys.drop a = ys"
      [ "intro α a ys",
        "induction a generalizing ys with",
        "| zero => rfl",
        "| succ a ih =>",
        "  cases ys with",
        "  | nil => rfl",
        "  | cons y ys => exact congrArg (y :: ·) (ih ys)" ],
    mkH "drop_add_eq"
      "∀ {α : Type} (s a : Nat) (xs : List α), (xs.drop s).drop a = xs.drop (s + a)"
      [ "intro α s a xs",
        "induction s generalizing xs with",
        "| zero => rw [Nat.zero_add]; rfl",
        "| succ s ih =>",
        "  cases xs with",
        "  | nil => cases a <;> rfl",
        "  | cons _ xs => rw [Nat.succ_add]; exact ih xs" ],
    mkH "take_add_drop_aux"
      "∀ {α : Type} (a b : Nat) (ys : List α), ys.take a ++ (ys.drop a).take b = ys.take (a + b)"
      [ "intro α a b ys",
        "induction a generalizing ys with",
        "| zero => rw [Nat.zero_add]; rfl",
        "| succ a ih =>",
        "  cases ys with",
        "  | nil => rw [Nat.succ_add]; cases b <;> rfl",
        "  | cons y ys => rw [Nat.succ_add]; exact congrArg (y :: ·) (ih ys)" ],
    mkH "drop_slice_split"
      "∀ {α : Type} (s a b : Nat) (xs : List α), (xs.drop s).take a ++ (xs.drop (s + a)).take b = (xs.drop s).take (a + b)"
      [ "intro α s a b xs",
        "rw [← drop_add_eq s a xs]",
        "exact take_add_drop_aux a b (xs.drop s)" ],
    mkH "drop_suffix_split"
      "∀ {α : Type} (s a : Nat) (xs : List α), (xs.drop s).take a ++ xs.drop (s + a) = xs.drop s"
      [ "intro α s a xs",
        "rw [← drop_add_eq s a xs]",
        "exact take_append_drop_eq a (xs.drop s)" ],
    mkH "denotesMethodSlice_take_split"
      "∀ (tbl : CodingTable) (fuel : Nat) (ms1 ms2 : List CodingMethodEntry) (xs : List FidlMethod) (s a b : Nat), denotesMethodSlice tbl fuel ms1 ((xs.drop s).take a) = true → denotesMethodSlice tbl fuel ms2 ((xs.drop (s + a)).take b) = true → denotesMethodSlice tbl fuel (ms1 ++ ms2) ((xs.drop s).take (a + b)) = true"
      [ "intro tbl fuel ms1 ms2 xs s a b h1 h2",
        "rw [← drop_slice_split s a b xs]",
        "exact denotesMethodSlice_append tbl fuel ms1 ms2 _ _ h1 h2" ],
    mkH "denotesMethodSlice_suffix_split"
      "∀ (tbl : CodingTable) (fuel : Nat) (ms1 ms2 : List CodingMethodEntry) (xs : List FidlMethod) (s a : Nat), denotesMethodSlice tbl fuel ms1 ((xs.drop s).take a) = true → denotesMethodSlice tbl fuel ms2 (xs.drop (s + a)) = true → denotesMethodSlice tbl fuel (ms1 ++ ms2) (xs.drop s) = true"
      [ "intro tbl fuel ms1 ms2 xs s a h1 h2",
        "rw [← drop_suffix_split s a xs]",
        "exact denotesMethodSlice_append tbl fuel ms1 ms2 _ _ h1 h2" ] ]

private def buildExternalDenoteTreeProof (fuel : Nat) (thmPfx : String) (isSuffix : Bool) :
    ChunkTree (SliceChunk CodingMethodEntry) → (Nat × Nat × LeanTerm × LeanTerm)
  | .leaf mc =>
    (mc.start, mc.count, .ident mc.name, .ident s!"{thmPfx}_{mc.chunkIdx}")
  | .node l r =>
    let (lStart, lCount, lm, lPf) := buildExternalDenoteTreeProof fuel thmPfx false l
    let (_, rCount, rm, rPf) := buildExternalDenoteTreeProof fuel thmPfx isSuffix r
    let combinedPf :=
      if isSuffix then
        .app (.ident "denotesMethodSlice_suffix_split")
          [.ident "codingTable", .nat fuel, lm, rm, .ident "expectedMethodsTarget",
           .nat lStart, .nat lCount, lPf, rPf]
      else
        .app (.ident "denotesMethodSlice_take_split")
          [.ident "codingTable", .nat fuel, lm, rm, .ident "expectedMethodsTarget",
           .nat lStart, .nat lCount, .nat rCount, lPf, rPf]
    (lStart, lCount + rCount, .binOp "++" lm rm, combinedPf)

/-- Emit chunked pure-kernel proof of `table_denote` when `codingTable.methods` is chunked and
    `cfg.expectedMethodsExpr` references an external schema expression (`some expr`), slicing
    the external method list via `drop`/`take` so large protocols never fall back to a
    monolithic proof. -/
private def emitChunkedExternalDenoteDecls (fuel : Nat) (extTerm : LeanTerm)
    (methodTree : ChunkTree (SliceChunk CodingMethodEntry)) : List LeanDecl :=
  let targetDef := LeanDecl.mkDef "expectedMethodsTarget" extTerm
    (isPrivate := true) (ty := some (.app (.ident "List") [.ident "FidlMethod"]))
  let chunks := chunkTreeToList methodTree
  let numChunks := chunks.length
  let leafThms := chunks.map (fun mc =>
    let isLast := mc.chunkIdx + 1 == numChunks
    let dropTerm := .app (.proj (.ident "expectedMethodsTarget") "drop") [.nat mc.start]
    let expSliceTerm := if isLast then dropTerm else .app (.proj dropTerm "take") [.nat mc.count]
    LeanDecl.mkTheorem s!"table_denote_chunk_{mc.chunkIdx}"
      (LeanTerm.eq
        (.app (.ident "denotesMethodSlice")
          [.ident "codingTable", .nat fuel, .ident mc.name, expSliceTerm])
        (.bool true))
      LeanTerm.byDecide (isPrivate := true))
  let (_, _, _, rootPf) := buildExternalDenoteTreeProof fuel "table_denote_chunk" true methodTree
  let denoteThm := LeanDecl.mkTheorem "table_denote"
    (LeanTerm.eq
      (.app (.proj (.ident "codingTable") "denotesMethods") [.nat fuel, extTerm])
      (.bool true))
    (.byTactic ([
      "rw [denotesMethods_eq_slice]",
      s!"change denotesMethodSlice codingTable {fuel} codingTable.methods (expectedMethodsTarget.drop 0) = true"
    ] ++ renderExactTactic rootPf))
    (doc := ["Denotation of `codingTable` matches the trusted FIDL schema methods."])
  [targetDef] ++ denoteHelperLemmaDecls ++ externalDenoteSliceHelperDecls ++ leafThms ++ [denoteThm]

/-! ### Public Lean File Emitter Entry Points -/

/-- Build a complete `LeanFile` declaring `codingTable`, optional `codingBlob` and
    `expectedMethods`, and pure-kernel proofs of `table_wellFormed`, `table_denote`,
    and (optionally) `codingBlob_eq` (automatically switching to balanced chunked proofs
    on large tables so elaboration succeeds under default `maxRecDepth`). -/
def emitLeanCodingTableFile (compiled : CompiledCodingTable)
    (cfg : EmitLeanTableConfig) : LeanFile :=
  let tbl := compiled.table
  let baseImports : List LeanImport := [
    { moduleName := TcbPaths.fidlWireModule },
    { moduleName := TcbPaths.fidlSchemaModule },
    { moduleName := "tools.fidl.fidlgen_curry.codegen.coding_table.CodingTable" }
  ]
  let imports := match cfg.schemaImport with
    | none => baseImports
    | some imp => baseImports ++ [{ moduleName := imp }]
  let hasRefs := tbl.nodes.any (fun | .ref _ _ _ => true | _ => false)
  let chunkTypeEnv := hasRefs && compiled.typeEnv.length > envChunkThreshold
  let chunkNodes := tbl.nodes.length > nodeChunkThreshold || chunkTypeEnv
  let chunkMethods :=
    tbl.methods.length > methodChunkThreshold ||
    (chunkNodes && tbl.methods.length > methodChunkSize)
  let useChunkedWf := chunkNodes || chunkMethods
  let useChunkedBlob := cfg.emitBlobWitness &&
    (compiled.blob.length > blobWordThreshold || chunkNodes)
  let (nodeChunkDecls, nodeTreeOpt, nodesTerm) :
      (List LeanDecl × Option (ChunkTree (SliceChunk CodingNode)) × LeanTerm) :=
    if !chunkNodes then
      ([], none, .list (tbl.nodes.map codingNodeToLeanTerm))
    else
      let chunks := makeSliceChunks "codingNodes_chunk" nodeChunkSize tbl.nodes
      match buildChunkTree chunks with
      | none => ([], none, .list (tbl.nodes.map codingNodeToLeanTerm))
      | some tree =>
        let defs := emitSliceChunkDefs (.app (.ident "List") [.ident "CodingNode"])
          (fun cs => .list (cs.map codingNodeToLeanTerm)) chunks
        (defs, some tree, chunkTreeAppendTerm (·.name) tree)
  let (methodChunkDecls, methodTreeOpt, methodsTerm) :
      (List LeanDecl × Option (ChunkTree (SliceChunk CodingMethodEntry)) × LeanTerm) :=
    if !chunkMethods then
      ([], none, .list (tbl.methods.map codingMethodToLeanTerm))
    else
      let chunks := makeSliceChunks "codingMethods_chunk" methodChunkSize tbl.methods
      match buildChunkTree chunks with
      | none => ([], none, .list (tbl.methods.map codingMethodToLeanTerm))
      | some tree =>
        let defs := emitSliceChunkDefs (.app (.ident "List") [.ident "CodingMethodEntry"])
          (fun cs => .list (cs.map codingMethodToLeanTerm)) chunks
        (defs, some tree, chunkTreeAppendTerm (·.name) tree)
  let codingTableDecl : LeanDecl :=
    LeanDecl.mkDef "codingTable"
      (.structLit [("nodes", nodesTerm), ("methods", methodsTerm)])
      (doc := [s!"Compiled FIDL v2 coding table for `{compiled.libraryName}`."])
      (ty := some (.ident "CodingTable"))
  let (expectedDecls, expTreeOpt) :
      (List LeanDecl × Option (ChunkTree (SliceChunk FidlMethod))) :=
    match cfg.expectedMethodsExpr with
    | some _ => ([], none)
    | none =>
      let allExp := compiled.libraryMethods.map (·.method)
      if !chunkMethods then
        ([ LeanDecl.mkDef "expectedMethods"
            (.list (allExp.map fidlMethodToLeanTerm))
            (doc := [s!"Expected trusted `FidlMethod` descriptors for `{compiled.libraryName}`."])
            (ty := some (.app (.ident "List") [.ident "FidlMethod"])) ],
         none)
      else
        let chunks := makeSliceChunks "expectedMethods_chunk" methodChunkSize allExp
        match buildChunkTree chunks with
        | none =>
          ([ LeanDecl.mkDef "expectedMethods"
              (.list (allExp.map fidlMethodToLeanTerm))
              (doc := [s!"Expected trusted `FidlMethod` descriptors for `{compiled.libraryName}`."])
              (ty := some (.app (.ident "List") [.ident "FidlMethod"])) ],
           none)
        | some tree =>
          let defs := emitSliceChunkDefs (.app (.ident "List") [.ident "FidlMethod"])
            (fun cs => .list (cs.map fidlMethodToLeanTerm)) chunks
          (defs ++ [
            LeanDecl.mkDef "expectedMethods" (chunkTreeAppendTerm (·.name) tree)
              (doc := [s!"Expected trusted `FidlMethod` descriptors for `{compiled.libraryName}`."])
              (ty := some (.app (.ident "List") [.ident "FidlMethod"])) ],
           some tree)
  let typeEnvDecls : List LeanDecl :=
    if !hasRefs then []
    else if !chunkTypeEnv then
      [ LeanDecl.mkDef "expectedTypeEnv"
          (fidlTypeEnvToLeanTerm compiled.typeEnv)
          (doc := [s!"Recursive `FidlTypeEnv` resolving `.ref` targets for `{compiled.libraryName}`."])
          (ty := some (.ident "FidlTypeEnv")) ]
    else
      let envChunks := makeSliceChunks "expectedTypeEnv_chunk" envChunkSize compiled.typeEnv
      match buildChunkTree envChunks with
      | none =>
        [ LeanDecl.mkDef "expectedTypeEnv"
            (fidlTypeEnvToLeanTerm compiled.typeEnv)
            (doc := [s!"Recursive `FidlTypeEnv` resolving `.ref` targets for `{compiled.libraryName}`."])
            (ty := some (.ident "FidlTypeEnv")) ]
      | some envTree =>
        emitSliceChunkDefs (.ident "FidlTypeEnv") fidlTypeEnvToLeanTerm envChunks ++
        [ LeanDecl.mkDef "expectedTypeEnv" (chunkTreeAppendTerm (·.name) envTree)
            (doc := [s!"Recursive `FidlTypeEnv` resolving `.ref` targets for `{compiled.libraryName}`."])
            (ty := some (.ident "FidlTypeEnv")) ]
  let wfType : LeanTerm :=
    if hasRefs then
      .app (.proj (.ident "codingTable") "WellFormed") [.ident "expectedTypeEnv"]
    else
      .proj (.ident "codingTable") "WellFormed"
  let fallbackWfDecl : LeanDecl :=
    LeanDecl.mkTheorem "table_wellFormed"
      wfType
      LeanTerm.byDecide
      (doc := ["Static well-formedness (bounds, layouts, inline acyclicity, and ref targets)."])
  let (wfDecls, emittedChunkedWf) : (List LeanDecl × Bool) :=
    if !useChunkedWf then ([fallbackWfDecl], false)
    else
      match emitChunkedWellFormedDecls tbl hasRefs wfType nodeTreeOpt methodTreeOpt with
      | some ds => (ds, true)
      | none => ([fallbackWfDecl], false)
  let extMethodsTerm := expectedMethodsArgTerm cfg.expectedMethodsExpr
  let fallbackDenoteDecl : LeanDecl :=
    LeanDecl.mkTheorem "table_denote"
      (LeanTerm.eq
        (.app (.proj (.ident "codingTable") "denotesMethods")
          [.nat compiled.denoteFuel, extMethodsTerm])
        (.bool true))
      LeanTerm.byDecide
      (doc := ["Denotation of `codingTable` matches the trusted FIDL schema methods."])
  let denoteDecls : List LeanDecl :=
    match methodTreeOpt, expTreeOpt, cfg.expectedMethodsExpr with
    | some mt, some et, _ =>
      match emitChunkedDenoteDecls compiled.denoteFuel mt et with
      | some ds => ds
      | none => [fallbackDenoteDecl]
    | some mt, none, some _ =>
      emitChunkedExternalDenoteDecls compiled.denoteFuel extMethodsTerm mt
    | _, _, _ => [fallbackDenoteDecl]
  let fallbackBlobDecls : List LeanDecl :=
    [ LeanDecl.mkDef "codingBlob" (codingBlobToLeanTerm compiled.blob)
        (doc := [s!"Flat `{compiled.blob.length}`-word `[u32]` blob matching Rust `CODING_TABLE`."])
        (ty := some (.ident "CodingBlob")),
      LeanDecl.mkTheorem "codingBlob_eq"
        (LeanTerm.eq (.proj (.ident "codingTable") "encodeBlob") (.ident "codingBlob"))
        LeanTerm.byDecide
        (doc := ["`codingTable.encodeBlob` matches the emitted `CODING_TABLE` words exactly."]) ]
  let (blobDecls, emittedChunkedBlob) : (List LeanDecl × Bool) :=
    if !cfg.emitBlobWitness then ([], false)
    else if !useChunkedBlob then (fallbackBlobDecls, false)
    else
      match emitChunkedBlobDecls tbl compiled.blob emittedChunkedWf with
      | some ds => (ds, true)
      | none => (fallbackBlobDecls, false)
  let methodRootDecls : List LeanDecl :=
    if !cfg.emitBlobWitness then []
    else emitMethodRootsDecls tbl emittedChunkedBlob methodTreeOpt
  let typeRootDecls : List LeanDecl :=
    if !cfg.emitBlobWitness then []
    else
      emitTypeRootsDecls compiled.compiledTypes compiled.typeDenoteFuel
        compiled.schemaTypeNames emittedChunkedBlob cfg.expectedTypesExpr
  let optionDecls : List LeanDecl :=
    let maxListLen := Nat.max (Nat.max tbl.nodes.length tbl.methods.length) compiled.compiledTypes.length
    if maxListLen > hugeListThreshold then
      let recBudget := Nat.max 4096 (16 * maxListLen)
      let hbDecls :=
        if tbl.methods.length > hugeListThreshold then
          [.setOption "maxHeartbeats" "2000000"]
        else []
      [.setOption "maxRecDepth" (toString recBudget)] ++ hbDecls
    else []
  let decls : List LeanDecl :=
    [ LeanDecl.mkOpen [TcbPaths.fidlWireNs, TcbPaths.fidlSchemaNs, "FidlgenCurry.Codegen.CodingTable"] ] ++
    optionDecls ++
    [ .sectionDoc "### Coding Table" ] ++
    nodeChunkDecls ++
    methodChunkDecls ++
    [ codingTableDecl ] ++
    typeEnvDecls ++
    expectedDecls ++
    [ .sectionDoc "### Static Well-Formedness & Denotation Witnesses" ] ++
    wfDecls ++
    denoteDecls ++
    blobDecls ++
    methodRootDecls ++
    typeRootDecls
  { headerComment := [
      s!"Generated FIDL v2 coding table and denotation witnesses for `{compiled.libraryName}`.",
      "",
      "GENERATED by `//tools/fidl/fidlgen_curry`. DO NOT EDIT."
    ]
    imports := imports
    namespaceName := some cfg.namespaceName
    decls := decls }

/-- Render a pre-built coding-table `LeanFile` with this emitter's canonical formatting settings. -/
def renderLeanTableFile (file : LeanFile) (width : Nat := 100) : String :=
  renderFile file width

/-- Render a `CompiledCodingTable` into a complete, formatted Lean 4 source file. -/
def renderLeanCodingTable (compiled : CompiledCodingTable)
    (cfg : EmitLeanTableConfig) : String :=
  renderLeanTableFile (emitLeanCodingTableFile compiled cfg) cfg.lineWidth

/-- Collect the exact fully-qualified public Lean declarations emitted by `emitLeanCodingTableFile`. -/
def leanCodingTableExportedSymbols (compiled : CompiledCodingTable)
    (cfg : EmitLeanTableConfig) : List String :=
  (emitLeanCodingTableFile compiled cfg).exportedSymbols

/-! ### Pure-Kernel Validity Checks -/

theorem primTypeToLeanTerm_bool : primTypeToLeanTerm .bool = .ident ".bool" := rfl

theorem codingNodeToLeanTerm_bool :
    codingNodeToLeanTerm (.prim .bool) = .app (.ident ".prim") [.ident ".bool"] := rfl

end FidlgenCurry.Codegen.CodingTable
