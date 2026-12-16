/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Pure.Bytes
public meta import Lean
public meta import ProofLib.Pure.Bytes

/-!
# Automatic `@[irreducible]` Struct Byte Packers (`ProofLib.ABI.StructPack`)

- **Layer / Role**: Untrusted ABI pure-byte automation (`ProofLib.ABI`, depends only on
  `ProofLib.Pure.Bytes` and `Lean`).
- **Purpose**: Eliminates boilerplate `length` / `readSlice` / `writeSlice` `@[simp]` lemma tables
  for multi-field C and Rust struct byte packers (`List (BitVec 8)`).
- **Entry points**:
  1. Attribute **`@[abi_struct_pack]`** on a byte-packer `def`:
     ```lean
     @[abi_struct_pack]
     def packWidget (a : BitVec 64) (b : BitVec 32) (c : BitVec 8) : List (BitVec 8) :=
       Arm64.leBytes64 a ++ Arm64.leBytes32 b ++ [c]
     ```
     or over a structure parameter:
     ```lean
     @[abi_struct_pack]
     def packWidgetHdr (h : WidgetHdr) : List (BitVec 8) :=
       Arm64.leBytes64 h.a ++ Arm64.leBytes32 h.b ++ List.replicate 4 0#8 ++ [h.c]
     ```
  2. Command **`[private] #abi_struct_pack <defName>`** after an existing packer definition.
- **Generated `@[simp]` theorems** (for packer `<name>`, all proved directly in the Lean kernel
  before marking `<name>` `@[irreducible]`):
  - `<name>_length`: `(<name> params...).length = <totalLen>`
  - `<name>_readSlice_<off>`: `Carbon.Pure.readSlice (<name> params...) <off> <w> = <chunk_i>`
    for each positive-width chunk at cumulative decimal byte offset `<off>`
  - `<name>_writeSlice_<off>`: `Carbon.Pure.writeSlice (<name> params...) <off> <patch> = <name> <updatedParams>`
    for each chunk encoding an independent curried parameter or non-dependent structure field
    projection (`leBytes{16,32,64,128}`, `bytesOfWordLE`, `bytesLE`, `[b]`, or nested fixed-width
    packers). Constant/padding chunks omit `_writeSlice_<off>` cleanly.
-/

public section

set_option autoImplicit false

namespace Carbon.StructPack

/-! ## 1. Direct Kernel Proof Combinators -/

theorem nat_le_of_ble {m n : Nat} (h : Nat.ble m n = true) : m ≤ n :=
  Nat.le_of_ble_eq_true h

theorem length_nil_bv8 : ([] : List (BitVec 8)).length = 0 := rfl

theorem length_singleton_bv8 (b : BitVec 8) : ([b] : List (BitVec 8)).length = 1 := rfl

theorem length_cons_eq {b : BitVec 8} {tl : List (BitVec 8)} {lt tot : Nat}
    (htl : tl.length = lt) (ht : lt + 1 = tot) :
    (b :: tl).length = tot := by
  rw [List.length_cons, htl, ht]

theorem length_replicate_bv8 (k : Nat) (v : BitVec 8) :
    (List.replicate k v).length = k :=
  List.length_replicate

theorem length_append_eq {a b : List (BitVec 8)} {la lb tot : Nat}
    (ha : a.length = la) (hb : b.length = lb) (ht : la + lb = tot) :
    (a ++ b).length = tot := by
  rw [List.length_append, ha, hb, ht]

theorem readSlice_append_left_eq {a b res : List (BitVec 8)} {la off len : Nat}
    (ha : a.length = la) (hle : off + len ≤ la)
    (hsub : Carbon.Pure.readSlice a off len = res) :
    Carbon.Pure.readSlice (a ++ b) off len = res := by
  rw [Carbon.Pure.readSlice_append_left (ha ▸ hle), hsub]

theorem readSlice_append_right_eq {a b res : List (BitVec 8)} {la off off' len : Nat}
    (ha : a.length = la) (hle : la ≤ off) (hsub_off : off - la = off')
    (hsub : Carbon.Pure.readSlice b off' len = res) :
    Carbon.Pure.readSlice (a ++ b) off len = res := by
  rw [Carbon.Pure.readSlice_append_right (ha ▸ hle), ha, hsub_off, hsub]

theorem writeSlice_zero_eq {a patch : List (BitVec 8)} {len : Nat}
    (ha : a.length = len) (hp : patch.length = len) :
    Carbon.Pure.writeSlice a 0 patch = patch := by
  unfold Carbon.Pure.writeSlice
  have hdrop : a.drop (0 + patch.length) = [] := by
    rw [Nat.zero_add, hp, ← ha, List.drop_length]
  rw [List.take_zero, List.nil_append, hdrop, List.append_nil]

theorem writeSlice_append_left_eq {a b patch a' : List (BitVec 8)} {la lp off : Nat}
    (ha : a.length = la) (hp : patch.length = lp) (hle : off + lp ≤ la)
    (hsub : Carbon.Pure.writeSlice a off patch = a') :
    Carbon.Pure.writeSlice (a ++ b) off patch = a' ++ b := by
  rw [Carbon.Pure.writeSlice_append_left (by rw [ha, hp]; exact hle), hsub]

theorem writeSlice_append_right_eq {a b patch b' : List (BitVec 8)} {la off off' : Nat}
    (ha : a.length = la) (hle : la ≤ off) (hsub_off : off - la = off')
    (hsub : Carbon.Pure.writeSlice b off' patch = b') :
    Carbon.Pure.writeSlice (a ++ b) off patch = a ++ b' := by
  rw [Carbon.Pure.writeSlice_append_right (ha ▸ hle), ha, hsub_off, hsub]

end Carbon.StructPack

end

@[expose] public meta section

namespace Carbon.StructPack

open Lean Meta Elab Command

/-! ## 2. `Expr` Constructors & Closed `Nat` Evaluation -/

/-- Canonical `Nat` numeral expression (`OfNat.ofNat Nat n (instOfNatNat n)`), matching
    user-written decimal/hex numerals structurally and pretty-printing cleanly as `n`. -/
def mkNatExpr (n : Nat) : Expr :=
  mkNatLit n

/-- `BitVec 8` type expression. -/
def bv8Ty : Expr := mkApp (mkConst ``BitVec) (mkNatExpr 8)

/-- `List (BitVec 8)` type expression. -/
def listBv8Ty : Expr := mkApp (mkConst ``List [Level.zero]) bv8Ty

/-- `([] : List (BitVec 8))` expression. -/
def nilBv8 : Expr := mkApp (mkConst ``List.nil [Level.zero]) bv8Ty

/-- `xs.length` expression for `xs : List (BitVec 8)`. -/
def mkLenExpr (xs : Expr) : Expr :=
  mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty xs

/-- `Eq.refl (n : Nat)` proof term. -/
def mkNatEqRefl (n : Nat) : Expr :=
  mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatExpr n)

/-- Kernel proof of `m ≤ n` for concrete `m ≤ n` using `Nat.ble`. -/
def mkNatLeProof (m n : Nat) : Expr :=
  mkApp3 (mkConst ``nat_le_of_ble) (mkNatExpr m) (mkNatExpr n)
    (mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Bool) (mkConst ``Bool.true))

/-- Evaluate a closed `Nat` expression to a concrete `Nat`, returning `none` if symbolic. -/
partial def evalNatClosed? (e : Expr) : MetaM (Option Nat) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if let some n := c.rawNatLit? then
    return some n
  if c.isConstOf ``Nat.zero then
    return some 0
  if c.isAppOfArity ``Nat.succ 1 then
    if let some k ← evalNatClosed? (c.getArg! 0) then
      return some (k + 1)
  if c.isAppOfArity ``OfNat.ofNat 3 then
    if let some n := (c.getArg! 1).cleanupAnnotations.rawNatLit? then
      return some n
  if c.isFVar then
    if let some val ← c.fvarId!.getValue? then
      return (← evalNatClosed? val)
  if !c.hasFVar && !c.hasMVar then
    let w ← withOptions (fun o => maxRecDepth.set o (Nat.max (maxRecDepth.get o) 65536)) (whnf c)
    if let some n := w.rawNatLit? then
      return some n
    if w.isConstOf ``Nat.zero then
      return some 0
    if w.isAppOfArity ``Nat.succ 1 then
      if let some k ← evalNatClosed? (w.getArg! 0) then
        return some (k + 1)
  return none

/-! ## 3. `++`-Tree Parsing & Chunk Width Proofs -/

/-- Parsed binary `++` tree of a struct packer body, caching every subtree's byte length and
    kernel proof `expr.length = width`. -/
inductive PackTree where
  | leaf (expr : Expr) (width : Nat) (hLen : Expr)
  | append (appPrefix : Expr) (fullExpr : Expr) (left right : PackTree) (width : Nat) (hLen : Expr)

/-- Underlying `List (BitVec 8)` expression of a `PackTree`. -/
def PackTree.expr : PackTree → Expr
  | .leaf e _ _ => e
  | .append _ e _ _ _ _ => e

/-- Statically known byte length of a `PackTree`. -/
def PackTree.width : PackTree → Nat
  | .leaf _ w _ => w
  | .append _ _ _ _ w _ => w

/-- Kernel proof of `t.expr.length = t.width`. -/
def PackTree.hLen : PackTree → Expr
  | .leaf _ _ h => h
  | .append _ _ _ _ _ h => h

/-- A leaf chunk with its cumulative byte offset from the start of the packed byte list. -/
structure LeafChunk where
  offset : Nat
  width  : Nat
  expr   : Expr
  hLen   : Expr

/-- Collect leaves of `t` in left-to-right order with cumulative byte offsets. -/
def PackTree.collectLeaves (t : PackTree) (baseOff : Nat := 0) (acc : Array LeafChunk := #[]) :
    Array LeafChunk :=
  match t with
  | .leaf e w h => acc.push { offset := baseOff, width := w, expr := e, hLen := h }
  | .append _ _ l r _ _ =>
    let acc' := l.collectLeaves baseOff acc
    r.collectLeaves (baseOff + l.width) acc'

/-- Try expanding a single-constructor structure `casesOn` or matcher applied to a local expression
    into projection applications (definitionally equal by structure eta). -/
def tryExpandStructCases? (e : Expr) : MetaM (Option Expr) := do
  let c := e.cleanupAnnotations
  let fn := c.getAppFn
  let args := c.getAppArgs
  let some fnName := fn.constName? | return none
  -- Unfold generated equation-compiler matcher helper (e.g. `packHdr.match_1`) first.
  if (← isMatcher fnName) then
    if let some (.defnInfo dval) := (← getEnv).find? fnName then
      let unfolded := (dval.value.instantiateLevelParams dval.levelParams fn.constLevels!).beta args
      if unfolded != c then
        return some unfolded
  -- Expand `<Struct>.casesOn (motive := ...) s (fun f0 ... fk => body)`.
  if let .str structName "casesOn" := fnName then
    let env ← getEnv
    if isStructure env structName then
      if let some sInfo := getStructureInfo? env structName then
        let ctorVal := getStructureCtor env structName
        -- `casesOn` args: `numParams` params, 1 motive, `major`, 1 minor (for single-ctor struct).
        let expectedArity := ctorVal.numParams + 3
        if args.size == expectedArity && sInfo.fieldNames.size == ctorVal.numFields then
          let typeParams := args.extract 0 ctorVal.numParams
          let major := args[ctorVal.numParams + 1]!
          let minor := args[ctorVal.numParams + 2]!
          let majorTy ← whnf (← inferType major)
          if majorTy.isAppOfArity structName ctorVal.numParams then
            let structLvls := majorTy.getAppFn.constLevels!
            let mut projs : Array Expr := #[]
            for idx in [:ctorVal.numFields] do
              let pExpr :=
                match sInfo.getProjFn? idx with
                | some projFn =>
                  if (env.find? projFn).isSome then
                    mkAppN (mkConst projFn structLvls) (typeParams.push major)
                  else
                    Expr.proj structName idx major
                | none => Expr.proj structName idx major
              projs := projs.push pExpr
            let candidate := (minor.beta projs).headBeta
            if (← isDefEq c candidate) then
              return some candidate
  return none

/-- Prove `(width, hLen : e.length = width)` for a non-`++` leaf chunk `e : List (BitVec 8)`.
    Handles standard little-endian encoders, byte literals, `List.replicate`, local length
    hypotheses, and general `@[simp]`-provable fixed-length expressions (including nested
    `@[abi_struct_pack]` packers). -/
partial def proveLeafLength? (e : Expr) (fuel : Nat := 32) : MetaM (Option (Nat × Expr)) := do
  if fuel == 0 then return none
  let c := (← instantiateMVars e).cleanupAnnotations
  if c.isAppOfArity ``Arm64.leBytes16 1 then
    return some (2, mkApp (mkConst ``Carbon.Pure.leBytes16_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes32 1 then
    return some (4, mkApp (mkConst ``Carbon.Pure.leBytes32_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.Obj.bytesOfWordLE 1 then
    return some (4, mkApp (mkConst ``Carbon.Pure.bytesOfWordLE_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes64 1 then
    return some (8, mkApp (mkConst ``Carbon.Pure.leBytes64_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.leBytes128 1 then
    return some (16, mkApp (mkConst ``Carbon.Pure.leBytes128_length) (c.getArg! 0))
  if c.isAppOfArity ``Arm64.Obj.bytesLE 2 then
    if let some n ← evalNatClosed? (c.getArg! 0) then
      let hRaw := mkApp2 (mkConst ``Carbon.Pure.bytesLE_length) (c.getArg! 0) (c.getArg! 1)
      let eqTy ← mkEq (mkLenExpr c) (mkNatExpr n)
      if (← isDefEq (← inferType hRaw) eqTy) then
        return some (n, ← mkExpectedTypeHint hRaw eqTy)
  if c.isAppOfArity ``List.nil 1 then
    return some (0, mkConst ``length_nil_bv8)
  if c.isAppOfArity ``List.cons 3 then
    let hd := c.getArg! 1
    let tl := (c.getArg! 2).cleanupAnnotations
    if tl.isAppOfArity ``List.nil 1 then
      return some (1, mkApp (mkConst ``length_singleton_bv8) hd)
    if let some (lt, htl) ← proveLeafLength? tl (fuel - 1) then
      let tot := lt + 1
      let hCons := mkAppN (mkConst ``length_cons_eq)
        #[hd, tl, mkNatExpr lt, mkNatExpr tot, htl, mkNatEqRefl tot]
      return some (tot, hCons)
  if c.isAppOfArity ``List.replicate 3 then
    let kExpr := c.getArg! 1
    let vExpr := c.getArg! 2
    if let some k ← evalNatClosed? kExpr then
      let hRep := mkApp2 (mkConst ``length_replicate_bv8) kExpr vExpr
      let eqTy ← mkEq (mkLenExpr c) (mkNatExpr k)
      if (← isDefEq (← inferType hRep) eqTy) then
        return some (k, ← mkExpectedTypeHint hRep eqTy)
  -- Local hypothesis `h : c.length = k`.
  for lDecl in (← getLCtx) do
    if !lDecl.isImplementationDetail then
      let dty := (← instantiateMVars lDecl.type).cleanupAnnotations
      if dty.isAppOfArity ``Eq 3 then
        let lhs := (dty.getArg! 1).cleanupAnnotations
        let rhs := (dty.getArg! 2).cleanupAnnotations
        if lhs.isAppOfArity ``List.length 2 && lhs.getArg! 1 == c then
          if let some k ← evalNatClosed? rhs then
            let eqTy ← mkEq (mkLenExpr c) (mkNatExpr k)
            if (← isDefEq dty eqTy) then
              return some (k, ← mkExpectedTypeHint lDecl.toExpr eqTy)
  -- General fallback: simplify `c.length` via `@[simp]` (handles nested `@[abi_struct_pack]`
  -- packers via `<subName>_length` and user `@[simp]` length lemmas).
  let lenExpr := mkLenExpr c
  let simpThms ← Lean.Meta.getSimpTheorems
  let congrThms ← Lean.Meta.getSimpCongrTheorems
  let simprocs ← Lean.Meta.Simp.getSimprocs
  let ctx ← Lean.Meta.Simp.mkContext {} #[simpThms] congrThms
  let (res, _) ← Lean.Meta.simp lenExpr ctx #[simprocs]
  if let some k ← evalNatClosed? res.expr then
    let hSimp ← res.getProof
    let hFin ←
      if res.expr == mkNatExpr k then
        pure hSimp
      else
        let eqTy ← mkEq lenExpr (mkNatExpr k)
        if (← isDefEq (← inferType hSimp) eqTy) then
          mkExpectedTypeHint hSimp eqTy
        else
          mkEqTrans hSimp (mkNatEqRefl k)
    return some (k, hFin)
  return none

/-- Recursively parse a struct packer body expression into a `PackTree`, failing with an
    actionable error on any chunk whose byte length is not statically known. -/
partial def parsePackTree (declName : Name) (e : Expr) (fuel : Nat := 256) : MetaM PackTree := do
  if fuel == 0 then
    throwError "`@[abi_struct_pack]` on `{declName}`: exceeded recursion depth while parsing `{e}`"
  let c := (← instantiateMVars e).cleanupAnnotations.headBeta
  -- Zeta-reduce local `let` bindings inside the packer body.
  if let .letE _ _ val body _ := c then
    return (← parsePackTree declName (body.instantiate1 val) (fuel - 1))
  -- Expand single-constructor structure destructuring (`let ⟨...⟩ := s` / `| ⟨...⟩ => ...`).
  if let some expanded ← tryExpandStructCases? c then
    return (← parsePackTree declName expanded (fuel - 1))
  -- Split binary `++` (`HAppend.hAppend` or `List.append`) while preserving exact parenthesization.
  let splitAppend? : Option (Expr × Expr × Expr) :=
    if c.isAppOfArity ``HAppend.hAppend 6 then
      some (mkApp4 c.getAppFn (c.getArg! 0) (c.getArg! 1) (c.getArg! 2) (c.getArg! 3),
        c.getArg! 4, c.getArg! 5)
    else if c.isAppOfArity ``List.append 3 then
      some (mkApp c.getAppFn (c.getArg! 0), c.getArg! 1, c.getArg! 2)
    else
      none
  if let some (appPrefix, a, b) := splitAppend? then
    let tl ← parsePackTree declName a (fuel - 1)
    let tr ← parsePackTree declName b (fuel - 1)
    let tot := tl.width + tr.width
    let rebuilt := mkApp2 appPrefix tl.expr tr.expr
    let hLen := mkAppN (mkConst ``length_append_eq)
      #[tl.expr, tr.expr, mkNatExpr tl.width, mkNatExpr tr.width, mkNatExpr tot,
        tl.hLen, tr.hLen, mkNatEqRefl tot]
    return .append appPrefix rebuilt tl tr tot hLen
  -- Leaf chunk.
  if let some (w, hLen) ← proveLeafLength? c then
    return .leaf c w hLen
  throwError
    "`@[abi_struct_pack]` on `{declName}`: chunk has unknown static byte length:\n  {c}\n\
     Hint: use fixed-width encoders (`Arm64.leBytes16`/`32`/`64`/`128`, `Arm64.Obj.bytesOfWordLE`, \
     `Arm64.Obj.bytesLE n`, `[b]`, `List.replicate k v`), a nested `@[abi_struct_pack]` packer, \
     a `@[simp]` lemma proving `(<chunk>).length = <lit>`, or an explicit length hypothesis."

/-! ## 4. Direct Tree Proof Builders for `readSlice` & `writeSlice` -/

/-- Build a direct kernel proof of `Carbon.Pure.readSlice t.expr off w = targetExpr`. -/
partial def proveReadSlice (t : PackTree) (off w : Nat) (targetExpr : Expr) : MetaM Expr := do
  match t with
  | .leaf e lw hLen =>
    unless off == 0 && lw == w do
      throwError "`@[abi_struct_pack]`: internal offset mismatch in `proveReadSlice` (off={off}, w={w}, leafW={lw})"
    return mkApp3 (mkConst ``Carbon.Pure.readSlice_zero_exact) e (mkNatExpr w) hLen
  | .append _ _ l r _ _ =>
    if off + w ≤ l.width then
      let hSub ← proveReadSlice l off w targetExpr
      return mkAppN (mkConst ``readSlice_append_left_eq)
        #[l.expr, r.expr, targetExpr, mkNatExpr l.width, mkNatExpr off, mkNatExpr w,
          l.hLen, mkNatLeProof (off + w) l.width, hSub]
    else if l.width ≤ off then
      let off' := off - l.width
      let hSub ← proveReadSlice r off' w targetExpr
      return mkAppN (mkConst ``readSlice_append_right_eq)
        #[l.expr, r.expr, targetExpr, mkNatExpr l.width, mkNatExpr off, mkNatExpr off', mkNatExpr w,
          l.hLen, mkNatLeProof l.width off, mkNatEqRefl off', hSub]
    else
      throwError "`@[abi_struct_pack]`: internal span mismatch in `proveReadSlice`"

/-- Build `(rebuiltExpr, hEq)` where `hEq : Carbon.Pure.writeSlice t.expr off patch = rebuiltExpr`. -/
partial def proveWriteSlice (t : PackTree) (off : Nat) (patch : Expr) (patchW : Nat)
    (hPatchLen : Expr) : MetaM (Expr × Expr) := do
  match t with
  | .leaf e lw hLen =>
    unless off == 0 && lw == patchW do
      throwError "`@[abi_struct_pack]`: internal offset mismatch in `proveWriteSlice` (off={off}, patchW={patchW}, leafW={lw})"
    let hEq := mkAppN (mkConst ``writeSlice_zero_eq) #[e, patch, mkNatExpr patchW, hLen, hPatchLen]
    return (patch, hEq)
  | .append appPrefix _ l r _ _ =>
    if off + patchW ≤ l.width then
      let (l', hSub) ← proveWriteSlice l off patch patchW hPatchLen
      let outExpr := mkApp2 appPrefix l' r.expr
      let hEq := mkAppN (mkConst ``writeSlice_append_left_eq)
        #[l.expr, r.expr, patch, l', mkNatExpr l.width, mkNatExpr patchW, mkNatExpr off,
          l.hLen, hPatchLen, mkNatLeProof (off + patchW) l.width, hSub]
      return (outExpr, hEq)
    else if l.width ≤ off then
      let off' := off - l.width
      let (r', hSub) ← proveWriteSlice r off' patch patchW hPatchLen
      let outExpr := mkApp2 appPrefix l.expr r'
      let hEq := mkAppN (mkConst ``writeSlice_append_right_eq)
        #[l.expr, r.expr, patch, r', mkNatExpr l.width, mkNatExpr off, mkNatExpr off',
          l.hLen, mkNatLeProof l.width off, mkNatEqRefl off', hSub]
      return (outExpr, hEq)
    else
      throwError "`@[abi_struct_pack]`: internal span mismatch in `proveWriteSlice`"

/-! ## 5. Updatable Field Recognition (Curried Parameters & Non-Dependent Structure Projections) -/

/-- Describes how to replace a chunk's encoded field value `inner` with a fresh value `v`. -/
structure ChunkWrapper where
  inner      : Expr
  mkPatch    : Expr → Expr
  mkPatchLen : Expr → MetaM (Option Expr)

/-- Match a leaf chunk against a known value-encoding wrapper (`leBytes*`, `bytesOfWordLE`,
    `bytesLE`, `[b]`, or a 1-arg fixed-width nested packer). -/
def extractChunkWrapper? (chunk : LeafChunk) : MetaM (Option ChunkWrapper) := do
  let c := chunk.expr.cleanupAnnotations
  if c.isAppOfArity ``Arm64.leBytes16 1 then
    return some {
      inner := c.getArg! 0
      mkPatch := fun v => mkApp (mkConst ``Arm64.leBytes16) v
      mkPatchLen := fun v => pure (some (mkApp (mkConst ``Carbon.Pure.leBytes16_length) v))
    }
  if c.isAppOfArity ``Arm64.leBytes32 1 then
    return some {
      inner := c.getArg! 0
      mkPatch := fun v => mkApp (mkConst ``Arm64.leBytes32) v
      mkPatchLen := fun v => pure (some (mkApp (mkConst ``Carbon.Pure.leBytes32_length) v))
    }
  if c.isAppOfArity ``Arm64.Obj.bytesOfWordLE 1 then
    return some {
      inner := c.getArg! 0
      mkPatch := fun v => mkApp (mkConst ``Arm64.Obj.bytesOfWordLE) v
      mkPatchLen := fun v => pure (some (mkApp (mkConst ``Carbon.Pure.bytesOfWordLE_length) v))
    }
  if c.isAppOfArity ``Arm64.leBytes64 1 then
    return some {
      inner := c.getArg! 0
      mkPatch := fun v => mkApp (mkConst ``Arm64.leBytes64) v
      mkPatchLen := fun v => pure (some (mkApp (mkConst ``Carbon.Pure.leBytes64_length) v))
    }
  if c.isAppOfArity ``Arm64.leBytes128 1 then
    return some {
      inner := c.getArg! 0
      mkPatch := fun v => mkApp (mkConst ``Arm64.leBytes128) v
      mkPatchLen := fun v => pure (some (mkApp (mkConst ``Carbon.Pure.leBytes128_length) v))
    }
  if c.isAppOfArity ``Arm64.Obj.bytesLE 2 then
    let nExpr := c.getArg! 0
    if (← evalNatClosed? nExpr).isSome then
      return some {
        inner := c.getArg! 1
        mkPatch := fun v => mkApp2 (mkConst ``Arm64.Obj.bytesLE) nExpr v
        mkPatchLen := fun v => do
          let hRaw := mkApp2 (mkConst ``Carbon.Pure.bytesLE_length) nExpr v
          let eqTy ← mkEq (mkLenExpr (mkApp2 (mkConst ``Arm64.Obj.bytesLE) nExpr v))
            (mkNatExpr chunk.width)
          if (← isDefEq (← inferType hRaw) eqTy) then
            return some (← mkExpectedTypeHint hRaw eqTy)
          return none
      }
  if c.isAppOfArity ``List.cons 3 then
    let tl := (c.getArg! 2).cleanupAnnotations
    if tl.isAppOfArity ``List.nil 1 then
      return some {
        inner := c.getArg! 1
        mkPatch := fun v => mkApp3 (mkConst ``List.cons [Level.zero]) bv8Ty v nilBv8
        mkPatchLen := fun v => pure (some (mkApp (mkConst ``length_singleton_bv8) v))
      }
  -- General fixed-length nested packer application `fn inner` (excluding `List.replicate`/`List.cons`).
  if let .app fn inner := c then
    let headName? := fn.getAppFn.constName?
    let excluded := headName? == some ``List.replicate || headName? == some ``List.cons
    if !excluded then
      return some {
        inner := inner
        mkPatch := fun v => mkApp fn v
        mkPatchLen := fun v => do
          match ← proveLeafLength? (mkApp fn v) with
          | some (w', hLen') =>
            if w' == chunk.width then return some hLen' else return none
          | none => return none
      }
  return none

/-- Describes how to update a packer's `paramIdx`-th parameter when replacing a target field
    expression with a fresh value `v : valType`. -/
structure TargetUpdate where
  paramIdx       : Nat
  valType        : Expr
  hintName       : Name
  mkUpdatedParam : Expr → MetaM Expr

/-- Check that field `fieldIdx` of structure constructor `ctorVal` (instantiated with `lvls` and
    `typeParams`) is not depended on by any subsequent constructor field or return type. -/
def isNonDependentStructField (ctorVal : ConstructorVal) (lvls : List Level)
    (typeParams : Array Expr) (fieldIdx : Nat) : MetaM Bool := do
  let mut ty := ctorVal.type.instantiateLevelParams ctorVal.levelParams lvls
  for p in typeParams do
    match ty with
    | .forallE _ _ body _ => ty := body.instantiate1 p
    | _ => return false
  for k in [:ctorVal.numFields] do
    match ty with
    | .forallE _ _ body _ =>
      if k == fieldIdx then
        return !body.hasLooseBVar 0
      -- Instantiate remaining binder with a dummy fvar/bvar check not needed since `k < fieldIdx`.
      -- Use `withLocalDeclD` recursively via a small loop if `k < fieldIdx`? Even simpler:
      -- `body.hasLooseBVar 0` only inspects the binder at `k == fieldIdx`, so any closed
      -- placeholder doesn't affect loose bvar indices for later binders!
      ty := body
    | _ => return false
  return false

/-- Extract `(structName, fieldIdx, structExpr)` if `e` is a kernel `.proj` or structure projection
    function application. -/
def asStructProjection? (e : Expr) : MetaM (Option (Name × Nat × Expr)) := do
  let c := e.cleanupAnnotations
  if let .proj structName idx structExpr := c then
    return some (structName, idx, structExpr)
  if let .const projFn _ := c.getAppFn then
    let env ← getEnv
    if let some projInfo := env.getProjectionFnInfo? projFn then
      if !projInfo.fromClass && c.getAppNumArgs == projInfo.numParams + 1 then
        if let some (.ctorInfo cval) := env.find? projInfo.ctorName then
          return some (cval.induct, projInfo.i, c.getAppArgs[projInfo.numParams]!)
  return none

/-- Match `e` against either a non-dependent curried parameter `params[j]` or an arbitrary chain
    of non-dependent structure field projections rooted at `params[j]`. -/
partial def matchTargetUpdate? (e : Expr) (params : Array Expr) : MetaM (Option TargetUpdate) := do
  let c := e.cleanupAnnotations
  -- Case 1: direct curried parameter `params[j]`.
  if let some j := params.findIdx? (· == c) then
    let fvarId := params[j]!.fvarId!
    -- Ensure no later parameter's type depends on `params[j]`.
    for k in [j + 1 : params.size] do
      if (← inferType params[k]!).containsFVar fvarId then
        return none
    let lDecl ← fvarId.getDecl
    return some {
      paramIdx := j
      valType := lDecl.type
      hintName := lDecl.userName
      mkUpdatedParam := fun v => pure v
    }
  -- Case 2: structure projection `s.field` (including nested/inherited projections).
  let some (structName, fieldIdx, structExpr) ← asStructProjection? c | return none
  let env ← getEnv
  unless isStructure env structName do return none
  let some sInfo := getStructureInfo? env structName | return none
  let ctorVal := getStructureCtor env structName
  unless fieldIdx < ctorVal.numFields && sInfo.fieldNames.size == ctorVal.numFields do
    return none
  let structTy ← whnf (← inferType structExpr)
  unless structTy.isAppOfArity structName ctorVal.numParams do return none
  let structLvls := structTy.getAppFn.constLevels!
  let typeParams := structTy.getAppArgs
  unless (← isNonDependentStructField ctorVal structLvls typeParams fieldIdx) do
    return none
  let some parentUpd ← matchTargetUpdate? structExpr params | return none
  let valType ← inferType c
  let fieldName := sInfo.fieldNames[fieldIdx]!
  let mkUpdatedStruct (v : Expr) : MetaM Expr := do
    let mut fieldArgs : Array Expr := #[]
    for idx in [:ctorVal.numFields] do
      if idx == fieldIdx then
        fieldArgs := fieldArgs.push v
      else
        let projExpr :=
          match sInfo.getProjFn? idx with
          | some projFn =>
            if (env.find? projFn).isSome then
              mkAppN (mkConst projFn structLvls) (typeParams.push structExpr)
            else
              Expr.proj structName idx structExpr
          | none => Expr.proj structName idx structExpr
        fieldArgs := fieldArgs.push projExpr
    let sUpdated := mkAppN (mkConst ctorVal.name structLvls) (typeParams ++ fieldArgs)
    parentUpd.mkUpdatedParam sUpdated
  return some {
    paramIdx := parentUpd.paramIdx
    valType := valType
    hintName := fieldName
    mkUpdatedParam := mkUpdatedStruct
  }

/-! ## 6. Core Derivation Driver (`deriveStructPack`) -/

/-- Walk a definition's `type` and `value` together, introducing all outer parameters into the
    local context (handling full, partial, and eta-contracted definitions) and passing
    `(params, retType, bodyExpr)` to `k`. -/
partial def withDefParams {α : Type} (ty val : Expr)
    (k : Array Expr → Expr → Expr → MetaM α) (params : Array Expr := #[]) : MetaM α := do
  let tyC := ty.cleanupAnnotations
  let valC := val.cleanupAnnotations
  match tyC, valC with
  | .forallE tName dom tBody bi, .lam vName _ vBody _ =>
    let rawName := if vName.isAnonymous then tName else vName
    let userName := if rawName.hasMacroScopes then rawName.eraseMacroScopes else rawName
    withLocalDecl userName bi dom fun x =>
      withDefParams (tBody.instantiate1 x) (vBody.instantiate1 x) k (params.push x)
  | .forallE tName dom tBody bi, _ =>
    let userName := if tName.hasMacroScopes then tName.eraseMacroScopes else tName
    withLocalDecl userName bi dom fun x =>
      withDefParams (tBody.instantiate1 x) (mkApp valC x).headBeta k (params.push x)
  | _, _ =>
    -- Reduce reducible aliases in case `tyC` is an `abbrev` for a function type.
    let tyW ← withReducible (whnf tyC)
    if tyW != tyC && tyW.isForall then
      withDefParams tyW valC k params
    else
      k params tyC valC

/-- Build a clean binder name `<stem>'` for a fresh updated field value. -/
def mkUpdatedBinderName (hint : Name) : Name :=
  match hint with
  | .str _ s => if s.isEmpty then `v else Name.mkSimple s!"{s}'"
  | _ => `v

/-- Kernel-check, add, and register a `@[simp]` theorem with appropriate `module` visibility. -/
def addPackSimpTheorem (baseUserName : Name) (levelParams : List Name)
    (thmType thmVal : Expr) (exportDecl : Bool) : CoreM Unit := do
  -- Validate `thmType` under target export visibility (ensuring public theorem signatures never
  -- reference private declarations), and validate `thmVal` under `withoutExporting` + full
  -- transparency (so proofs can unfold non-`@[expose]` or already-`@[irreducible]` packers).
  Lean.withExporting (isExporting := exportDecl) do
    MetaM.run' (check thmType)
  Lean.withoutExporting do
    MetaM.run' do
      withTransparency .all do
        check thmVal
        unless (← isDefEq (← inferType thmVal) thmType) do
          throwError "`@[abi_struct_pack]`: internal type mismatch while building `{baseUserName}`"
  let env ← getEnv
  let thmName := if exportDecl then baseUserName else Lean.mkPrivateName env baseUserName
  Lean.withExporting (isExporting := exportDecl) do
    addDecl (.thmDecl {
      name := thmName
      levelParams := levelParams
      type := thmType
      value := thmVal
    })
    enableRealizationsForConst thmName
    MetaM.run' do
      Lean.Meta.addSimpTheorem Lean.Meta.simpExtension thmName
        (post := true) (inv := false) (attrKind := .global) (prio := eval_prio default)

/-- Main driver shared by `@[abi_struct_pack]` and `#abi_struct_pack`:
    analyzes `declName`, synthesizes and registers `@[simp]` theorems `<name>_length`,
    `<name>_readSlice_<off>`, and `<name>_writeSlice_<off>`, and marks `declName`
    `@[irreducible]`. -/
def deriveStructPack (declName : Name) (exportDecl : Bool) : CoreM Unit := do
  -- Inspect `declName` under `withoutExporting` so non-`@[expose]` public definitions in the
  -- current module still expose their bodies for theorem synthesis.
  let cinfo? ← Lean.withoutExporting do
    return (← getEnv).find? declName
  let some cinfo := cinfo?
    | throwError "`@[abi_struct_pack]`: unknown declaration `{declName}`"
  let dval ← match cinfo with
    | .defnInfo dval => pure dval
    | _ =>
      throwError
        "`@[abi_struct_pack]`: `{declName}` is not a `def` returning `List (BitVec 8)` \
         (definitions without an accessible body require `@[expose]` if imported from another module)"
  -- Base user-facing name stem (strips `_private.<Mod>.0.` prefix for private packers).
  let baseStem : Name := (Lean.privateToUserName? declName).getD declName
  let env ← getEnv
  let lenUserName := baseStem.appendAfter "_length"
  let lenTargetName := if exportDecl then lenUserName else Lean.mkPrivateName env lenUserName
  if env.contains lenTargetName then
    throwError
      "`@[abi_struct_pack]` / `#abi_struct_pack`: `{lenUserName}` is already declared \
       (was `@[abi_struct_pack]` already applied to `{declName}`?)"
  let levelParams := dval.levelParams
  let packerConst := mkConst declName (levelParams.map Level.param)
  -- Synthesize all theorem `(userName, type, value)` triples BEFORE marking `declName` irreducible.
  let generated : Array (Name × Expr × Expr) ← Lean.withoutExporting do
    MetaM.run' do
      withDefParams dval.type dval.value fun params retTy bodyExpr => do
        -- 1. Validate return type is `List (BitVec 8)`.
        unless (← isDefEq retTy listBv8Ty) do
          throwError
            "`@[abi_struct_pack]` on `{declName}`: return type must be `List (BitVec 8)`, got:\n  {retTy}"
        -- 2. Parse the `++` spine into a `PackTree` with statically known byte widths.
        let tree ← parsePackTree declName bodyExpr
        let packerApp := mkAppN packerConst params
        -- Verify `packerApp =?= tree.expr` under full transparency (handles `let` / `casesOn`).
        let defEqOk ← withTransparency .all (isDefEq packerApp tree.expr)
        unless defEqOk do
          throwError
            "`@[abi_struct_pack]` on `{declName}`: parsed body is not definitionally equal to `{packerApp}`"
        let mut out : Array (Name × Expr × Expr) := #[]
        -- 3. `<name>_length`: `(packerApp).length = totalLen`.
        let lenTy ← mkForallFVars params (← mkEq (mkLenExpr packerApp) (mkNatExpr tree.width))
        let lenVal ← mkLambdaFVars params tree.hLen
        out := out.push (baseStem.appendAfter "_length", lenTy, lenVal)
        -- 4. Per-chunk `<name>_readSlice_<off>` and `<name>_writeSlice_<off>`.
        let leaves := tree.collectLeaves
        for chunk in leaves do
          if chunk.width == 0 then
            continue
          -- 4a. `<name>_readSlice_<off>`.
          let rsLhs := mkApp3 (mkConst ``Carbon.Pure.readSlice)
            packerApp (mkNatExpr chunk.offset) (mkNatExpr chunk.width)
          let rsTy ← mkForallFVars params (← mkEq rsLhs chunk.expr)
          let rsBody ← proveReadSlice tree chunk.offset chunk.width chunk.expr
          let rsVal ← mkLambdaFVars params rsBody
          out := out.push (baseStem.appendAfter s!"_readSlice_{chunk.offset}", rsTy, rsVal)
          -- 4b. `<name>_writeSlice_<off>` (when chunk encodes an independent param / struct field).
          if let some wrapper ← extractChunkWrapper? chunk then
            if let some target ← matchTargetUpdate? wrapper.inner params then
              let vName := mkUpdatedBinderName target.hintName
              let wsOpt ← withLocalDeclD vName target.valType fun v => do
                let patchExpr := wrapper.mkPatch v
                let some hPatchLen ← wrapper.mkPatchLen v | return none
                let updatedParam ← target.mkUpdatedParam v
                unless (← isTypeCorrect updatedParam) do
                  return none
                let updatedParams := params.set! target.paramIdx updatedParam
                let rhsApp := mkAppN packerConst updatedParams
                unless (← isTypeCorrect rhsApp) do
                  return none
                let (rebuiltBody, wsBodyPrf) ←
                  proveWriteSlice tree chunk.offset patchExpr chunk.width hPatchLen
                -- Soundness & definitional equality check: verifies no other chunk mentions
                -- the updated field/parameter and the kernel accepts the direct proof term.
                let rhsOk ← withTransparency .all (isDefEq rebuiltBody rhsApp)
                unless rhsOk do
                  return none
                let wsLhs := mkApp3 (mkConst ``Carbon.Pure.writeSlice)
                  packerApp (mkNatExpr chunk.offset) patchExpr
                let allParams := params.push v
                let wsTy ← mkForallFVars allParams (← mkEq wsLhs rhsApp)
                let wsVal ← mkLambdaFVars allParams wsBodyPrf
                return some (wsTy, wsVal)
              if let some (wsTy, wsVal) := wsOpt then
                out := out.push (baseStem.appendAfter s!"_writeSlice_{chunk.offset}", wsTy, wsVal)
        return out
  -- Register all synthesized `@[simp]` theorems in the Lean environment.
  for (thmUserName, thmTy, thmVal) in generated do
    addPackSimpTheorem thmUserName levelParams thmTy thmVal exportDecl
  -- Mark the packer `@[irreducible]` so `simp` / `sym_step` never WHNF-expand its `++` spine.
  Lean.withExporting (isExporting := exportDecl) do
    Lean.setIrreducibleAttribute declName

/-! ## 7. `@[abi_struct_pack]` Attribute & `#abi_struct_pack` Command -/

/-- `@[abi_struct_pack]` marks a fixed-width `List (BitVec 8)` struct byte packer `@[irreducible]`
    after automatically proving and registering `@[simp]` theorems for its `.length`,
    `Carbon.Pure.readSlice` at every chunk offset (`<name>_readSlice_<off>`), and
    `Carbon.Pure.writeSlice` field updaters (`<name>_writeSlice_<off>`).

    - Works on curried parameters, structure parameters (emitting `{ s with field := v }` updaters
      for non-dependent fields), padding/constant chunks (`List.replicate k v`), and nested
      `@[abi_struct_pack]` packers.
    - Must have global visibility (never `local` or `scoped`). -/
syntax (name := abiStructPackAttr) "abi_struct_pack" : attr

initialize registerBuiltinAttribute {
  name := `abiStructPackAttr
  descr := "Synthesize @[simp] length/readSlice/writeSlice lemmas for a struct byte packer and mark it @[irreducible]"
  applicationTime := .afterTypeChecking
  add := fun declName stx attrKind => do
    unless attrKind == .global do
      throwError "`@[abi_struct_pack]` must have global visibility (omit `local` / `scoped`)"
    match stx with
    | `(attr| abi_struct_pack) =>
      let exportDecl := !Lean.isPrivateName declName
      deriveStructPack declName exportDecl
    | _ =>
      throwError "invalid `@[abi_struct_pack]` syntax; expected `@[abi_struct_pack]`"
}

/-- `[private] #abi_struct_pack <defName>` synthesizes and registers `@[simp]` theorems
    `<name>_length`, `<name>_readSlice_<off>`, and `<name>_writeSlice_<off>` for an existing
    fixed-width `List (BitVec 8)` struct byte packer `<defName>`, and marks `<defName>`
    `@[irreducible]`.

    Honors the surrounding `public section` / `private` visibility (and always emits private
    theorems when `<defName>` itself is `private`). -/
syntax (name := abiStructPackCmd)
  ("private" ppSpace)? "#abi_struct_pack" ppSpace ident : command

/-- Command elaborator for `#abi_struct_pack`. -/
@[command_elab abiStructPackCmd]
def elabAbiStructPackCmd : CommandElab := fun stx => do
  match stx with
  | `(command| $[private%$privTk?]? #abi_struct_pack $id:ident) =>
    let isPriv := privTk?.isSome
    let declName ← liftCoreM (realizeGlobalConstNoOverloadWithInfo id)
    let scope ← getScope
    let exportDecl := scope.isPublic && !isPriv && !Lean.isPrivateName declName
    liftCoreM (deriveStructPack declName exportDecl)
  | _ => throwUnsupportedSyntax

end Carbon.StructPack

end
