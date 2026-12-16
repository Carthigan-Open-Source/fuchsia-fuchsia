/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Pure.Bytes
public import ProofLib.Logic.ABI
public import ProofLib.Sep.Tactics
public meta import Lean
public meta import ProofLib.Pure.Bytes
public meta import ProofLib.Logic.ABI
public meta import ProofLib.Sep.Tactics

/-!
# Prologue Save Areas & Multi-Slot Stack Frame Tactics (`ProofLib.Sep.StackFrame`)

Provides the `@[expose]` callee-saved register save-area combinators (`CalleeSavedBytes`,
`CalleeSavedAt`) that step directly under `LDP`/`STP` and `sym_stack_free`, per-slot conversion
lemmas, and the declarative multi-slot `stack_frame split` / `stack_frame join` tactic over
`Reaches` and `Entails` goals.
-/

public section

namespace Carbon

/-! ## `CalleeSavedBytes` & `CalleeSavedAt` Prologue/Epilogue Combinators -/

/-- Right-associated concatenation of 64-bit little-endian register values (`[]` when empty,
    `Arm64.leBytes64 v` on a singleton, avoiding any trailing `++ []`). -/
@[expose] def CalleeSavedBytes : List (BitVec 64) → List (BitVec 8)
  | [] => []
  | [v] => Arm64.leBytes64 v
  | v :: vs => Arm64.leBytes64 v ++ CalleeSavedBytes vs

/-- Exclusive stack ownership of `vals.length` contiguous 64-bit callee-saved register slots at
    `base`. Defined as an `abbrev` so `STP`/`LDP` steppers, `sep_frame`, and stack-freeing tactics
    see the underlying right-associated `Arm64.leBytes64` byte chain directly. -/
abbrev CalleeSavedAt (base : BitVec 64) (vals : List (BitVec 64)) : SepProp :=
  ptsTo base .full (CalleeSavedBytes vals)

/-- Per-slot `ptsToU64` view of a callee-saved register save area starting at `base`. -/
def CalleeSavedSlots (base : BitVec 64) : List (BitVec 64) → SepProp
  | [] => emp
  | v :: vs => ptsToU64 base .full v ∗ CalleeSavedSlots (base + 8#64) vs

/-- Empty callee-saved register list encodes to the empty byte list `[]`. -/
@[simp]
theorem CalleeSavedBytes_nil : CalleeSavedBytes [] = [] := rfl

/-- Single callee-saved register `[v]` encodes directly as `Arm64.leBytes64 v`. -/
@[simp]
theorem CalleeSavedBytes_singleton (v : BitVec 64) :
    CalleeSavedBytes [v] = Arm64.leBytes64 v := rfl

/-- Two callee-saved registers `[v0, v1]` (e.g. `STP` pair) encode as `leBytes64 v0 ++ leBytes64 v1`. -/
theorem CalleeSavedBytes_pair (v0 v1 : BitVec 64) :
    CalleeSavedBytes [v0, v1] = Arm64.leBytes64 v0 ++ Arm64.leBytes64 v1 := rfl

/-- Unfold `CalleeSavedBytes (v :: vs)` into `Arm64.leBytes64 v ++ CalleeSavedBytes vs`. -/
theorem CalleeSavedBytes_cons (v : BitVec 64) (vs : List (BitVec 64)) :
    CalleeSavedBytes (v :: vs) = Arm64.leBytes64 v ++ CalleeSavedBytes vs := by
  cases vs with
  | nil => simp [CalleeSavedBytes]
  | cons w ws => rfl

/-- Express `CalleeSavedBytes vals` as `vals.flatMap Arm64.leBytes64`. -/
theorem CalleeSavedBytes_eq_flatMap (vals : List (BitVec 64)) :
    CalleeSavedBytes vals = vals.flatMap Arm64.leBytes64 := by
  induction vals with
  | nil => rfl
  | cons v vs ih =>
    rw [CalleeSavedBytes_cons, List.flatMap_cons, ih]

/-- `CalleeSavedBytes` distributes over list concatenation `xs ++ ys`. -/
theorem CalleeSavedBytes_append (xs ys : List (BitVec 64)) :
    CalleeSavedBytes (xs ++ ys) = CalleeSavedBytes xs ++ CalleeSavedBytes ys := by
  rw [CalleeSavedBytes_eq_flatMap, CalleeSavedBytes_eq_flatMap, CalleeSavedBytes_eq_flatMap,
      List.flatMap_append]

/-- Byte length of `CalleeSavedBytes vals` is `8 * vals.length` (8 bytes per 64-bit register slot). -/
@[simp]
theorem CalleeSavedBytes_length (vals : List (BitVec 64)) :
    (CalleeSavedBytes vals).length = 8 * vals.length := by
  induction vals with
  | nil => rfl
  | cons v vs ih =>
    rw [CalleeSavedBytes_cons, List.length_append, Carbon.Pure.leBytes64_length, ih,
        List.length_cons, Nat.mul_add, Nat.mul_one, Nat.add_comm]

/-- Empty callee-saved register save area `CalleeSavedAt base []` equals `emp`. -/
@[simp]
theorem CalleeSavedAt_nil (base : BitVec 64) :
    CalleeSavedAt base [] = emp := by
  unfold CalleeSavedAt CalleeSavedBytes
  exact ptsTo_nil base .full

/-- Single-register `CalleeSavedAt base [v]` equals `ptsToU64 base .full v`. -/
theorem CalleeSavedAt_singleton (base : BitVec 64) (v : BitVec 64) :
    CalleeSavedAt base [v] = ptsToU64 base .full v := rfl

/-- Split a two-register `CalleeSavedAt base [v0, v1]` save area into two adjacent `ptsToU64` slots. -/
theorem CalleeSavedAt_pair {base : BitVec 64} {v0 v1 : BitVec 64} :
    CalleeSavedAt base [v0, v1] =
      (ptsToU64 base .full v0 ∗ ptsToU64 (base + 8#64) .full v1) := by
  unfold CalleeSavedAt ptsToU64
  rw [CalleeSavedBytes_pair]
  have h16 : (Arm64.leBytes64 v0).length + (Arm64.leBytes64 v1).length ≤ 2 ^ 64 := by
    rw [Carbon.Pure.leBytes64_length, Carbon.Pure.leBytes64_length]
    decide
  rw [ptsTo_append h16, Carbon.Pure.leBytes64_length]

/-- Split the leading 64-bit register slot off `CalleeSavedAt base (v :: vs)` as `ptsToU64 base .full v`. -/
theorem CalleeSavedAt_cons {base : BitVec 64} {v : BitVec 64} {vs : List (BitVec 64)}
    (h264 : 8 * (vs.length + 1) ≤ 2 ^ 64) :
    CalleeSavedAt base (v :: vs) =
      (ptsToU64 base .full v ∗ CalleeSavedAt (base + 8#64) vs) := by
  unfold CalleeSavedAt ptsToU64
  rw [CalleeSavedBytes_cons]
  have hlen : (Arm64.leBytes64 v).length + (CalleeSavedBytes vs).length ≤ 2 ^ 64 := by
    rw [Carbon.Pure.leBytes64_length, CalleeSavedBytes_length]
    omega
  rw [ptsTo_append hlen, Carbon.Pure.leBytes64_length]

/-- Split `CalleeSavedAt base (xs ++ ys)` into adjacent `CalleeSavedAt` regions for `xs` and `ys`. -/
theorem CalleeSavedAt_append {base : BitVec 64} {xs ys : List (BitVec 64)}
    (h264 : 8 * (xs.length + ys.length) ≤ 2 ^ 64) :
    CalleeSavedAt base (xs ++ ys) =
      (CalleeSavedAt base xs ∗ CalleeSavedAt (base + BitVec.ofNat 64 (8 * xs.length)) ys) := by
  unfold CalleeSavedAt
  rw [CalleeSavedBytes_append]
  have hlen : (CalleeSavedBytes xs).length + (CalleeSavedBytes ys).length ≤ 2 ^ 64 := by
    rw [CalleeSavedBytes_length, CalleeSavedBytes_length]
    omega
  rw [ptsTo_append hlen, CalleeSavedBytes_length]

/-- Equate contiguous `CalleeSavedAt base vals` with per-slot `CalleeSavedSlots base vals` under the address-space bound. -/
theorem CalleeSavedAt_eq_slots {base : BitVec 64} {vals : List (BitVec 64)}
    (h264 : 8 * vals.length ≤ 2 ^ 64) :
    CalleeSavedAt base vals = CalleeSavedSlots base vals := by
  induction vals generalizing base with
  | nil =>
    simp [CalleeSavedSlots]
  | cons v vs ih =>
    simp only [List.length_cons] at h264
    have hsub : 8 * vs.length ≤ 2 ^ 64 := by omega
    rw [CalleeSavedAt_cons h264, CalleeSavedSlots, ih hsub]

/-- Unfold `CalleeSavedAt base vals` into per-slot `CalleeSavedSlots base vals` without an explicit length bound. -/
theorem CalleeSavedAt_entails_slots (base : BitVec 64) (vals : List (BitVec 64)) :
    CalleeSavedAt base vals ⊢ CalleeSavedSlots base vals := by
  unfold CalleeSavedAt
  refine Entails.trans (assert_pure_left (ptsTo_length_le base .full (CalleeSavedBytes vals))) ?_
  rw [pure_sepConj_left_iff]
  intro h264
  rw [CalleeSavedBytes_length] at h264
  change CalleeSavedAt base vals ⊢ CalleeSavedSlots base vals
  rw [CalleeSavedAt_eq_slots h264]
  exact Entails.rfl

/-- Reclaim a `CalleeSavedAt` register save area as uninitialized stack memory `ptsToUninit` via basic update `|==>`. -/
theorem CalleeSavedAt_to_ptsToUninit (base : BitVec 64) (vals : List (BitVec 64)) :
    CalleeSavedAt base vals ⊢ |==> ptsToUninit base (8 * vals.length) := by
  unfold CalleeSavedAt
  rw [← CalleeSavedBytes_length vals]
  exact ptsTo_uninit_of_full base (CalleeSavedBytes vals)

/-! ## Multi-Slot `ptsToUninit` Splitting & Joining Kernel Lemmas -/

/-- Split the leading `sz`-byte slot off `ptsToUninit base cap` (`sz ≤ cap`) without requiring a
    separate `cap ≤ 2 ^ 64` assumption in entailments/updates, and as an exact equality whenever
    `ptsToUninit base cap` is valid! -/
theorem stackFrame_split_step {base nextAddr : BitVec 64} {sz cap rem : Nat}
    (hle : sz ≤ cap)
    (hrem : cap - sz = rem)
    (hnext : base + BitVec.ofNat 64 sz = nextAddr) :
    ptsToUninit base cap ⊢ (ptsToUninit base sz ∗ ptsToUninit nextAddr rem) := by
  subst hrem; subst hnext
  refine Entails.trans (assert_pure_left (ptsToUninit_length_le base cap)) ?_
  rw [pure_sepConj_left_iff]
  intro h264
  have hadd : sz + (cap - sz) = cap := Nat.add_sub_of_le hle
  have hbound : sz + (cap - sz) ≤ 2 ^ 64 := by omega
  conv => lhs; rw [← hadd]
  rw [ptsToUninit_add hbound]
  exact Entails.rfl

/-- Rewrite `ptsToUninit base cap` to `ptsToUninit base sz` when a stack frame split consumes the exact remaining capacity. -/
theorem stackFrame_split_exact {base : BitVec 64} {sz cap : Nat}
    (heq : sz = cap) :
    ptsToUninit base cap = ptsToUninit base sz := by
  rw [heq]

/-- Split `ptsToUninit base cap` into `ptsToUninit base sz ∗ ptsToUninit nextAddr rem` as an exact `SepProp` equality. -/
theorem stackFrame_split_step_eq {base nextAddr : BitVec 64} {sz cap rem : Nat}
    (hle : sz ≤ cap)
    (hrem : cap - sz = rem)
    (h264 : cap ≤ 2 ^ 64)
    (hnext : base + BitVec.ofNat 64 sz = nextAddr) :
    ptsToUninit base cap = (ptsToUninit base sz ∗ ptsToUninit nextAddr rem) := by
  subst hrem; subst hnext
  have hadd : sz + (cap - sz) = cap := Nat.add_sub_of_le hle
  have hbound : sz + (cap - sz) ≤ 2 ^ 64 := by omega
  conv => lhs; rw [← hadd]
  exact ptsToUninit_add hbound

/-- Join two adjacent uninitialized stack slots `ptsToUninit base m` and `ptsToUninit addr2 n` into one `ptsToUninit base outSz`. -/
theorem stackFrame_join_uninit_pair {base addr2 : BitVec 64} {m n outSz : Nat}
    (haddr : addr2 = base + BitVec.ofNat 64 m)
    (hout : m + n = outSz)
    (h264 : outSz ≤ 2 ^ 64) :
    (ptsToUninit base m ∗ ptsToUninit addr2 n) = ptsToUninit base outSz := by
  subst haddr; subst hout
  exact (ptsToUninit_add h264).symm

/-- Reclaim an exclusive `ptsTo addr .full bs` stack slot of known length `len` as `ptsToUninit addr len` via `|==>`. -/
theorem stackFrame_ptsTo_to_uninit_len {addr : BitVec 64} {bs : List (BitVec 8)} {len : Nat}
    (hlen : bs.length = len) :
    ptsTo addr .full bs ⊢ |==> ptsToUninit addr len := by
  subst hlen
  exact ptsTo_uninit_of_full addr bs

/-- Reclaim a `CalleeSavedAt addr vals` save area of byte length `len` as `ptsToUninit addr len` via `|==>`. -/
theorem stackFrame_calleeSaved_to_uninit_len {addr : BitVec 64} {vals : List (BitVec 64)} {len : Nat}
    (hlen : (CalleeSavedBytes vals).length = len) :
    CalleeSavedAt addr vals ⊢ |==> ptsToUninit addr len :=
  stackFrame_ptsTo_to_uninit_len hlen

/-- Simplify stack-slot address `(sp - frame) + off` to `sp - (frame - off)` when `off ≤ frame`. -/
theorem stackFrame_addr_sub_add_cancel {sp : BitVec 64} {frame off rem : Nat}
    (hle : off ≤ frame) (hrem : frame - off = rem) :
    (sp - BitVec.ofNat 64 frame) + BitVec.ofNat 64 off = sp - BitVec.ofNat 64 rem := by
  subst hrem
  have hf : frame = off + (frame - off) := (Nat.add_sub_of_le hle).symm
  conv => lhs; arg 1; arg 2; rw [hf, BitVec.ofNat_add]
  have h1 : (((sp - (BitVec.ofNat 64 off + BitVec.ofNat 64 (frame - off))) +
      BitVec.ofNat 64 off) + BitVec.ofNat 64 (frame - off)) = sp := by
    rw [BitVec.add_assoc, BitVec.sub_add_cancel]
  have h2 := congrArg (· - BitVec.ofNat 64 (frame - off)) h1
  simpa only [BitVec.add_sub_cancel] using h2

/-- Rewrite stack address `a` as `a + 0` when matching zero-offset stack slots. -/
theorem stackFrame_addr_zero (a : BitVec 64) : a = a + BitVec.ofNat 64 0 :=
  (BitVec.add_zero a).symm

/-- Simplify zero-offset stack address `a + 0` back to `a`. -/
theorem stackFrame_addr_zero_fwd (a : BitVec 64) : a + BitVec.ofNat 64 0 = a :=
  BitVec.add_zero a

/-- Advance a stack slot cursor `(root + k) + sz` to `root + sum` when `k + sz = sum`. -/
theorem stackFrame_next_addr (root : BitVec 64) (k sz sum : Nat) (h : k + sz = sum) :
    (root + BitVec.ofNat 64 k) + BitVec.ofNat 64 sz = root + BitVec.ofNat 64 sum := by
  subst h
  rw [BitVec.add_assoc, ← BitVec.ofNat_add]

end Carbon

end

/-! ## `MetaM` Engines & Interactive Tactic (`stack_frame split` / `stack_frame join`) -/

@[expose] public meta section

namespace Carbon.StackFrameImpl

open Arm64 Lean Meta Elab Tactic

def bv8Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 8)
def bv64Ty : Expr := mkApp (mkConst ``BitVec) (mkNatLit 64)

partial def evalNatClosed? (e : Expr) : MetaM (Option Nat) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if let some n := SepTacImpl.asNatLitVal? c then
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
  return none

def getGoalSpatialPre? (goalTy : Expr) : Option Expr :=
  let c := goalTy.cleanupAnnotations
  if c.isAppOfArity ``Reaches 4 then
    some (c.getArg! 2)
  else if c.isAppOfArity ``Entails 2 then
    some (c.getArg! 0)
  else if c.isAppOfArity ``Eq 3 && (c.getArg! 0).cleanupAnnotations.isConstOf ``SepProp then
    some (c.getArg! 1)
  else
    none

def isEqSepPropGoal (goalTy : Expr) : Bool :=
  let c := goalTy.cleanupAnnotations
  c.isAppOfArity ``Eq 3 && (c.getArg! 0).cleanupAnnotations.isConstOf ``SepProp

def supportsBupdUpdate (goalTy : Expr) : Bool :=
  let c := goalTy.cleanupAnnotations
  if c.isAppOfArity ``Reaches 4 then true
  else if c.isAppOfArity ``Entails 2 then
    let rhs := (c.getArg! 1).cleanupAnnotations
    rhs.isAppOfArity ``bupd 1 || rhs.isAppOfArity ``ExecAt 2
  else false

partial def countConcreteListSpine? (xs : Expr) : Option Nat :=
  let c := xs.cleanupAnnotations
  if c.isAppOfArity ``List.nil 1 then
    some 0
  else if c.isAppOfArity ``List.cons 3 then
    (countConcreteListSpine? (c.getArg! 2)).map (· + 1)
  else
    none

/-- Prove `(len, hLen : bs.length = len)` for stack byte chunks (`leBytes*`, `CalleeSavedBytes`, `++`). -/
partial def proveStackBytesLen? (bs : Expr) (fuel : Nat := 32) :
    MetaM (Option (Nat × Expr)) := do
  if fuel == 0 then return none
  let c := (← instantiateMVars bs).cleanupAnnotations
  if c.isAppOfArity ``List.nil 1 then
    return some (0, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit 0))
  if c.isAppOfArity ``List.cons 3 then
    let hd := c.getArg! 1
    let tl := c.getArg! 2
    if let some (tlLen, hTl) ← proveStackBytesLen? tl (fuel - 1) then
      let outLen := tlLen + 1
      let hCons := mkApp3 (mkConst ``List.length_cons [Level.zero]) bv8Ty hd tl
      let fSucc ← withLocalDeclD `n (mkConst ``Nat) fun n => do
        mkLambdaFVars #[n] (← mkAppM ``HAdd.hAdd #[n, mkNatLit 1])
      let hCong ← mkCongrArg fSucc hTl
      let hLit := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit outLen)
      return some (outLen, ← mkEqTrans hCons (← mkEqTrans hCong hLit))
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
  if c.isAppOfArity ``CalleeSavedBytes 1 then
    let vals := (← instantiateMVars (c.getArg! 0)).cleanupAnnotations
    let k? ← match countConcreteListSpine? vals with
      | some k => Pure.pure (some k)
      | none => evalNatClosed? (← mkAppM ``List.length #[vals])
    if let some k := k? then
      let outLen := 8 * k
      let hCs := mkApp (mkConst ``CalleeSavedBytes_length) vals
      let eqTy ← mkEq (mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty c) (mkNatLit outLen)
      let hDef ← mkExpectedTypeHint hCs eqTy
      return some (outLen, hDef)
  if c.isAppOfArity ``List.replicate 3 then
    if let some n ← evalNatClosed? (c.getArg! 1) then
      let hRep := mkApp3 (mkConst ``List.length_replicate [Level.zero]) bv8Ty (mkNatLit n) (c.getArg! 2)
      return some (n, hRep)
  if c.isAppOfArity ``HAppend.hAppend 6 then
    let a := c.getArg! 4
    let b := c.getArg! 5
    if let some (la, ha) ← proveStackBytesLen? a (fuel - 1) then
      if let some (lb, hb) ← proveStackBytesLen? b (fuel - 1) then
        let outLen := la + lb
        let hApp := mkApp3 (mkConst ``List.length_append [Level.zero]) bv8Ty a b
        let fAdd ← withLocalDeclD `x (mkConst ``Nat) fun x =>
          withLocalDeclD `y (mkConst ``Nat) fun y => do
            mkLambdaFVars #[x, y] (← mkAppM ``HAdd.hAdd #[x, y])
        let h1 ← mkCongrArg (fAdd.app (mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty a)) hb
        let fAddR ← withLocalDeclD `x (mkConst ``Nat) fun x => do
          mkLambdaFVars #[x] (← mkAppM ``HAdd.hAdd #[x, mkNatLit lb])
        let h2 ← mkCongrArg fAddR ha
        let hMid ← mkEqTrans h1 h2
        let hLit := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit outLen)
        return some (outLen, ← mkEqTrans hApp (← mkEqTrans hMid hLit))
  if c.isFVar then
    if let some val ← c.fvarId!.getValue? then
      if let some (lVal, hVal) ← proveStackBytesLen? val (fuel - 1) then
        let eqTy ← mkEq (mkApp2 (mkConst ``List.length [Level.zero]) bv8Ty c) (mkNatLit lVal)
        return some (lVal, ← mkExpectedTypeHint hVal eqTy)
    for decl in (← getLCtx) do
      if !decl.isImplementationDetail then
        let dty := (← instantiateMVars decl.type).cleanupAnnotations
        if dty.isAppOfArity ``Eq 3 then
          let lhs := (dty.getArg! 1).cleanupAnnotations
          let rhs := (dty.getArg! 2).cleanupAnnotations
          if lhs.isAppOfArity ``List.length 2 && lhs.getArg! 1 == c then
            if let some n ← evalNatClosed? rhs then
              return some (n, decl.toExpr)
  return none

/-- Recognize `(sp - BitVec.ofNat 64 frame)` vs `(sp - BitVec.ofNat 64 rem)` or `base + off`. -/
def asBv64SubConst? (e : Expr) : MetaM (Option (Expr × Nat)) := do
  let c := (← instantiateMVars e).cleanupAnnotations
  if c.isAppOfArity ``HSub.hSub 6 then
    let ty := (c.getArg! 0).cleanupAnnotations
    if ty.isAppOfArity ``BitVec 1 && SepTacImpl.asNatLitVal? (ty.getArg! 0) == some 64 then
      let lhs := c.getArg! 4
      let rhs := c.getArg! 5
      if let some kArg := SepTacImpl.asBv64OfNatArg? rhs then
        if let some k ← evalNatClosed? kArg then
          return some (lhs, k)
  return none

/-- Compute `(off, hEq : candAddr = base + BitVec.ofNat 64 off)` when `candAddr` lies at non-negative
    byte offset `off` above `base`. -/
def matchConstOffsetFromBase? (base candAddr : Expr) : MetaM (Option (Nat × Expr)) := do
  let s0 ← saveState
  if (← SepTacImpl.matchBv64AddrDefEq candAddr base false) then
    let h0 := mkApp (mkConst ``stackFrame_addr_zero) base
    let targetTy ← mkEq candAddr
      (← mkAppM ``HAdd.hAdd #[base, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit 0)])
    let h0Typed ← mkExpectedTypeHint h0 targetTy
    return some (0, h0Typed)
  restoreState s0
  if let some (offE, isZero, hDec) ← SepTacImpl.decomposeRelOffset? base candAddr then
    if isZero then
      let hSym ← mkEqSymm hDec
      let hZ := mkApp (mkConst ``stackFrame_addr_zero) base
      return some (0, ← mkEqTrans hSym hZ)
    else if let some offN ← evalNatClosed? offE then
      let hSym ← mkEqSymm hDec
      let targetRhs ← mkAppM ``HAdd.hAdd
        #[base, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit offN)]
      let eqTy ← mkEq candAddr targetRhs
      return some (offN, ← mkExpectedTypeHint hSym eqTy)
  -- Also support `base = sp - frame` and `candAddr = sp - rem` (with `rem ≤ frame`) or `candAddr = sp` (`rem = 0`)
  if let some (spBase, frameN) ← asBv64SubConst? base then
    if let some (spCand, remN) ← asBv64SubConst? candAddr then
      if remN ≤ frameN && (← SepTacImpl.matchSubexprControlled spBase spCand) then
        let offN := frameN - remN
        let hLe ← mkDecideProof (← mkAppM ``LE.le #[mkNatLit offN, mkNatLit frameN])
        let hRem := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit remN)
        let hSub := mkApp6 (mkConst ``stackFrame_addr_sub_add_cancel)
          spBase (mkNatLit frameN) (mkNatLit offN) (mkNatLit remN) hLe hRem
        let hSym ← mkEqSymm hSub
        let targetRhs ← mkAppM ``HAdd.hAdd
          #[base, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) (mkNatLit offN)]
        let eqTy ← mkEq candAddr targetRhs
        if (← isDefEq (← inferType hSym) eqTy) then
          return some (offN, hSym)
  return none

/-- Compute `(nextAddr, hNext : curBase + BitVec.ofNat 64 sz = nextAddr)` folding `(root + c) + sz`. -/
def mkNextSlotAddr (curBase szExpr : Expr) : MetaM (Expr × Expr) := do
  if let some (root, kExpr) := SepTacImpl.asBv64Add? curBase then
    if let (some kArg, some szN) := (SepTacImpl.asBv64OfNatArg? kExpr, ← evalNatClosed? szExpr) then
      if let some kN ← evalNatClosed? kArg then
        let sumN := kN + szN
        let sumLit := mkNatLit sumN
        let nextAddr ← mkAppM ``HAdd.hAdd
          #[root, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) sumLit]
        let addTy ← mkEq (← mkAppM ``HAdd.hAdd #[kArg, szExpr]) sumLit
        let mAdd ← mkFreshExprSyntheticOpaqueMVar addTy
        if (← SepTacImpl.tryCloseSideObligation mAdd.mvarId!).isNone then
          let hPrf := mkApp5 (mkConst ``stackFrame_next_addr)
            root kArg szExpr sumLit (← instantiateMVars mAdd)
          return (nextAddr, hPrf)
  let nextAddr ← mkAppM ``HAdd.hAdd
    #[curBase, mkApp2 (mkConst ``BitVec.ofNat) (mkNatLit 64) szExpr]
  return (nextAddr, mkApp2 (mkConst ``Eq.refl [Level.one]) bv64Ty nextAddr)

/-- Core implementation of `stack_frame split base [sz_1, ..., sz_k]`. -/
def stackFrameSplitCore (mvarId : MVarId) (baseUser : Expr) (sizes : Array Expr) :
    MetaM (List MVarId) := do
  if sizes.isEmpty then
    return [mvarId]
  let mut curGoal := mvarId
  let mut sideGoals : Array MVarId := #[]
  -- Locate `ptsToUninit candBase capExpr` in the current precondition
  let (initBase, initCap) ← curGoal.withContext do
    let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    let some preExpr := getGoalSpatialPre? goalTy
      | throwError "stack_frame split: expected a `Reaches`, `Entails` (`⊢`), or `SepProp` equality goal"
    let flat ← flattenSepConj preExpr
    let mut hit? : Option (Expr × Expr) := none
    for atom in flat.atoms do
      if hit?.isNone then
        let c := atom.cleanupAnnotations
        if c.isAppOfArity ``ptsToUninit 2 then
          if (← SepTacImpl.matchSubexprControlled (c.getArg! 0) baseUser) then
            hit? := some (c.getArg! 0, c.getArg! 1)
    let some h := hit?
      | throwError "stack_frame split: could not find `ptsToUninit {baseUser} _` in spatial precondition"
    Pure.pure h

  let mut curBase := initBase
  let mut curCap := initCap
  for idx in [0 : sizes.size] do
    let szExpr := sizes[idx]!
    let isLast := idx + 1 == sizes.size
    let (nextGoal, extraSgs, nextBase, nextCap, doneEarly) ← curGoal.withContext do
      let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
      let needEq := isEqSepPropGoal goalTy
      let szN? ← evalNatClosed? szExpr
      let capN? ← evalNatClosed? curCap
      -- If on the last slot and `sz == curCap` statically (or via side check), no remainder!
      if isLast && szN?.isSome && szN? == capN? then
        if szExpr == curCap then
          return (curGoal, #[], curBase, mkNatLit 0, true)
        else
          let eqTy ← mkEq szExpr curCap
          let mEq ← mkFreshExprSyntheticOpaqueMVar eqTy
          if (← SepTacImpl.tryCloseSideObligation mEq.mvarId!).isNone then
            let prf := mkApp4 (mkConst ``stackFrame_split_exact) curBase szExpr curCap
              (← instantiateMVars mEq)
            let gs ← sepRwStepCore curGoal prf
            return (gs.head!, gs.tail.toArray, curBase, mkNatLit 0, true)
      -- General split step: `ptsToUninit curBase curCap` -> `ptsToUninit curBase sz ∗ ptsToUninit next rem`
      let mut stepSgs : Array MVarId := #[]
      let leTy ← mkAppM ``LE.le #[szExpr, curCap]
      let mLe ← mkFreshExprSyntheticOpaqueMVar leTy `hslot_bound
      if let some sg ← SepTacImpl.tryCloseSideObligation mLe.mvarId! then
        stepSgs := stepSgs.push sg
      let hLe ← instantiateMVars mLe
      let (remExpr, hRem) ← (do
        if let (some sN, some cN) := (szN?, capN?) then
          if sN ≤ cN then
            let rLit := mkNatLit (cN - sN)
            let subE ← mkAppM ``HSub.hSub #[curCap, szExpr]
            let eqTy ← mkEq subE rLit
            let mR ← mkFreshExprSyntheticOpaqueMVar eqTy
            if (← SepTacImpl.tryCloseSideObligation mR.mvarId!).isNone then
              return (rLit, ← instantiateMVars mR)
        let subE ← mkAppM ``HSub.hSub #[curCap, szExpr]
        return (subE, mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) subE))
      let (nextAddr, hNext) ← mkNextSlotAddr curBase szExpr
      let prf ←
        if needEq then
          let b264Ty ← mkAppM ``LE.le #[curCap, mkNatLit (2 ^ 64)]
          let m264 ← mkFreshExprSyntheticOpaqueMVar b264Ty `hcap_264
          if let some sg ← SepTacImpl.tryCloseSideObligation m264.mvarId! then
            stepSgs := stepSgs.push sg
          Pure.pure (mkAppN (mkConst ``stackFrame_split_step_eq)
            #[curBase, nextAddr, szExpr, curCap, remExpr, hLe, hRem, ← instantiateMVars m264, hNext])
        else
          Pure.pure (mkAppN (mkConst ``stackFrame_split_step)
            #[curBase, nextAddr, szExpr, curCap, remExpr, hLe, hRem, hNext])
      let gs ← sepRwStepCore curGoal prf
      -- Clean up trailing `ptsToUninit nextAddr 0` if `remExpr == 0`
      let mainAfter := gs.head!
      let mut allGs := gs.tail.toArray ++ stepSgs
      if (← evalNatClosed? remExpr) == some 0 then
        let zeroPrf := mkApp (mkConst ``ptsToUninit_zero) nextAddr
        let gsZ ← sepRwStepCore mainAfter zeroPrf
        return (gsZ.head!, gsZ.tail.toArray ++ allGs, nextAddr, remExpr, true)
      return (mainAfter, allGs, nextAddr, remExpr, false)
    curGoal := nextGoal
    sideGoals := sideGoals ++ extraSgs
    curBase := nextBase
    curCap := nextCap
    if doneEarly then
      break
  return curGoal :: sideGoals.toList

/-- Slot entry discovered for `stack_frame join`. -/
structure JoinSlotInfo where
  off : Nat
  len : Nat
  atom : Expr
  addr : Expr
  isUninit : Bool
  bs? : Option Expr
  hLen? : Option Expr
  deriving Inhabited

/-- Inspect a spatial atom as an exclusive stack-slot piece `(addr, len, isUninit, bs?, hLen?)`. -/
def inspectStackPiece? (atom : Expr) : MetaM (Option (Expr × Nat × Bool × Option Expr × Option Expr)) := do
  let c := (← instantiateMVars atom).cleanupAnnotations
  if c.isAppOfArity ``ptsToUninit 2 then
    if let some n ← evalNatClosed? (c.getArg! 1) then
      if n > 0 then
        return some (c.getArg! 0, n, true, none, none)
  if c.isAppOfArity ``CalleeSavedAt 2 then
    let addr := c.getArg! 0
    let vals := c.getArg! 1
    let bs := mkApp (mkConst ``CalleeSavedBytes) vals
    if let some (len, hLen) ← proveStackBytesLen? bs 24 then
      if len > 0 then
        return some (addr, len, false, some bs, some hLen)
  if let some (addr, dq, bs) := SepTacImpl.asPtsTo? c then
    if (← SepTacImpl.isFullDfrac dq) then
      if let some (len, hLen) ← proveStackBytesLen? bs 24 then
        if len > 0 then
          return some (addr, len, false, some bs, some hLen)
  return none

/-- Core implementation of `stack_frame join [base]`. -/
def stackFrameJoinCore (mvarId : MVarId) (baseUser? : Option Expr) :
    MetaM (List MVarId) := do
  let mut curGoal := mvarId
  let mut sideGoals : Array MVarId := #[]
  let (chosenBase, slots) ← curGoal.withContext do
    let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
    let some preExpr := getGoalSpatialPre? goalTy
      | throwError "stack_frame join: expected a `Reaches`, `Entails` (`⊢`), or `SepProp` equality goal"
    let flat ← flattenSepConj preExpr
    -- Gather all candidate stack pieces
    let mut rawPieces : Array (Expr × Expr × Nat × Bool × Option Expr × Option Expr) := #[]
    for atom in flat.atoms do
      if let some (addr, len, isUninit, bs?, hLen?) ← inspectStackPiece? atom then
        rawPieces := rawPieces.push (atom, addr, len, isUninit, bs?, hLen?)
    if rawPieces.isEmpty then
      throwError "stack_frame join: no `ptsToUninit`, `ptsTo _ .full _`, or `CalleeSavedAt` slots found"

    let collectChainAt (baseCand : Expr) : MetaM (Array JoinSlotInfo) := do
      let mut found : Array JoinSlotInfo := #[]
      for (atom, addr, len, isUninit, bs?, hLen?) in rawPieces do
        if let some (off, _) ← matchConstOffsetFromBase? baseCand addr then
          found := found.push { off, len, atom, addr, isUninit, bs?, hLen? }
      let sorted := found.qsort (fun a b => a.off < b.off)
      -- Keep maximal contiguous prefix starting at `off = 0`
      let mut chain : Array JoinSlotInfo := #[]
      let mut curEnd : Nat := 0
      for s in sorted do
        if s.off == curEnd then
          chain := chain.push s
          curEnd := curEnd + s.len
      return chain

    if let some bUser := baseUser? then
      -- Prefer exact atom base in `rawPieces` matching `bUser` so `pullAtomsToFront` sees exact term
      let mut baseAtom := bUser
      for (_, addr, _, _, _, _) in rawPieces do
        if (← SepTacImpl.matchSubexprControlled addr bUser) then
          baseAtom := addr
          break
      let ch ← collectChainAt baseAtom
      if ch.isEmpty then
        throwError "stack_frame join: no stack slot starting at `{bUser}` found in spatial precondition"
      return (baseAtom, ch)

    -- Auto-detect `base`: first check `StackBelow (sp - frame) _`
    for atom in flat.atoms do
      let c := atom.cleanupAnnotations
      if c.isAppOfArity ``StackBelow 2 then
        let sbAddr := c.getArg! 0
        if (← asBv64SubConst? sbAddr).isSome then
          let ch ← collectChainAt sbAddr
          if !ch.isEmpty then
            return (sbAddr, ch)

    -- Otherwise pick the candidate slot base with the largest contiguous byte span
    let mut bestBase? : Option Expr := none
    let mut bestChain : Array JoinSlotInfo := #[]
    let mut bestBytes : Nat := 0
    for (_, addr, _, _, _, _) in rawPieces do
      let ch ← collectChainAt addr
      let span := ch.foldl (fun acc s => acc + s.len) 0
      if ch.size > bestChain.size || (ch.size == bestChain.size && span > bestBytes) then
        bestBase? := some addr
        bestChain := ch
        bestBytes := span
    let some bFound := bestBase?
      | throwError "stack_frame join: could not determine stack frame base address"
    return (bFound, bestChain)

  -- Step 1: Convert any initialized `ptsTo .full` / `CalleeSavedAt` slots in `slots` to `ptsToUninit`
  for s in slots do
    if !s.isUninit then
      let (nextG, sgs) ← curGoal.withContext do
        let goalTy := (← instantiateMVars (← curGoal.getType)).cleanupAnnotations
        unless supportsBupdUpdate goalTy do
          throwError "stack_frame join: converting initialized `ptsTo .full` to `ptsToUninit` requires a `Reaches` or `|==>` goal"
        let bs := s.bs?.get!
        let hLen := s.hLen?.get!
        let prf :=
          if s.atom.cleanupAnnotations.isAppOfArity ``CalleeSavedAt 2 then
            mkApp4 (mkConst ``stackFrame_calleeSaved_to_uninit_len)
              s.addr (s.atom.cleanupAnnotations.getArg! 1) (mkNatLit s.len) hLen
          else
            mkApp4 (mkConst ``stackFrame_ptsTo_to_uninit_len)
              s.addr bs (mkNatLit s.len) hLen
        let gs ← sepRwStepCore curGoal prf
        return (gs.head!, gs.tail.toArray)
      curGoal := nextG
      sideGoals := sideGoals ++ sgs

  -- Ensure slot 0's address is written as `chosenBase` if needed, then merge slots `1 .. k-1`
  let firstSlot := slots[0]!
  if firstSlot.addr != chosenBase then
    curGoal ← curGoal.withContext do
      let some (_, h0) ← matchConstOffsetFromBase? chosenBase firstSlot.addr
        | Pure.pure curGoal
      let hZeroAdd := mkApp (mkConst ``stackFrame_addr_zero_fwd) chosenBase
      let hAddrEq ← mkEqTrans h0 hZeroAdd
      let fUn ← withLocalDeclD `a bv64Ty fun a => do
        mkLambdaFVars #[a] (mkApp2 (mkConst ``ptsToUninit) a (mkNatLit firstSlot.len))
      let hSlotEq ← mkCongrArg fUn hAddrEq
      let gs ← sepRwStepCore curGoal hSlotEq
      Pure.pure gs.head!

  let mut accLen : Nat := firstSlot.len
  for idx in [1 : slots.size] do
    let s := slots[idx]!
    let newTotal := accLen + s.len
    let (nextG, sgs) ← curGoal.withContext do
      let some (_, hAddr) ← matchConstOffsetFromBase? chosenBase s.addr
        | throwError "stack_frame join: internal offset mismatch at `{s.addr}`"
      let hOut := mkApp2 (mkConst ``Eq.refl [Level.one]) (mkConst ``Nat) (mkNatLit newTotal)
      let mut stepSgs : Array MVarId := #[]
      let b264Ty ← mkAppM ``LE.le #[mkNatLit newTotal, mkNatLit (2 ^ 64)]
      let h264 ←
        if newTotal ≤ 2 ^ 64 then
          mkDecideProof b264Ty
        else
          let m264 ← mkFreshExprSyntheticOpaqueMVar b264Ty `hframe_264
          if let some sg ← SepTacImpl.tryCloseSideObligation m264.mvarId! then
            stepSgs := stepSgs.push sg
          instantiateMVars m264
      let prf := mkAppN (mkConst ``stackFrame_join_uninit_pair)
        #[chosenBase, s.addr, mkNatLit accLen, mkNatLit s.len, mkNatLit newTotal, hAddr, hOut, h264]
      let gs ← sepRwStepCore curGoal prf
      return (gs.head!, gs.tail.toArray ++ stepSgs)
    curGoal := nextG
    sideGoals := sideGoals ++ sgs
    accLen := newTotal

  return curGoal :: sideGoals.toList

end Carbon.StackFrameImpl

namespace Carbon

open Lean Elab Tactic

/-- `stack_frame split <base> [sz_1, ..., sz_k]` splits `ptsToUninit <base> total` into contiguous
    `ptsToUninit (<base> + off_i) sz_i` slots (plus any remaining tail `total - sum(sz_i)` when
    `sum(sz_i) < total`) in `Reaches`, `⊢`, or `SepProp` `=` goals.

    - **When to use:** Run after `sym_stack_alloc N` to carve dedicated stack slots for AAPCS64
      `x8` indirect-result (`sret` / `AbiSpec.sretBytes`) buffers, stack out-pointers passed to
      `sym_call`, or local spill slots before non-canonical `STP`/`STR` accesses.
    - **Pitfall:** Each `sz_i` must be `Nat` with `sum(sz_i) ≤ total`; pair with `stack_frame join`
      at function epilogue before `sym_stack_free` and `sym_ret`. -/
syntax (name := stackFrameSplitTac)
  "stack_frame " "split " colGt term:max ppSpace "[" term,* "]" : tactic

/-- `stack_frame join [<base>]` collects all contiguous stack slots starting at `<base>` (or an
    auto-detected `sp - N` base) — including initialized `ptsTo ... .full`, `ptsToU8..U128 ... .full`,
    `CalleeSavedAt`, `CalleeSavedSlots`, and `ptsToUninit` — reclaims initialized slots via
    `ptsTo_uninit_of_full` (`|==>`), and merges them into one `ptsToUninit <base> totalSz` ready for
    `sym_stack_free`.

    **Note:** When reclaiming initialized slots (`ptsTo` / `CalleeSavedAt`), the goal must support
    basic updates (`Reaches` or `LHS ⊢ |==> RHS`). -/
syntax (name := stackFrameJoinTac)
  "stack_frame " "join" (ppSpace colGt term:max)? : tactic

@[tactic stackFrameSplitTac]
def evalStackFrameSplit : Tactic := fun stx => do
  match stx with
  | `(tactic| stack_frame split $baseStx [ $[$szStxs],* ]) =>
    withMainContext do
      let bv64 := mkApp (mkConst ``BitVec) (mkNatLit 64)
      let baseE ← elabTermEnsuringType baseStx bv64
      let mut sizes : Array Expr := #[]
      for sStx in szStxs do
        sizes := sizes.push (← elabTermEnsuringType sStx (mkConst ``Nat))
      let gs ← StackFrameImpl.stackFrameSplitCore (← getMainGoal) baseE sizes
      replaceMainGoal gs
  | _ => throwUnsupportedSyntax

@[tactic stackFrameJoinTac]
def evalStackFrameJoin : Tactic := fun stx => do
  match stx with
  | `(tactic| stack_frame join) =>
    withMainContext do
      let gs ← StackFrameImpl.stackFrameJoinCore (← getMainGoal) none
      replaceMainGoal gs
  | `(tactic| stack_frame join $baseStx) =>
    withMainContext do
      let bv64 := mkApp (mkConst ``BitVec) (mkNatLit 64)
      let baseE ← elabTermEnsuringType baseStx bv64
      let gs ← StackFrameImpl.stackFrameJoinCore (← getMainGoal) (some baseE)
      replaceMainGoal gs
  | _ => throwUnsupportedSyntax

end Carbon

end

/-! ## Self-Contained Smoke Tests (`private`) -/

section SmokeTests

open Carbon

private theorem test_callee_saved_slots_and_uninit (base : BitVec 64)
    (x29 x30 x19 x20 : BitVec 64) :
    CalleeSavedAt base [x29, x30, x19, x20] ⊢
      |==> ptsToUninit base 32 := by
  simpa using CalleeSavedAt_to_ptsToUninit base [x29, x30, x19, x20]

private theorem test_stack_frame_split_and_join_bupd (sp : BitVec 64) (cap : Nat)
    (x29 x30 vLocal : BitVec 64) (frame : SepProp) :
    (frame ∗ StackBelow (sp - 32#64) cap ∗ ptsToUninit (sp - 32#64) 32 ∗
     ((ptsToUninit (sp - 32#64) 16 ∗ ptsToUninit ((sp - 32#64) + 16#64) 8) -∗
      (CalleeSavedAt (sp - 32#64) [x29, x30] ∗ ptsToU64 ((sp - 32#64) + 16#64) .full vLocal))) ⊢
    |==> (ptsToUninit (sp - 32#64) 32 ∗ StackBelow (sp - 32#64) cap ∗ frame) := by
  stack_frame split (sp - 32#64) [16, 8, 8]
  sep_apply (sepImp_mp
    (ptsToUninit (sp - 32#64) 16 ∗ ptsToUninit ((sp - 32#64) + 16#64) 8)
    (CalleeSavedAt (sp - 32#64) [x29, x30] ∗ ptsToU64 ((sp - 32#64) + 16#64) .full vLocal))
  stack_frame join
  sep_frame

private theorem test_stack_frame_reaches (onExit : Arm64.Process.ProcessOutcome → Prop)
    (pc sp : BitVec 64) (x29 x30 : BitVec 64) (w32 : BitVec 32) (post : BitVec 64 → SepProp)
    (h : Reaches onExit pc (ptsToUninit (sp - 32#64) 32) post) :
    Reaches onExit pc
      (CalleeSavedAt (sp - 32#64) [x29, x30] ∗
       ptsToU32 ((sp - 32#64) + 16#64) .full w32 ∗
       ptsToUninit ((sp - 32#64) + 20#64) 12) post := by
  stack_frame join (sp - 32#64)
  exact h

end SmokeTests
