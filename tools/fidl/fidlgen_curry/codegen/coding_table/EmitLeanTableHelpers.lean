/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import tools.fidl.fidlgen_curry.codegen.coding_table.LowerToTable
import tools.fidl.fidlgen_curry.codegen.lean.Ast
import tools.fidl.fidlgen_curry.codegen.lean.Print

/-!
# Balanced Chunk-Tree & Pure-Kernel Helper Emitters for `EmitLeanTable`

Provides the architecture-neutral chunk-tree machinery and private pure-kernel lemma
emitters used by `EmitLeanTable` when a FIDL coding table exceeds Lean 4's default
`maxRecDepth = 512` thresholds (`nodes > 48`, `methods > 48`, or `blob > 128`).
-/

namespace FidlgenCurry.Codegen.CodingTable

open Sdk.Vx.Tcb.Fidl.Schema
open Sdk.Vx.Specs.Fidl
open FidlgenCurry.Codegen.Lean
open FidlgenCurry.Codegen.Lean.Print

/-! ### Chunking Thresholds -/

/-- Tables with more than this many nodes use chunked `codingTable.nodes` & `table_wellFormed`. -/
def nodeChunkThreshold : Nat := 48
/-- Maximum nodes per chunk for `codingNodes`, `leafFlags`, `summaries`, `dpLayer`, `offsets`. -/
def nodeChunkSize : Nat := 24
/-- Tables with more than this many methods use chunked `methods`, `expectedMethods`, `table_denote`. -/
def methodChunkThreshold : Nat := 48
/-- Maximum methods per chunk. -/
def methodChunkSize : Nat := 24
/-- Blobs with more than this many `u32` words (or tables with `> 48` nodes) use chunked `codingBlob`. -/
def blobWordThreshold : Nat := 128
/-- Maximum nodes per `encodeCodingNodesAux` chunk. -/
def blobChunkMaxNodes : Nat := 16
/-- Maximum `u32` words per `codingBlob` chunk (a single larger node forms a 1-node chunk). -/
def blobChunkMaxWords : Nat := 48
/-- Tables whose `nodes` or `methods` list exceeds this length approach or exceed Lean 4's
    default `maxRecDepth = 512` on `List.length`/`List.getElem?`, so the emitter raises
    elaborator budgets (`set_option maxRecDepth` / `maxHeartbeats`) for that module only. -/
def hugeListThreshold : Nat := 256

/-! ### Balanced Chunk-Tree Utilities -/

/-- Balanced binary tree of list chunks so `++` expressions and proof trees have `O(log k)` depth. -/
inductive ChunkTree (α : Type) where
  | leaf (val : α)
  | node (left right : ChunkTree α)

private def splitListChunksAux (size : Nat) : Nat → List α → List (List α)
  | 0, _ => []
  | _, [] => []
  | fuel + 1, xs =>
    let step := if size == 0 then 1 else size
    xs.take step :: splitListChunksAux step fuel (xs.drop step)

/-- Partition `xs` into consecutive non-empty chunks of at most `size` elements. -/
def splitListChunks (size : Nat) (xs : List α) : List (List α) :=
  splitListChunksAux size (xs.length + 1) xs

private def buildChunkTreeAux : Nat → List α → Option (ChunkTree α)
  | 0, _ => none
  | _, [] => none
  | _, [x] => some (.leaf x)
  | fuel + 1, xs =>
    let mid := xs.length / 2
    match buildChunkTreeAux fuel (xs.take mid), buildChunkTreeAux fuel (xs.drop mid) with
    | some l, some r => some (.node l r)
    | _, _ => none

def buildChunkTree (xs : List α) : Option (ChunkTree α) :=
  buildChunkTreeAux (xs.length + 1) xs

def chunkTreeToList : ChunkTree α → List α
  | .leaf v => [v]
  | .node l r => chunkTreeToList l ++ chunkTreeToList r

def chunkTreeAppendTerm (nameOf : α → String) : ChunkTree α → LeanTerm
  | .leaf v => .ident (nameOf v)
  | .node l r => .binOp "++" (chunkTreeAppendTerm nameOf l) (chunkTreeAppendTerm nameOf r)

def chunkTreeZip : ChunkTree α → ChunkTree β → Option (ChunkTree (α × β))
  | .leaf a, .leaf b => some (.leaf (a, b))
  | .node l1 r1, .node l2 r2 =>
    match chunkTreeZip l1 l2, chunkTreeZip r1 r2 with
    | some zl, some zr => some (.node zl zr)
    | _, _ => none
  | _, _ => none

/-- Metadata for one contiguous index slice `[start, start + count)` of a list. -/
structure SliceChunk (α : Type) where
  chunkIdx : Nat
  name     : String
  start    : Nat
  count    : Nat
  elems    : List α

private def tagSliceChunksAux (pfx : String) (chunkIdx start : Nat) :
    List (List α) → List (SliceChunk α)
  | [] => []
  | c :: cs =>
    { chunkIdx := chunkIdx
      name := s!"{pfx}_{chunkIdx}"
      start := start
      count := c.length
      elems := c } ::
      tagSliceChunksAux pfx (chunkIdx + 1) (start + c.length) cs

/-- Partition `xs` into tagged `SliceChunk`s of size `≤ size`. -/
def makeSliceChunks (pfx : String) (size : Nat) (xs : List α) : List (SliceChunk α) :=
  tagSliceChunksAux pfx 0 0 (splitListChunks size xs)

/-- Emit `private def <chunk.name> : <listTy> := [...]` for every chunk in `chunks`. -/
def emitSliceChunkDefs (listTy : LeanTerm) (renderElems : List α → LeanTerm)
    (chunks : List (SliceChunk α)) : List LeanDecl :=
  chunks.map (fun c =>
    LeanDecl.mkDef c.name (renderElems c.elems) (isPrivate := true) (ty := some listTy))

/-- Partition node indices `0 .. tbl.nodes.length - 1` into consecutive node ranges where each
    range covers at most `blobChunkMaxNodes` nodes and emits at most `blobChunkMaxWords` words
    (always consuming at least 1 node per chunk). -/
private def partitionBlobNodeRangesAux (tbl : CodingTable) (offsets : List Nat)
    (chunkIdx start curNodes curWords : Nat) (accWords : CodingBlob) (idx : Nat) :
    Nat → List (SliceChunk CodingWord)
  | 0 =>
    if curNodes == 0 then []
    else [{ chunkIdx := chunkIdx, name := s!"codingBlob_chunk_{chunkIdx}",
            start := start, count := curNodes, elems := accWords }]
  | rem + 1 =>
    let nodeWords := tbl.encodeNodeAt offsets idx
    let wLen := nodeWords.length
    if curNodes > 0 && (curNodes >= blobChunkMaxNodes || curWords + wLen > blobChunkMaxWords) then
      { chunkIdx := chunkIdx, name := s!"codingBlob_chunk_{chunkIdx}",
        start := start, count := curNodes, elems := accWords } ::
        partitionBlobNodeRangesAux tbl offsets (chunkIdx + 1) idx 1 wLen nodeWords (idx + 1) rem
    else
      partitionBlobNodeRangesAux tbl offsets chunkIdx start
        (curNodes + 1) (curWords + wLen) (accWords ++ nodeWords) (idx + 1) rem

def partitionBlobNodeRanges (tbl : CodingTable) : List (SliceChunk CodingWord) :=
  let offsets := tbl.nodeWordOffsets
  partitionBlobNodeRangesAux tbl offsets 0 0 0 0 [] 0 tbl.nodes.length

/-- Render `exact <pf>` with proper indentation when `<pf>` wraps across multiple lines. -/
def renderExactTactic (pf : LeanTerm) : List String :=
  let rendered := Doc.render (docTerm defaultOpSpec 0 pf) 96
  match rendered.splitOn "\n" with
  | [] => ["exact trivial"]
  | first :: rest => ("exact " ++ first) :: rest.map ("  " ++ ·)

/-! ### Private Pure-Kernel Helper Lemma Emitters -/

private def mkHelperThm (name : String) (sig : String) (tactics : List String) : LeanDecl :=
  LeanDecl.mkTheorem name (.raw sig) (.byTactic tactics) (isPrivate := true)

def listLengthAppendHelperDecl : LeanDecl :=
  mkHelperThm "list_length_append_eq"
    "∀ {α : Type} {xs ys : List α} {a b : Nat}, xs.length = a → ys.length = b → (xs ++ ys).length = a + b"
    ["intro α xs ys a b ha hb", "rw [List.length_append, ha, hb]"]

def encodedBlobLenHelperDecls : List LeanDecl :=
  [ mkHelperThm "encodedBlobLenAux_add"
      "∀ (tbl : CodingTable) (acc idx a b : Nat), encodedBlobLenAux tbl acc idx (a + b) = encodedBlobLenAux tbl (encodedBlobLenAux tbl acc idx a) (idx + a) b"
      [ "intro tbl acc idx a b",
        "induction a generalizing acc idx with",
        "| zero => simp [encodedBlobLenAux]",
        "| succ a ih =>",
        "  rw [Nat.succ_add, encodedBlobLenAux, encodedBlobLenAux,",
        "      ih (acc + tbl.encodedNodeLen idx) (idx + 1), Nat.add_assoc, Nat.add_comm 1 a]" ],
    mkHelperThm "encodedBlobLenAux_add_eq"
      "∀ (tbl : CodingTable) (acc idx a b r1 r2 : Nat), encodedBlobLenAux tbl acc idx a = r1 → encodedBlobLenAux tbl r1 (idx + a) b = r2 → encodedBlobLenAux tbl acc idx (a + b) = r2"
      ["intro tbl acc idx a b r1 r2 h1 h2", "rw [encodedBlobLenAux_add, h1, h2]"] ]

def wfHelperLemmaDecls (needMethodAll : Bool) : List LeanDecl :=
  let allNodesDecls : List LeanDecl :=
    [ mkHelperThm "allNodesWellFormedAux_add"
        "∀ (tbl : CodingTable) (idx a b : Nat), allNodesWellFormedAux tbl idx (a + b) = (allNodesWellFormedAux tbl idx a && allNodesWellFormedAux tbl (idx + a) b)"
        [ "intro tbl idx a b",
          "induction a generalizing idx with",
          "| zero => simp [allNodesWellFormedAux]",
          "| succ a ih =>",
          "  rw [Nat.succ_add, allNodesWellFormedAux, allNodesWellFormedAux, ih (idx + 1),",
          "      Nat.add_assoc, Nat.add_comm 1 a, Bool.and_assoc]" ],
      mkHelperThm "allNodesWellFormedAux_add_eq"
        "∀ (tbl : CodingTable) (idx a b : Nat), allNodesWellFormedAux tbl idx a = true → allNodesWellFormedAux tbl (idx + a) b = true → allNodesWellFormedAux tbl idx (a + b) = true"
        ["intro tbl idx a b h1 h2", "rw [allNodesWellFormedAux_add, h1, h2]; rfl"] ]
  let methodAllDecls : List LeanDecl :=
    if !needMethodAll then []
    else
      [ mkHelperThm "list_all_append_eq"
          "∀ {α : Type} {p : α → Bool} {xs ys : List α}, xs.all p = true → ys.all p = true → (xs ++ ys).all p = true"
          ["intro α p xs ys h1 h2", "rw [List.all_append, h1, h2]; rfl"] ]
  [listLengthAppendHelperDecl] ++ encodedBlobLenHelperDecls ++ allNodesDecls ++ methodAllDecls

def blobHelperLemmaDecls (needOffsetsHelpers : Bool) (haveBlobLenHelpers : Bool) :
    List LeanDecl :=
  let offsetDecls : List LeanDecl :=
    if !needOffsetsHelpers then []
    else
      (if haveBlobLenHelpers then [] else encodedBlobLenHelperDecls) ++
      [ mkHelperThm "codingNodeWordOffsetsAux_add"
          "∀ (tbl : CodingTable) (cur idx a b : Nat), codingNodeWordOffsetsAux tbl cur idx (a + b) = codingNodeWordOffsetsAux tbl cur idx a ++ codingNodeWordOffsetsAux tbl (encodedBlobLenAux tbl cur idx a) (idx + a) b"
          [ "intro tbl cur idx a b",
            "induction a generalizing cur idx with",
            "| zero => simp [codingNodeWordOffsetsAux, encodedBlobLenAux]",
            "| succ a ih =>",
            "  rw [Nat.succ_add, codingNodeWordOffsetsAux, codingNodeWordOffsetsAux, encodedBlobLenAux,",
            "      ih (cur + tbl.encodedNodeLen idx) (idx + 1), Nat.add_assoc, Nat.add_comm 1 a]; rfl" ],
        mkHelperThm "codingNodeWordOffsetsAux_add_eq"
          "∀ (tbl : CodingTable) (cur idx a b cur' : Nat) (os1 os2 : List Nat), codingNodeWordOffsetsAux tbl cur idx a = os1 → encodedBlobLenAux tbl cur idx a = cur' → codingNodeWordOffsetsAux tbl cur' (idx + a) b = os2 → codingNodeWordOffsetsAux tbl cur idx (a + b) = os1 ++ os2"
          ["intro tbl cur idx a b cur' os1 os2 h1 hcur h2", "rw [codingNodeWordOffsetsAux_add, h1, hcur, h2]"] ]
  let encodeDecls : List LeanDecl :=
    [ mkHelperThm "encodeCodingNodesAux_add"
        "∀ (tbl : CodingTable) (offsets : List Nat) (idx a b : Nat), encodeCodingNodesAux tbl offsets idx (a + b) = encodeCodingNodesAux tbl offsets idx a ++ encodeCodingNodesAux tbl offsets (idx + a) b"
        [ "intro tbl offsets idx a b",
          "induction a generalizing idx with",
          "| zero => simp [encodeCodingNodesAux]",
          "| succ a ih =>",
          "  rw [Nat.succ_add, encodeCodingNodesAux, encodeCodingNodesAux, ih (idx + 1),",
          "      Nat.add_assoc, Nat.add_comm 1 a, List.append_assoc]" ],
      mkHelperThm "encodeCodingNodesAux_add_eq"
        "∀ (tbl : CodingTable) (offsets : List Nat) (idx a b : Nat) (xs ys : CodingBlob), encodeCodingNodesAux tbl offsets idx a = xs → encodeCodingNodesAux tbl offsets (idx + a) b = ys → encodeCodingNodesAux tbl offsets idx (a + b) = xs ++ ys"
        ["intro tbl offsets idx a b xs ys h1 h2", "rw [encodeCodingNodesAux_add, h1, h2]"] ]
  offsetDecls ++ encodeDecls

def denoteHelperLemmaDecls : List LeanDecl :=
  [ LeanDecl.mkDef "denotesMethodSlice"
      (.match_ (.app (.proj (.ident "tbl") "denoteMethodList") [.ident "fuel", .ident "ms"])
        [ .mk "none" (.bool false),
          .mk "some ds" (.app (.ident "methodListWireShapeEquiv") [.ident "ds", .ident "exp"]) ])
      (isPrivate := true)
      (binders := [
        LeanBinder.explicit "tbl" (.ident "CodingTable"),
        LeanBinder.explicit "fuel" (.ident "Nat"),
        LeanBinder.explicit "ms" (.app (.ident "List") [.ident "CodingMethodEntry"]),
        LeanBinder.explicit "exp" (.app (.ident "List") [.ident "FidlMethod"]) ])
      (ty := some (.ident "Bool")),
    mkHelperThm "denotesMethods_eq_slice"
      "∀ (tbl : CodingTable) (fuel : Nat) (exp : List FidlMethod), tbl.denotesMethods fuel exp = denotesMethodSlice tbl fuel tbl.methods exp"
      ["intro tbl fuel exp", "rfl"],
    mkHelperThm "denoteMethodList_append"
      "∀ (tbl : CodingTable) (fuel : Nat) (ms1 ms2 : List CodingMethodEntry) (r1 r2 : List FidlMethod), tbl.denoteMethodList fuel ms1 = some r1 → tbl.denoteMethodList fuel ms2 = some r2 → tbl.denoteMethodList fuel (ms1 ++ ms2) = some (r1 ++ r2)"
      [ "intro tbl fuel ms1 ms2 r1 r2 h1 h2",
        "induction ms1 generalizing r1 with",
        "| nil => simp [CodingTable.denoteMethodList] at h1 ⊢; subst h1; exact h2",
        "| cons m rest ih =>",
        "  simp only [List.cons_append, CodingTable.denoteMethodList]",
        "  simp only [CodingTable.denoteMethodList] at h1",
        "  cases hm : tbl.denoteMethod fuel m with",
        "  | none => simp [hm] at h1",
        "  | some fm =>",
        "    cases hr : tbl.denoteMethodList fuel rest with",
        "    | none => simp [hm, hr] at h1",
        "    | some fms =>",
        "      simp [hm, hr] at h1; subst h1; rw [ih fms hr]; rfl" ],
    mkHelperThm "methodListWireShapeEquiv_append"
      "∀ (a1 a2 b1 b2 : List FidlMethod), methodListWireShapeEquiv a1 b1 = true → methodListWireShapeEquiv a2 b2 = true → methodListWireShapeEquiv (a1 ++ a2) (b1 ++ b2) = true"
      [ "intro a1 a2 b1 b2 h1 h2",
        "induction a1 generalizing b1 with",
        "| nil => cases b1 with | nil => exact h2 | cons _ _ => simp [methodListWireShapeEquiv] at h1",
        "| cons x xs ih =>",
        "  cases b1 with",
        "  | nil => simp [methodListWireShapeEquiv] at h1",
        "  | cons y ys =>",
        "    simp only [List.cons_append, methodListWireShapeEquiv, Bool.and_eq_true] at h1 ⊢",
        "    exact ⟨h1.1, ih ys h1.2⟩" ],
    mkHelperThm "denotesMethodSlice_append"
      "∀ (tbl : CodingTable) (fuel : Nat) (ms1 ms2 : List CodingMethodEntry) (exp1 exp2 : List FidlMethod), denotesMethodSlice tbl fuel ms1 exp1 = true → denotesMethodSlice tbl fuel ms2 exp2 = true → denotesMethodSlice tbl fuel (ms1 ++ ms2) (exp1 ++ exp2) = true"
      [ "intro tbl fuel ms1 ms2 exp1 exp2 h1 h2",
        "unfold denotesMethodSlice at h1 h2 ⊢",
        "cases hd1 : tbl.denoteMethodList fuel ms1 with",
        "| none => simp [hd1] at h1",
        "| some r1 =>",
        "  cases hd2 : tbl.denoteMethodList fuel ms2 with",
        "  | none => simp [hd2] at h2",
        "  | some r2 =>",
        "    simp [hd1] at h1; simp [hd2] at h2",
        "    rw [denoteMethodList_append tbl fuel ms1 ms2 r1 r2 hd1 hd2]",
        "    exact methodListWireShapeEquiv_append r1 r2 exp1 exp2 h1 h2" ] ]

/-! ### ChunkTree Proof Combiners -/

def buildLengthTreeProof (thmPfx : String) : ChunkTree (SliceChunk α) → (Nat × LeanTerm)
  | .leaf c => (c.count, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lLen, lPf) := buildLengthTreeProof thmPfx l
    let (rLen, rPf) := buildLengthTreeProof thmPfx r
    (lLen + rLen, .app (.ident "list_length_append_eq") [lPf, rPf])

def buildAllNodesWfTreeProof (thmPfx : String) :
    ChunkTree (SliceChunk α) → (Nat × Nat × LeanTerm)
  | .leaf c => (c.start, c.count, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lStart, lCount, lPf) := buildAllNodesWfTreeProof thmPfx l
    let (_, rCount, rPf) := buildAllNodesWfTreeProof thmPfx r
    (lStart, lCount + rCount,
      .app (.ident "allNodesWellFormedAux_add_eq")
        [.ident "codingTable", .nat lStart, .nat lCount, .nat rCount, lPf, rPf])

def buildListAllTreeProof (thmPfx : String) : ChunkTree (SliceChunk α) → LeanTerm
  | .leaf c => .ident s!"{thmPfx}_{c.chunkIdx}"
  | .node l r =>
    .app (.ident "list_all_append_eq")
      [buildListAllTreeProof thmPfx l, buildListAllTreeProof thmPfx r]

def buildBlobLenTreeProof (tbl : CodingTable) (thmPfx : String) (cur : Nat) :
    ChunkTree (SliceChunk α) → (Nat × Nat × Nat × LeanTerm)
  | .leaf c =>
    let endCur := encodedBlobLenAux tbl cur c.start c.count
    (c.start, c.count, endCur, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lStart, lCount, midCur, lPf) := buildBlobLenTreeProof tbl thmPfx cur l
    let (_, rCount, endCur, rPf) := buildBlobLenTreeProof tbl thmPfx midCur r
    (lStart, lCount + rCount, endCur,
      .app (.ident "encodedBlobLenAux_add_eq")
        [.ident "codingTable", .nat cur, .nat lStart, .nat lCount, .nat rCount,
         .nat midCur, .nat endCur, lPf, rPf])

def buildLeafFlagsTreeProof (thmPfx : String) :
    ChunkTree (SliceChunk Bool) → (Nat × Nat × LeanTerm × LeanTerm)
  | .leaf c => (c.start, c.count, .ident c.name, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lStart, lCount, lTerm, lPf) := buildLeafFlagsTreeProof thmPfx l
    let (_, rCount, rTerm, rPf) := buildLeafFlagsTreeProof thmPfx r
    (lStart, lCount + rCount, .binOp "++" lTerm rTerm,
      .app (.ident "precomputeLeafFlagsAux_add_eq")
        [.ident "codingTable", .nat lStart, .nat lCount, .nat rCount, lTerm, rTerm, lPf, rPf])

def buildSummariesTreeProof (fuel : Nat) (thmPfx : String) :
    ChunkTree (SliceChunk NodeInlineSummary) → (Nat × Nat × LeanTerm × LeanTerm)
  | .leaf c => (c.start, c.count, .ident c.name, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lStart, lCount, lTerm, lPf) := buildSummariesTreeProof fuel thmPfx l
    let (_, rCount, rTerm, rPf) := buildSummariesTreeProof fuel thmPfx r
    (lStart, lCount + rCount, .binOp "++" lTerm rTerm,
      .app (.ident "collectInlineSummariesAux_add")
        [.ident "codingTable", .ident "leafFlagsVal", .nat fuel, .nat lStart, .nat lCount,
         .nat rCount, lTerm, rTerm, lPf, rPf])

def buildPureInlineTreeProof (thmPfx : String) :
    ChunkTree (SliceChunk NodeInlineSummary) → (Bool × LeanTerm)
  | .leaf c => (allSummariesPureInline c.elems, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lb, lPf) := buildPureInlineTreeProof thmPfx l
    let (rb, rPf) := buildPureInlineTreeProof thmPfx r
    (lb && rb, .app (.ident "allSummariesPureInline_append_eq") [lPf, rPf])

def buildBaseFramesTreeProof (thmPfx : String) :
    ChunkTree (SliceChunk NodeInlineSummary) → LeanTerm
  | .leaf c => .ident s!"{thmPfx}_{c.chunkIdx}"
  | .node l r =>
    .app (.ident "summariesBaseFrames_append_eq")
      [buildBaseFramesTreeProof thmPfx l, buildBaseFramesTreeProof thmPfx r]

def buildReplicateZeroTreeProof (thmPfx : String) :
    ChunkTree (SliceChunk Nat) → (Nat × LeanTerm)
  | .leaf c => (c.count, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lCount, lPf) := buildReplicateZeroTreeProof thmPfx l
    let (rCount, rPf) := buildReplicateZeroTreeProof thmPfx r
    (lCount + rCount,
      .app (.ident "list_replicate_add_eq") [.nat 0, .nat lCount, .nat rCount, lPf, rPf])

def buildEvalLayerTreeProof (cur : Nat) (p1Name p2Name thmPfx : String) :
    ChunkTree (SliceChunk NodeInlineSummary) → LeanTerm
  | .leaf c => .ident s!"{thmPfx}_{c.chunkIdx}"
  | .node l r =>
    .app (.ident "evalSummaryLayerAux_append_eq")
      [.nat cur, .ident p1Name, .ident p2Name,
       buildEvalLayerTreeProof cur p1Name p2Name thmPfx l,
       buildEvalLayerTreeProof cur p1Name p2Name thmPfx r]

def buildNatListMaxTreeProof (thmPfx : String) (acc : Nat) :
    ChunkTree (SliceChunk Nat) → (Nat × LeanTerm)
  | .leaf c => (natListMax acc c.elems, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (mid, lPf) := buildNatListMaxTreeProof thmPfx acc l
    let (fin, rPf) := buildNatListMaxTreeProof thmPfx mid r
    (fin, .app (.ident "natListMax_append_eq") [.nat acc, lPf, rPf])

def buildOffsetsTreeProof (tbl : CodingTable) (offThmPfx lenThmPfx : String) (cur : Nat) :
    ChunkTree (SliceChunk Nat) → (Nat × Nat × Nat × LeanTerm × LeanTerm × LeanTerm)
  | .leaf c =>
    let endCur := encodedBlobLenAux tbl cur c.start c.count
    (c.start, c.count, endCur, .ident c.name,
      .ident s!"{lenThmPfx}_{c.chunkIdx}", .ident s!"{offThmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lStart, lCount, midCur, lTerm, lLenPf, lOffPf) :=
      buildOffsetsTreeProof tbl offThmPfx lenThmPfx cur l
    let (_, rCount, endCur, rTerm, rLenPf, rOffPf) :=
      buildOffsetsTreeProof tbl offThmPfx lenThmPfx midCur r
    let lenPf := .app (.ident "encodedBlobLenAux_add_eq")
      [.ident "codingTable", .nat cur, .nat lStart, .nat lCount, .nat rCount,
       .nat midCur, .nat endCur, lLenPf, rLenPf]
    let offPf := .app (.ident "codingNodeWordOffsetsAux_add_eq")
      [.ident "codingTable", .nat cur, .nat lStart, .nat lCount, .nat rCount,
       .nat midCur, lTerm, rTerm, lOffPf, lLenPf, rOffPf]
    (lStart, lCount + rCount, endCur, .binOp "++" lTerm rTerm, lenPf, offPf)

def buildEncodeBlobTreeProof (offsetsIdent thmPfx : String) :
    ChunkTree (SliceChunk CodingWord) → (Nat × Nat × LeanTerm × LeanTerm)
  | .leaf c => (c.start, c.count, .ident c.name, .ident s!"{thmPfx}_{c.chunkIdx}")
  | .node l r =>
    let (lStart, lCount, lTerm, lPf) := buildEncodeBlobTreeProof offsetsIdent thmPfx l
    let (_, rCount, rTerm, rPf) := buildEncodeBlobTreeProof offsetsIdent thmPfx r
    (lStart, lCount + rCount, .binOp "++" lTerm rTerm,
      .app (.ident "encodeCodingNodesAux_add_eq")
        [.ident "codingTable", .ident offsetsIdent, .nat lStart, .nat lCount, .nat rCount,
         lTerm, rTerm, lPf, rPf])

def buildDenoteTreeProof (fuel : Nat) (thmPfx : String) :
    ChunkTree (SliceChunk CodingMethodEntry × SliceChunk FidlMethod) →
      (LeanTerm × LeanTerm × LeanTerm)
  | .leaf (mc, ec) => (.ident mc.name, .ident ec.name, .ident s!"{thmPfx}_{mc.chunkIdx}")
  | .node l r =>
    let (lm, le, lPf) := buildDenoteTreeProof fuel thmPfx l
    let (rm, re, rPf) := buildDenoteTreeProof fuel thmPfx r
    (.binOp "++" lm rm, .binOp "++" le re,
      .app (.ident "denotesMethodSlice_append")
        [.ident "codingTable", .nat fuel, lm, rm, le, re, lPf, rPf])

theorem splitListChunks_small :
    splitListChunks 2 [1, 2, 3, 4, 5] = [[1, 2], [3, 4], [5]] := rfl

end FidlgenCurry.Codegen.CodingTable
