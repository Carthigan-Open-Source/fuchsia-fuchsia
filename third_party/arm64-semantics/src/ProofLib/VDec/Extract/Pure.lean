/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.SepProp
public import ProofLib.Pure.Bytes
public import ProofLib.VDec.IR.Syntax
public meta import Lean

/-!
# Verified Pure & Read-Only Functional Extractor over `LowIR` (`VDec.Extract.Pure`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Defines a computable pure / read-only interpreter (`evalPureOps`, `evalPureFuel`,
  `evalPure`) and an acyclic-DAG extractor (`extractPure`) over `VDec.IR.IRFn`, plus a fast
  evaluation tactic (`ir_extract_eq`) for proving functional equations `evalPure p ... = some [...]`.
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Carbon VDec.IR

/-- A read-only memory region: base address paired with its byte contents. -/
abbrev ReadRegion := BitVec 64 × List (BitVec 8)

/-- A separation-logic memory region: base address, fractional permission, and byte contents. -/
abbrev SepRegion := BitVec 64 × Dfrac × List (BitVec 8)

/-- Project separation-logic regions to their pure read-only byte views. -/
@[expose] def sepRegionsToMem (regs : List SepRegion) : List ReadRegion :=
  regs.map fun r => (r.1, r.2.2)

/-- Look up a `w`-byte slice at `addr` in a list of read-only memory regions. -/
@[expose] def readMemRegions (mem : List ReadRegion) (addr : BitVec 64) (w : MemWidth) :
    Option (List (BitVec 8)) :=
  match mem with
  | [] => none
  | (base, bs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + w.bytes ≤ bs.length) then
        some (Carbon.Pure.readSlice bs off w.bytes)
      else
        readMemRegions rest addr w

/-- Look up a contiguous 16-byte slice at `addr` inside a single read-only memory region. -/
@[expose] def readMemRegions16 (mem : List ReadRegion) (addr : BitVec 64) :
    Option (List (BitVec 8)) :=
  match mem with
  | [] => none
  | (base, bs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + 16 ≤ bs.length) then
        some (Carbon.Pure.readSlice bs off 16)
      else
        readMemRegions16 rest addr

/-- Look up a contiguous 32-byte slice at `addr` inside a single read-only memory region. -/
@[expose] def readMemRegions32 (mem : List ReadRegion) (addr : BitVec 64) :
    Option (List (BitVec 8)) :=
  match mem with
  | [] => none
  | (base, bs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + 32 ≤ bs.length) then
        some (Carbon.Pure.readSlice bs off 32)
      else
        readMemRegions32 rest addr

/-- Look up a contiguous `len`-byte slice at `addr` inside a single read-only memory region. -/
@[expose] def readMemRegionsN (mem : List ReadRegion) (addr : BitVec 64) (len : Nat) :
    Option (List (BitVec 8)) :=
  match mem with
  | [] => none
  | (base, bs) :: rest =>
      let off := (addr - base).toNat
      if decide (off + len ≤ bs.length) then
        some (Carbon.Pure.readSlice bs off len)
      else
        readMemRegionsN rest addr len

/-- Pure / read-only evaluator for a straight-line sequence of `LowIR` operations.
    Supports non-`allocaAddr` `.pure` ops, `.load`, `.loadPair64`, and `.loadD`.
    Rejects `allocaAddr`, `undef64`, writes, calls, and other unsupported ops by returning `none`. -/
@[expose] def evalPureOps (symAddr : SymId → BitVec 64) (mem : List ReadRegion) :
    List Op → List Val → Option (List Val)
  | [], env => some env
  | .pure (.allocaAddr _ _) _ :: _, _ => none
  | .pure op args :: rest, env =>
      evalPureOps symAddr mem rest
        (evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) :: env)
  | .load w signed out64 addrIdx :: rest, env => do
      let bs ← readMemRegions mem (envGet env addrIdx).as64 w
      evalPureOps symAddr mem rest (decodeLoadVal w signed out64 bs :: env)
  | .loadPair64 addrIdx :: rest, env => do
      let bs ← readMemRegions16 mem (envGet env addrIdx).as64
      evalPureOps symAddr mem rest
        (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
         .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env)
  | .loadD addrIdx :: rest, env => do
      let bs ← readMemRegions mem (envGet env addrIdx).as64 .X64
      evalPureOps symAddr mem rest
        (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env)
  | _, _ => none

/-- Linear lookup in a `Term.switch` case table keyed by concrete 64-bit scrutinee values. -/
@[expose] def lookupSwitch {α : Type} (v : BitVec 64) : List (BitVec 64 × α) → Option α
  | [] => none
  | (k, a) :: rest => if v == k then some a else lookupSwitch v rest

/-- Fuel-indexed pure / read-only evaluator for a `LowIR` CFG (works for both DAGs and loops). -/
@[expose] def evalPureFuel (fn : IRFn) (symAddr : SymId → BitVec 64) (mem : List ReadRegion) :
    Nat → BlockId → List Val → Option (List Val)
  | 0, _, _ => none
  | fuel + 1, bid, args => do
      let blk ← fn.blocks[bid]?
      let env ← evalPureOps symAddr mem blk.ops args.reverse
      match blk.term with
      | .ret vs => some (envGetList env vs)
      | .jump tgt jargs =>
          evalPureFuel fn symAddr mem fuel tgt (envGetList env jargs)
      | .condBr c tTgt tArgs fTgt fArgs =>
          if evalCond env c then
            evalPureFuel fn symAddr mem fuel tTgt (envGetList env tArgs)
          else
            evalPureFuel fn symAddr mem fuel fTgt (envGetList env fArgs)
      | .switch scrut cases =>
          match lookupSwitch (envGet env scrut).as64 cases with
          | some (tgt, jargs) => evalPureFuel fn symAddr mem fuel tgt (envGetList env jargs)
          | none => none
      | _ => none

/-- One-step unfolding equation for `evalPureFuel`. -/
theorem evalPureFuel_succ (fn : IRFn) (symAddr : SymId → BitVec 64) (mem : List ReadRegion)
    (fuel : Nat) (bid : BlockId) (args : List Val) :
    evalPureFuel fn symAddr mem (fuel + 1) bid args =
      (do
        let blk ← fn.blocks[bid]?
        let env ← evalPureOps symAddr mem blk.ops args.reverse
        match blk.term with
        | .ret vs => some (envGetList env vs)
        | .jump tgt jargs =>
            evalPureFuel fn symAddr mem fuel tgt (envGetList env jargs)
        | .condBr c tTgt tArgs fTgt fArgs =>
            if evalCond env c then
              evalPureFuel fn symAddr mem fuel tTgt (envGetList env tArgs)
            else
              evalPureFuel fn symAddr mem fuel fTgt (envGetList env fArgs)
        | .switch scrut cases =>
            match lookupSwitch (envGet env scrut).as64 cases with
            | some (tgt, jargs) => evalPureFuel fn symAddr mem fuel tgt (envGetList env jargs)
            | none => none
        | _ => none) := rfl

/-- Monotonicity of `evalPureFuel` in the fuel parameter. -/
theorem evalPureFuel_mono {fn : IRFn} {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {fuel1 fuel2 : Nat} {bid : BlockId} {args retVals : List Val}
    (hle : fuel1 ≤ fuel2)
    (heval : evalPureFuel fn symAddr mem fuel1 bid args = some retVals) :
    evalPureFuel fn symAddr mem fuel2 bid args = some retVals := by
  induction fuel1 generalizing fuel2 bid args with
  | zero => simp [evalPureFuel] at heval
  | succ f1 ih =>
      cases fuel2 with
      | zero => omega
      | succ f2 =>
          have hf : f1 ≤ f2 := Nat.le_of_succ_le_succ hle
          simp only [evalPureFuel, bind, Option.bind] at heval ⊢
          cases hblk : fn.blocks[bid]? with
          | none => simp [hblk] at heval
          | some blk =>
              simp only [hblk] at heval ⊢
              cases hops : evalPureOps symAddr mem blk.ops args.reverse with
              | none => simp [hops] at heval
              | some env =>
                  simp only [hops] at heval ⊢
                  cases hterm : blk.term with
                  | ret vs => simpa [hterm] using heval
                  | jump tgt jargs =>
                      simp only [hterm] at heval ⊢
                      exact ih hf heval
                  | condBr c tTgt tArgs fTgt fArgs =>
                      simp only [hterm] at heval ⊢
                      split at heval
                      · rename_i hc; simp only [hc, ↓reduceIte]; exact ih hf heval
                      · rename_i hc; simp only [hc, Bool.false_eq_true, ↓reduceIte]; exact ih hf heval
                  | switch scrut cases =>
                      simp only [hterm] at heval ⊢
                      cases hsw : lookupSwitch (envGet env scrut).as64 cases with
                      | none => simp [hsw] at heval
                      | some arm =>
                          simp only [hsw] at heval ⊢
                          exact ih hf heval
                  | tailCall _ _ | callNoRet _ _ | tailCallIndirect _ _ | unreachable =>
                      simp [hterm] at heval

/-- Evaluating any non-`allocaAddr` `PureOp` is independent of the `allocaBase` map. -/
theorem evalPureOp_allocaBase_irrel (symAddr : SymId → BitVec 64)
    (ab1 ab2 : AllocaId → BitVec 64) (op : PureOp) (args : List Val)
    (h : ∀ slot off, op ≠ .allocaAddr slot off) :
    evalPureOp symAddr ab1 op args = evalPureOp symAddr ab2 op args := by
  cases op with
  | allocaAddr slot off => exact absurd rfl (h slot off)
  | _ => rcases args with _ | ⟨_, _ | ⟨_, _ | ⟨_, _ | _⟩⟩⟩ <;> rfl

/-! ## Computable Acyclic Pure/Read-Only Extractor -/

/-- Certified pure / read-only acyclic `LowIR` program with a static fuel bound. -/
structure PureProg where
  fn : IRFn
  maxFuel : Nat
  deriving Repr

@[expose] section
deriving instance DecidableEq for PureProg
end

/-- Check whether an `Op` is pure (without `allocaAddr`), a scalar `load`, `loadPair64`, or `loadD`. -/
@[expose] def isPureOp : Op → Bool
  | .pure (.allocaAddr _ _) _ => false
  | .pure _ _ => true
  | .load _ _ _ _ => true
  | .loadPair64 _ => true
  | .loadD _ => true
  | _ => false

/-- Return successor `BlockId`s of a pure terminator (`ret`, `jump`, `condBr`, `switch`, `unreachable`), or `none`. -/
@[expose] def termSuccs : Term → Option (List BlockId)
  | .ret _ => some []
  | .jump tgt _ => some [tgt]
  | .condBr _ tTgt _ fTgt _ => some [tTgt, fTgt]
  | .switch _ cases => some (cases.map fun c => c.2.1)
  | .unreachable => some []
  | _ => none

/-- Check that every operation and terminator in `b` is pure/read-only and in-bounds. -/
@[expose] def isPureBlock (numBlocks : Nat) (b : BasicBlock) : Bool :=
  b.ops.all isPureOp &&
  match termSuccs b.term with
  | some succs => succs.all (fun s => decide (s < numBlocks))
  | none => false

/-- One round of reverse-topological elimination: a block becomes safe once all its successors are. -/
@[expose] def stepSafeBlocks (blocks : List BasicBlock) (safe : List Bool) : List Bool :=
  blocks.map fun b =>
    match termSuccs b.term with
    | some succs => succs.all (fun s => safe.getD s false)
    | none => false

/-- Iterate reverse-topological elimination `k` times. -/
@[expose] def iterSafeBlocks (blocks : List BasicBlock) : Nat → List Bool → List Bool
  | 0, safe => safe
  | k + 1, safe => iterSafeBlocks blocks k (stepSafeBlocks blocks safe)

/-- Computable acyclicity check: every block terminates in at most `fn.blocks.length` steps. -/
@[expose] def hasNoCycle (fn : IRFn) : Bool :=
  (iterSafeBlocks fn.blocks fn.blocks.length (List.replicate fn.blocks.length false)).all id

/-- Computable decision procedure for pure / read-only acyclic `LowIR` functions. -/
@[expose] def isPureAcyclicFn (fn : IRFn) : Bool :=
  fn.allocas.isEmpty &&
  decide (fn.entry < fn.blocks.length) &&
  fn.blocks.all (isPureBlock fn.blocks.length) &&
  hasNoCycle fn

/-- Extract a `PureProg` from `fn` if it has no allocas, only pure/load ops, pure terminators,
    and an acyclic CFG. -/
@[expose] def extractPure (fn : IRFn) : Option PureProg :=
  if isPureAcyclicFn fn then some { fn := fn, maxFuel := fn.blocks.length } else none

/-- Evaluate an extracted `PureProg` from its entry block with its certified fuel bound. -/
@[expose] def evalPure (p : PureProg) (symAddr : SymId → BitVec 64)
    (mem : List ReadRegion) (args : List Val) : Option (List Val) :=
  evalPureFuel p.fn symAddr mem p.maxFuel p.fn.entry args

/-- `extractPure fn = some p` guarantees `p.fn = fn`. -/
theorem extractPure_fn {fn : IRFn} {p : PureProg} (h : extractPure fn = some p) :
    p.fn = fn := by
  unfold extractPure at h
  split at h
  · cases h; rfl
  · cases h

/-- `extractPure fn = some p` guarantees `fn.allocas = []`. -/
theorem extractPure_allocas {fn : IRFn} {p : PureProg} (h : extractPure fn = some p) :
    fn.allocas = [] := by
  unfold extractPure at h
  split at h
  · rename_i hok
    simp only [isPureAcyclicFn, Bool.and_eq_true] at hok
    cases hA : fn.allocas with
    | nil => rfl
    | cons _ _ => simp [hA] at hok
  · cases h

/-- One-step unfolding of `evalPureFuel` at a concrete `BasicBlock` without unfolding `fn`. -/
theorem evalPureFuel_succ_blk {fn : IRFn} {symAddr : SymId → BitVec 64}
    {mem : List ReadRegion} {fuel : Nat} {bid : BlockId} {args : List Val}
    {blk : BasicBlock} (hblk : fn.blocks[bid]? = some blk) :
    evalPureFuel fn symAddr mem (fuel + 1) bid args =
      (evalPureOps symAddr mem blk.ops args.reverse).bind fun env =>
        match blk.term with
        | .ret vs => some (envGetList env vs)
        | .jump tgt jargs => evalPureFuel fn symAddr mem fuel tgt (envGetList env jargs)
        | .condBr c tTgt tArgs fTgt fArgs =>
            if evalCond env c then
              evalPureFuel fn symAddr mem fuel tTgt (envGetList env tArgs)
            else
              evalPureFuel fn symAddr mem fuel fTgt (envGetList env fArgs)
        | .switch scrut cases =>
            match lookupSwitch (envGet env scrut).as64 cases with
            | some (tgt, jargs) => evalPureFuel fn symAddr mem fuel tgt (envGetList env jargs)
            | none => none
        | _ => none := by
  rw [evalPureFuel_succ]
  change Option.bind fn.blocks[bid]? _ = _
  rw [hblk]
  rfl

/-- Congruence for `Option.bind` under a post-composed `Option.map`. -/
theorem option_bind_congr_map {α β γ : Type} (o : Option α) (f : α → Option β) (g : α → Option γ)
    (h : γ → β) (hfg : ∀ a, f a = (g a).map h) :
    o.bind f = (o.bind g).map h := by
  cases o with
  | none => rfl
  | some a => exact hfg a

/-- Peel one nested `Option.bind` from `(o.bind f).bind k = (o.bind g).map h` without invoking
    `simp` or rewriting under binders. -/
theorem option_bind_bind_congr_map {α β γ δ : Type} (o : Option α)
    (f : α → Option β) (k : β → Option γ) (g : α → Option δ) (h : δ → γ)
    (hfg : ∀ a, (f a).bind k = (g a).map h) :
    (o.bind f).bind k = (o.bind g).map h := by
  cases o with
  | none => rfl
  | some a => exact hfg a

/-- Congruence for `Bool` `if`-`then`-`else` under a post-composed `Option.map`. -/
theorem ite_bool_congr_map {α β : Type} (c : Bool) (t f : Option α) (h : α → β)
    {tl fl : Option β} (ht : tl = t.map h) (hf : fl = f.map h) :
    (if c = true then tl else fl) = (if c = true then t else f).map h := by
  cases c <;> simp [ht, hf]

/-- Congruence for `Bool` `if`-`then`-`else` wrapped in `some [.i64 _]`. -/
theorem ite_bool_congr_some_i64 (c : Bool) (t f : BitVec 64)
    {tl fl : Option (List Val)}
    (ht : tl = some [.i64 t]) (hf : fl = some [.i64 f]) :
    (if c = true then tl else fl) = some [.i64 (if c = true then t else f)] := by
  cases c <;> simp [ht, hf]

/-! ## Fast Translation-Validation Tactic (`ir_extract_eq`) -/

/-- One-step pure-op equation for `evalPureOps` (`O(1)` per op in the kernel, preventing `O(2^N)`
    environment duplication during kernel WHNF reduction). -/
theorem evalPureOps_pure_step {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val}
    (hna : isPureOp (.pure op args) = true := by rfl) :
    evalPureOps symAddr mem (.pure op args :: rest) env =
      evalPureOps symAddr mem rest
        (evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) :: env) := by
  cases op with
  | allocaAddr _ _ => simp [isPureOp] at hna
  | _ => rfl

/-- One-step scalar-load equation for `evalPureOps` (`O(1)` in the kernel). -/
theorem evalPureOps_load_step {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {w : MemWidth} {signed out64 : Bool} {addrIdx : Nat} {rest : List Op} {env : List Val} :
    evalPureOps symAddr mem (.load w signed out64 addrIdx :: rest) env =
      (readMemRegions mem (envGet env addrIdx).as64 w).bind fun bs =>
        evalPureOps symAddr mem rest (decodeLoadVal w signed out64 bs :: env) := rfl

/-- One-step pair-load equation for `evalPureOps` (`O(1)` in the kernel). -/
theorem evalPureOps_loadPair64_step {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {addrIdx : Nat} {rest : List Op} {env : List Val} :
    evalPureOps symAddr mem (.loadPair64 addrIdx :: rest) env =
      (readMemRegions16 mem (envGet env addrIdx).as64).bind fun bs =>
        evalPureOps symAddr mem rest
          (.i64 (Arm64.word64OfBytesLE (bs.drop 8) 0) ::
           .i64 (Arm64.word64OfBytesLE (bs.take 8) 0) :: env) := rfl

/-- One-step 64-bit SIMD-load (`LDR D`) equation for `evalPureOps` (`O(1)` in the kernel). -/
theorem evalPureOps_loadD_step {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {addrIdx : Nat} {rest : List Op} {env : List Val} :
    evalPureOps symAddr mem (.loadD addrIdx :: rest) env =
      (readMemRegions mem (envGet env addrIdx).as64 .X64).bind fun bs =>
        evalPureOps symAddr mem rest
          (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env) := rfl

/-- Base equation for `evalPureOps` on an empty operation list. -/
theorem evalPureOps_nil {symAddr : SymId → BitVec 64} {mem : List ReadRegion} {env : List Val} :
    evalPureOps symAddr mem [] env = some env := rfl

/-- Lockstep `let`-preserving pure-op step for `BitVec 64` (keeps `env` entries as 1-node `fvar`s). -/
theorem evalPureOps_pure_let64_map {α : Type} {f : α → List Val}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val}
    {cont : List Val → Option (List Val)}
    {rhsVal : BitVec 64} {rhsBody : BitVec 64 → Option α}
    (hna : isPureOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = .i64 rhsVal)
    (hrest : ∀ x : BitVec 64,
      (evalPureOps symAddr mem rest (.i64 x :: env)).bind cont = (rhsBody x).map f) :
    (evalPureOps symAddr mem (.pure op args :: rest) env).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  rw [evalPureOps_pure_step hna, hv]; exact hrest rhsVal

/-- Lockstep `let`-preserving pure-op step for `BitVec 32`. -/
theorem evalPureOps_pure_let32_map {α : Type} {f : α → List Val}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val}
    {cont : List Val → Option (List Val)}
    {rhsVal : BitVec 32} {rhsBody : BitVec 32 → Option α}
    (hna : isPureOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = .i32 rhsVal)
    (hrest : ∀ x : BitVec 32,
      (evalPureOps symAddr mem rest (.i32 x :: env)).bind cont = (rhsBody x).map f) :
    (evalPureOps symAddr mem (.pure op args :: rest) env).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  rw [evalPureOps_pure_step hna, hv]; exact hrest rhsVal

/-- Lockstep `let`-preserving pure-op step for `BitVec 128`. -/
theorem evalPureOps_pure_let128_map {α : Type} {f : α → List Val}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val}
    {cont : List Val → Option (List Val)}
    {rhsVal : BitVec 128} {rhsBody : BitVec 128 → Option α}
    (hna : isPureOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = .v128 rhsVal)
    (hrest : ∀ x : BitVec 128,
      (evalPureOps symAddr mem rest (.v128 x :: env)).bind cont = (rhsBody x).map f) :
    (evalPureOps symAddr mem (.pure op args :: rest) env).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  rw [evalPureOps_pure_step hna, hv]; exact hrest rhsVal

/-- Lockstep `let`-preserving pure-op step for `PState` flags. -/
theorem evalPureOps_pure_letFlags_map {α : Type} {f : α → List Val}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val}
    {cont : List Val → Option (List Val)}
    {rhsVal : PState} {rhsBody : PState → Option α}
    (hna : isPureOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = .flags rhsVal)
    (hrest : ∀ x : PState,
      (evalPureOps symAddr mem rest (.flags x :: env)).bind cont = (rhsBody x).map f) :
    (evalPureOps symAddr mem (.pure op args :: rest) env).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  rw [evalPureOps_pure_step hna, hv]; exact hrest rhsVal

/-- LHS-only pure-op step (for dead ops or `let`-free RHS goals; never traverses the RHS). -/
theorem evalPureOps_pure_step_val_map {α : Type}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val}
    {cont : List Val → Option α} {v : Val} {rhs : Option α}
    (hna : isPureOp (.pure op args) = true)
    (hv : evalPureOp symAddr (fun _ => 0#64) op (envGetList env args) = v)
    (hrest : (evalPureOps symAddr mem rest (v :: env)).bind cont = rhs) :
    (evalPureOps symAddr mem (.pure op args :: rest) env).bind cont = rhs := by
  rw [evalPureOps_pure_step hna, hv]; exact hrest

/-- Lockstep `let` match for a `BitVec 64` at the head of `env` (e.g. post-`load`). -/
theorem evalPureOps_head_let64_map {α : Type} {f : α → List Val}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {ops : List Op} {env : List Val} {cont : List Val → Option (List Val)}
    {val rhsVal : BitVec 64} {rhsBody : BitVec 64 → Option α}
    (hv : val = rhsVal)
    (hrest : ∀ x : BitVec 64,
      (evalPureOps symAddr mem ops (.i64 x :: env)).bind cont = (rhsBody x).map f) :
    (evalPureOps symAddr mem ops (.i64 val :: env)).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  subst hv; exact hrest val

/-- Lockstep `let` match for a `BitVec 32` at the head of `env` (e.g. post-`load`). -/
theorem evalPureOps_head_let32_map {α : Type} {f : α → List Val}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {ops : List Op} {env : List Val} {cont : List Val → Option (List Val)}
    {val rhsVal : BitVec 32} {rhsBody : BitVec 32 → Option α}
    (hv : val = rhsVal)
    (hrest : ∀ x : BitVec 32,
      (evalPureOps symAddr mem ops (.i32 x :: env)).bind cont = (rhsBody x).map f) :
    (evalPureOps symAddr mem ops (.i32 val :: env)).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  subst hv; exact hrest val

/-- Lockstep `let` match for a `BitVec 128` at the head of `env` (e.g. post-`loadD`). -/
theorem evalPureOps_head_let128_map {α : Type} {f : α → List Val}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {ops : List Op} {env : List Val} {cont : List Val → Option (List Val)}
    {val rhsVal : BitVec 128} {rhsBody : BitVec 128 → Option α}
    (hv : val = rhsVal)
    (hrest : ∀ x : BitVec 128,
      (evalPureOps symAddr mem ops (.v128 x :: env)).bind cont = (rhsBody x).map f) :
    (evalPureOps symAddr mem ops (.v128 val :: env)).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  subst hv; exact hrest val

/-- Lockstep `let` match for the second `BitVec 64` in `env` (`lo` word of `loadPair64`). -/
theorem evalPureOps_head1_let64_map {α : Type} {f : α → List Val}
    {symAddr : SymId → BitVec 64} {mem : List ReadRegion}
    {ops : List Op} {vHi : Val} {env : List Val} {cont : List Val → Option (List Val)}
    {val rhsVal : BitVec 64} {rhsBody : BitVec 64 → Option α}
    (hv : val = rhsVal)
    (hrest : ∀ x : BitVec 64,
      (evalPureOps symAddr mem ops (vHi :: .i64 x :: env)).bind cont = (rhsBody x).map f) :
    (evalPureOps symAddr mem ops (vHi :: .i64 val :: env)).bind cont =
      (let x := rhsVal; rhsBody x).map f := by
  subst hv; exact hrest val

section MetaHelpers

open Lean Meta Elab Tactic

namespace Meta

/-- Classify a `let`-bound Lean type into its `Val` constructor name (`i64`/`i32`/`v128`/`flags`). -/
meta def classifyValTy (ty : Expr) : Option Name :=
  if ty.isConstOf ``Arm64.PState then
    some ``VDec.IR.Val.flags
  else if ty.isAppOfArity ``BitVec 1 then
    match ty.appArg!.nat? with
    | some 64 => some ``VDec.IR.Val.i64
    | some 32 => some ``VDec.IR.Val.i32
    | some 128 => some ``VDec.IR.Val.v128
    | _ => none
  else
    none

/-- Fold `Val.as64 (.i64 x) → x` (and `as32`/`as128`/`asFlags` + `i32`→`i64` zero-extend /
    `i64`→`i32` truncate) in `O(|e|)` with zero `simp` overhead. -/
meta def foldValAs (e : Expr) : Expr :=
  e.replace fun sub =>
    if sub.isAppOfArity ``VDec.IR.Val.as64 1 then
      let a := sub.appArg!
      if a.isAppOfArity ``VDec.IR.Val.i64 1 then some a.appArg!
      else if a.isAppOfArity ``VDec.IR.Val.i32 1 then
        some (mkApp2 (mkConst ``BitVec.zeroExtend) (mkNatLit 64) a.appArg!)
      else none
    else if sub.isAppOfArity ``VDec.IR.Val.as32 1 then
      let a := sub.appArg!
      if a.isAppOfArity ``VDec.IR.Val.i32 1 then some a.appArg!
      else if a.isAppOfArity ``VDec.IR.Val.i64 1 then
        some (mkApp2 (mkConst ``BitVec.truncate) (mkNatLit 32) a.appArg!)
      else none
    else if sub.isAppOfArity ``VDec.IR.Val.as128 1 then
      let a := sub.appArg!
      if a.isAppOfArity ``VDec.IR.Val.v128 1 then some a.appArg! else none
    else if sub.isAppOfArity ``VDec.IR.Val.asFlags 1 then
      let a := sub.appArg!
      if a.isAppOfArity ``VDec.IR.Val.flags 1 then some a.appArg! else none
    else
      none

/-- Build `fun _ => 0#64` matching `evalPureOp`'s zero-alloca base argument. -/
meta def mkZeroAllocaFn : MetaM Expr := do
  let zero64 ← mkAppM ``BitVec.ofNat #[mkRawNatLit 64, mkRawNatLit 0]
  return Expr.lam `_ (mkConst ``Nat) zero64 .default

/-- Construct `List.cons (α := Val) hd tl`. -/
meta def mkValCons (hd tl : Expr) : Expr :=
  mkApp3 (mkConst ``List.cons [0]) (mkConst ``VDec.IR.Val) hd tl

/-- Extract the `i`-th element of a concrete `List.cons` spine in `O(i)` without `dsimp`. -/
meta def listConsGet? : Expr → Nat → Option Expr
  | e, i =>
      if e.isAppOfArity ``List.cons 3 then
        match i with
        | 0 => some e.getAppArgs[1]!
        | k + 1 => listConsGet? e.getAppArgs[2]! k
      else
        none

/-- Extract a concrete `List Nat` literal into `List Nat`. -/
meta partial def extractNatList? : Expr → Option (List Nat)
  | e =>
      if e.isAppOfArity ``List.nil 1 then
        some []
      else if e.isAppOfArity ``List.cons 3 then do
        let n ← e.getAppArgs[1]!.nat?
        let rest ← extractNatList? e.getAppArgs[2]!
        return n :: rest
      else
        none

/-- Build a concrete `List Val` expression from a `List Expr`. -/
meta def mkValList : List Expr → Expr
  | [] => mkApp (mkConst ``List.nil [0]) (mkConst ``VDec.IR.Val)
  | x :: xs => mkValCons x (mkValList xs)

/-- Evaluate `evalPureOp symAddr zeroFn op (envGetList env opArgs)` by indexing `env` in `O(|opArgs|)`
    and running reducible-only `whnf` (zero `Simp` / `getEqnsFor?` overhead) + `foldValAs`. -/
meta def reducePureOpHead (symAddr zeroFn op env opArgs : Expr) : MetaM Expr := do
  let smallArgs ← match extractNatList? opArgs with
    | some idxs =>
        let mut vals : List Expr := []
        let mut ok := true
        for idx in idxs do
          match listConsGet? env idx with
          | some v => vals := vals ++ [v]
          | none => ok := false; break
        if ok then pure (mkValList vals)
        else pure (mkApp2 (mkConst ``VDec.IR.envGetList) env opArgs)
    | none => pure (mkApp2 (mkConst ``VDec.IR.envGetList) env opArgs)
  let headExpr := mkApp4 (mkConst ``VDec.IR.evalPureOp) symAddr zeroFn op smallArgs
  let vRed ← withTransparency .reducible (whnf headExpr)
  return foldValAs vRed

/-- Fold concrete `Nat` literal modulo expressions (`a % b` / `Nat.mod a b`) inside an expression
    in `O(|e|)` without unfolding `BitVec` operations. Matches `pure_emit.rs` pre-folded shift
    and extract immediates (`shl64Imm`, `lsr64Imm`, `asr64Imm`, `extr64`, and 32-bit variants). -/
meta def foldNatModLits (e : Expr) : Expr :=
  e.replace fun sub =>
    if sub.isAppOfArity ``HMod.hMod 6 then
      let args := sub.getAppArgs
      match args[4]!.nat?, args[5]!.nat? with
      | some a, some b => some (mkNatLit (a % b))
      | _, _ => none
    else if sub.isAppOfArity ``Nat.mod 2 then
      let args := sub.getAppArgs
      match args[0]!.nat?, args[1]!.nat? with
      | some a, some b => some (mkNatLit (a % b))
      | _, _ => none
    else
      none

/-- Fast equality check between a reduced `Val` payload and a RHS `let` value: tries `O(1)`
    syntactic `==` (after folding concrete `Nat` `%` literals) first, then reducible-only `isDefEq`. -/
meta def fastValPayloadEq (lhsPayload rhsVal : Expr) : MetaM Bool := do
  if lhsPayload == rhsVal then return true
  let lhsFolded := foldNatModLits lhsPayload
  if lhsFolded == rhsVal then return true
  withNewMCtxDepth do
    withTransparency .reducible do
      try isDefEq lhsFolded rhsVal catch _ => pure false

/-- Extract all elements of a concrete `List.cons` / `List.nil` spine in `O(n)`. -/
meta partial def extractListElems? (e : Expr) : Option (List Expr) :=
  if e.isAppOfArity ``List.nil 1 then
    some []
  else if e.isAppOfArity ``List.cons 3 then do
    let rest ← extractListElems? e.getAppArgs[2]!
    return e.getAppArgs[1]! :: rest
  else
    none

/-- Flatten Lean's >32-element `let y := ...` list chunks and evaluate `List.reverse` on a
    concrete `List Val` spine in `O(n)` with zero `simp` overhead. -/
meta def normalizeValEnv (env : Expr) : MetaM Expr := do
  let envZ ← if (env.find? (·.isLet)).isSome then Lean.Meta.zetaReduce env else pure env
  if envZ.isAppOfArity ``List.reverse 2 then
    if let some elems := extractListElems? envZ.appArg! then
      return mkValList elems.reverse
  return envZ

/-- Extract the `(ops, term)` pair from `BasicBlock.ops (BasicBlock.mk ...)` or reduce a
    `BasicBlock` projection in `O(1)` without calling `dsimp`. -/
meta def projBasicBlockField (e : Expr) : MetaM Expr := do
  if e.isAppOfArity ``VDec.IR.BasicBlock.ops 1 then
    let arg := e.appArg!
    if arg.isAppOfArity ``VDec.IR.BasicBlock.mk 3 then
      return arg.getAppArgs[1]!
  else if e.isAppOfArity ``VDec.IR.BasicBlock.term 1 then
    let arg := e.appArg!
    if arg.isAppOfArity ``VDec.IR.BasicBlock.mk 3 then
      return arg.getAppArgs[2]!
  else if e.isAppOfArity ``VDec.IR.BasicBlock.params 1 then
    let arg := e.appArg!
    if arg.isAppOfArity ``VDec.IR.BasicBlock.mk 3 then
      return arg.getAppArgs[0]!
  let e' ← whnfCore e
  return e'

/-- Unwrap `Bind.bind m k` or `Option.bind m k` at the head of an expression in `O(1)`. -/
meta def unwrapOptionBindHead (e : Expr) : Option (Expr × Expr) :=
  if e.isAppOfArity ``Option.bind 4 then
    some (e.getAppArgs[2]!, e.getAppArgs[3]!)
  else if e.isAppOfArity ``Bind.bind 6 then
    some (e.getAppArgs[4]!, e.getAppArgs[5]!)
  else
    none

/-- Extract a concrete `BitVec 64` expression from a `Val` (`Val.i64 v` -> `v`, `Val.i32 v` -> `v.zeroExtend 64`). -/
meta def valAs64Expr (v : Expr) : MetaM Expr := do
  if v.isAppOfArity ``VDec.IR.Val.i64 1 then
    return v.appArg!
  else if v.isAppOfArity ``VDec.IR.Val.i32 1 then
    return mkApp2 (mkConst ``BitVec.zeroExtend) (mkNatLit 64) v.appArg!
  else
    return mkApp (mkConst ``VDec.IR.Val.as64) v

/-- Extract `decodeLoadVal w signed out64 bs` directly via reducible `whnf` (`O(1)`, zero `Simp`). -/
meta def reduceDecodeLoad (w signed out64 bs : Expr) : MetaM Expr := do
  let e := mkApp4 (mkConst ``VDec.IR.decodeLoadVal) w signed out64 bs
  let e' ← withTransparency .reducible (whnf e)
  return foldValAs e'

/-- Reduce `evalStateTerm` / `evalPureTerm` argument lookup `envGetList env args` in `O(|args|)`
    directly in `MetaM` without calling `dsimp` on the goal. -/
meta def evalArgsFromEnv? (env argsExpr : Expr) : MetaM (Option Expr) := do
  let argsZ ← if (argsExpr.find? (·.isLet)).isSome then Lean.Meta.zetaReduce argsExpr else pure argsExpr
  let some idxs := extractNatList? argsZ | return none
  let mut vals : List Expr := []
  for idx in idxs do
    match listConsGet? env idx with
    | some v => vals := vals ++ [v]
    | none => return none
  return some (mkValList vals)

/-- Reduce `evalCond env cond` by indexing `env` in `O(1)` and running reducible `whnf`. -/
meta def reduceEvalCond (env cond : Expr) : MetaM Expr := do
  let fn := cond.getAppFn
  let args := cond.getAppArgs
  let small : Expr :=
    if fn.isConstOf ``VDec.IR.Cond.flags && args.size == 2 then
      match args[1]!.nat? with
      | some idx =>
          match listConsGet? env idx with
          | some v => mkApp2 (mkConst ``Arm64.ConditionHolds) args[0]! (mkApp (mkConst ``VDec.IR.Val.asFlags) v)
          | none => mkApp2 (mkConst ``VDec.IR.evalCond) env cond
      | none => mkApp2 (mkConst ``VDec.IR.evalCond) env cond
    else if (fn.isConstOf ``VDec.IR.Cond.eqZero64 || fn.isConstOf ``VDec.IR.Cond.neZero64 ||
             fn.isConstOf ``VDec.IR.Cond.eqZero32 || fn.isConstOf ``VDec.IR.Cond.neZero32) && args.size == 1 then
      match args[0]!.nat? with
      | some idx =>
          match listConsGet? env idx with
          | some v => mkApp2 (mkConst ``VDec.IR.evalCond) (mkValList [v]) (mkApp fn (mkNatLit 0))
          | none => mkApp2 (mkConst ``VDec.IR.evalCond) env cond
      | none => mkApp2 (mkConst ``VDec.IR.evalCond) env cond
    else if (fn.isConstOf ``VDec.IR.Cond.bitZero64 || fn.isConstOf ``VDec.IR.Cond.bitOne64 ||
             fn.isConstOf ``VDec.IR.Cond.bitZero32 || fn.isConstOf ``VDec.IR.Cond.bitOne32) && args.size == 2 then
      match args[0]!.nat? with
      | some idx =>
          match listConsGet? env idx with
          | some v => mkApp2 (mkConst ``VDec.IR.evalCond) (mkValList [v]) (mkApp2 fn (mkNatLit 0) args[1]!)
          | none => mkApp2 (mkConst ``VDec.IR.evalCond) env cond
      | none => mkApp2 (mkConst ``VDec.IR.evalCond) env cond
    else
      mkApp2 (mkConst ``VDec.IR.evalCond) env cond
  let res ← withTransparency .reducible (whnf small)
  return foldValAs res

/-- Normalize ONLY the `ops` and `env` arguments of `evalPureOps` (flattening Lean's >32-element
    `have y := ...` / `let y := ...` list chunks, `BasicBlock.ops` projections, and `List.reverse`)
    without touching the RHS. -/
meta def normalizePureOpsHead (g : MVarId) : MetaM MVarId :=
  g.withContext do
    let target ← g.getType
    let some (eqTy, lhs, rhs) := target.eq? | return g
    if !lhs.isAppOfArity ``Option.bind 4 then return g
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!
    let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalPureOps 4 then return g
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!
    let mem := mArgs[1]!
    let ops0 := mArgs[2]!
    let env := mArgs[3]!
    let ops1 ← projBasicBlockField ops0
    let ops' ← if (ops1.find? (·.isLet)).isSome then Lean.Meta.zetaReduce ops1 else pure ops1
    let env' ← normalizeValEnv env
    if ops' == ops0 && env' == env then return g
    let m' := mkApp4 (mkConst ``VDec.Extract.evalPureOps) symAddr mem ops' env'
    let lhs' := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]! m' cont
    let target' := mkApp3 (mkConst ``Eq [1]) eqTy lhs' rhs
    g.replaceTargetDefEq target'

/-- Single-step `evalPureOps` in lockstep with a RHS `Option.map f (let x := v; body)` without
    zeta-inlining or traversing the RHS. Returns `some g'` if one `.pure` op was stepped. -/
meta def stepPureOpOne (zeroFn : Expr) (g : MVarId) : MetaM (Option MVarId) :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return none
    if !lhs.isAppOfArity ``Option.bind 4 then return none
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!
    let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalPureOps 4 then return none
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!
    let mem := mArgs[1]!
    let ops := mArgs[2]!
    let env := mArgs[3]!
    if !ops.isAppOfArity ``List.cons 3 then return none
    let headOp := ops.getAppArgs[1]!
    let rest := ops.getAppArgs[2]!
    if !headOp.isAppOfArity ``VDec.IR.Op.pure 2 then return none
    let op := headOp.getAppArgs[0]!
    let opArgs := headOp.getAppArgs[1]!
    let vRed ← reducePureOpHead symAddr zeroFn op env opArgs
    let rflHna := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``Bool) (mkConst ``Bool.true)
    -- Try lockstep `let`-matching against `Option.map f (let x := val; body)`
    if rhs.isAppOfArity ``Option.map 4 then
      let rhsArgs := rhs.getAppArgs
      let αR := rhsArgs[0]!
      let βR := rhsArgs[1]!
      let f := rhsArgs[2]!
      let inner := rhsArgs[3]!
      if let Expr.letE n ty val body _ := inner then
        if let some valCtor := classifyValTy ty then
          if vRed.isAppOfArity valCtor 1 then
            let eqOk ← fastValPayloadEq vRed.appArg! val
            if eqOk then
              let lemName := match valCtor with
                | ``VDec.IR.Val.i64 => ``VDec.Extract.evalPureOps_pure_let64_map
                | ``VDec.IR.Val.i32 => ``VDec.Extract.evalPureOps_pure_let32_map
                | ``VDec.IR.Val.v128 => ``VDec.Extract.evalPureOps_pure_let128_map
                | _ => ``VDec.Extract.evalPureOps_pure_letFlags_map
              let rhsBody := Expr.lam n ty body .default
              let expected := mkApp (mkConst valCtor) val
              let rflHv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``VDec.IR.Val) expected
              let newEnv := mkValCons (mkApp (mkConst valCtor) (.bvar 0)) env
              let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
                (mkApp4 (mkConst ``VDec.Extract.evalPureOps) symAddr mem rest newEnv) cont
              let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f body
              let nextType := Expr.forallE n ty (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
              let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
              let proof := mkAppN (mkConst lemName)
                #[αR, f, symAddr, mem, op, opArgs, rest, env, cont, val, rhsBody, rflHna, rflHv, mvarRest]
              g.assign proof
              let (_, g') ← mvarRest.mvarId!.intro1P
              return some g'
    -- Fallback: LHS-only head reduction (dead op or `let`-free RHS); never touches RHS.
    let rflHv := mkApp2 (mkConst ``Eq.refl [1]) (mkConst ``VDec.IR.Val) vRed
    let newEnv := mkValCons vRed env
    let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
      (mkApp4 (mkConst ``VDec.Extract.evalPureOps) symAddr mem rest newEnv) cont
    let nextType := mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) lhsArgs[1]!) newLhs rhs
    let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
    let proof := mkAppN (mkConst ``VDec.Extract.evalPureOps_pure_step_val_map)
      #[lhsArgs[1]!, symAddr, mem, op, opArgs, rest, env, cont, vRed, rhs, rflHna, rflHv, mvarRest]
    g.assign proof
    return some mvarRest.mvarId!

/-- Match post-load `let` binding(s) on the RHS against head(s) of `evalPureOps`'s `env`. -/
meta def stepPureHeadLet (idx : Nat) (g : MVarId) : MetaM MVarId :=
  g.withContext do
    let target ← g.getType
    let some (_, lhs, rhs) := target.eq? | return g
    if !lhs.isAppOfArity ``Option.bind 4 || !rhs.isAppOfArity ``Option.map 4 then return g
    let lhsArgs := lhs.getAppArgs
    let m := lhsArgs[2]!
    let cont := lhsArgs[3]!
    if !m.isAppOfArity ``VDec.Extract.evalPureOps 4 then return g
    let mArgs := m.getAppArgs
    let symAddr := mArgs[0]!
    let mem := mArgs[1]!
    let ops := mArgs[2]!
    let env := mArgs[3]!
    let rhsArgs := rhs.getAppArgs
    let αR := rhsArgs[0]!
    let βR := rhsArgs[1]!
    let f := rhsArgs[2]!
    let inner := rhsArgs[3]!
    let Expr.letE n ty val body _ := inner | return g
    if idx == 0 then
      if !env.isAppOfArity ``List.cons 3 then return g
      let hd := env.getAppArgs[1]!
      let tl := env.getAppArgs[2]!
      let some valCtor := classifyValTy ty | return g
      if !hd.isAppOfArity valCtor 1 then return g
      let hdVal := hd.appArg!
      let eqOk ← withNewMCtxDepth do try isDefEq hdVal val catch _ => pure false
      if !eqOk then return g
      let lemName := match valCtor with
        | ``VDec.IR.Val.i64 => ``VDec.Extract.evalPureOps_head_let64_map
        | ``VDec.IR.Val.i32 => ``VDec.Extract.evalPureOps_head_let32_map
        | _ => ``VDec.Extract.evalPureOps_head_let128_map
      if valCtor == ``VDec.IR.Val.flags then return g
      let rhsBody := Expr.lam n ty body .default
      let rflHv := mkApp2 (mkConst ``Eq.refl [1]) ty val
      let newEnv := mkValCons (mkApp (mkConst valCtor) (.bvar 0)) tl
      let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
        (mkApp4 (mkConst ``VDec.Extract.evalPureOps) symAddr mem ops newEnv) cont
      let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f body
      let nextType := Expr.forallE n ty (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
      let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
      let proof := mkAppN (mkConst lemName)
        #[αR, f, symAddr, mem, ops, tl, cont, hdVal, val, rhsBody, rflHv, mvarRest]
      g.assign proof
      let (_, g') ← mvarRest.mvarId!.intro1P
      return g'
    else
      -- idx == 1 (`lo` word of `loadPair64` at `vHi :: .i64 val :: tl`)
      if !env.isAppOfArity ``List.cons 3 then return g
      let vHi := env.getAppArgs[1]!
      let env1 := env.getAppArgs[2]!
      if !env1.isAppOfArity ``List.cons 3 then return g
      let hd1 := env1.getAppArgs[1]!
      let tl := env1.getAppArgs[2]!
      if classifyValTy ty != some ``VDec.IR.Val.i64 then return g
      if !hd1.isAppOfArity ``VDec.IR.Val.i64 1 then return g
      let hdVal := hd1.appArg!
      let eqOk ← withNewMCtxDepth do try isDefEq hdVal val catch _ => pure false
      if !eqOk then return g
      let rhsBody := Expr.lam n ty body .default
      let rflHv := mkApp2 (mkConst ``Eq.refl [1]) ty val
      let newEnv := mkValCons vHi (mkValCons (mkApp (mkConst ``VDec.IR.Val.i64) (.bvar 0)) tl)
      let newLhs := mkApp4 (mkConst ``Option.bind [0, 0]) lhsArgs[0]! lhsArgs[1]!
        (mkApp4 (mkConst ``VDec.Extract.evalPureOps) symAddr mem ops newEnv) cont
      let newRhs := mkApp4 (mkConst ``Option.map [0, 0]) αR βR f body
      let nextType := Expr.forallE n ty (mkApp3 (mkConst ``Eq [1]) (mkApp (mkConst ``Option [0]) βR) newLhs newRhs) .default
      let mvarRest ← mkFreshExprSyntheticOpaqueMVar nextType
      let proof := mkAppN (mkConst ``VDec.Extract.evalPureOps_head1_let64_map)
        #[αR, f, symAddr, mem, ops, vHi, tl, cont, hdVal, val, rhsBody, rflHv, mvarRest]
      g.assign proof
      let (_, g') ← mvarRest.mvarId!.intro1P
      return g'

end Meta

end MetaHelpers

/-- Step through a contiguous run of `.pure` ops in `evalPureOps` in lockstep with shallow `let`
    bindings (`O(1)` per op, zero DAG-to-tree inlining, zero RHS traversal). -/
elab "ir_pure_blk_ops" : tactic => do
  let g0 ← Lean.Elab.Tactic.getMainGoal
  let g0 ← VDec.Extract.Meta.normalizePureOpsHead g0
  let zeroFn ← VDec.Extract.Meta.mkZeroAllocaFn
  let mut g := g0
  let mut stepped := false
  while true do
    match ← VDec.Extract.Meta.stepPureOpOne zeroFn g with
    | some g' => g := g'; stepped := true
    | none => break
  Lean.Elab.Tactic.replaceMainGoal [g]
  if !stepped then
    -- Standalone `evalPureOps ... = ...` without outer `Option.bind`
    Lean.Elab.Tactic.evalTactic (← `(tactic| (
      try dsimp (config := { zeta := false }) only [List.reverse, List.reverseAux, List.append, Bind.bind]
      repeat (
        rw [evalPureOps_pure_step (hna := rfl)]
        dsimp (config := { zeta := false }) only [evalPureOp, envGet, envGetList, Val.as64, Val.as32, Val.as128, Val.asFlags]))))

elab "ir_pure_head_let" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  let g' ← VDec.Extract.Meta.stepPureHeadLet 0 g
  Lean.Elab.Tactic.replaceMainGoal [g']

elab "ir_pure_headPair_let" : tactic => do
  let g ← Lean.Elab.Tactic.getMainGoal
  let g1 ← VDec.Extract.Meta.stepPureHeadLet 1 g
  let g2 ← VDec.Extract.Meta.stepPureHeadLet 0 g1
  Lean.Elab.Tactic.replaceMainGoal [g2]

/-- Step across a single `Op.load` in `evalPureOps` and match it against the corresponding `let ←`
    load in `<fn>PureBlk*`, then reduce any following `.pure` ops. -/
macro "ir_pure_blk_load" : tactic => `(tactic| (
  rw [evalPureOps_load_step]
  dsimp (config := { zeta := false }) only [envGet, Val.as64, Val.as32, Val.as128, Val.asFlags]
  refine option_bind_bind_congr_map _ _ _ _ _ fun _ => ?_
  dsimp (config := { zeta := false }) only [decodeLoadVal]
  ir_pure_head_let
  ir_pure_blk_ops))

/-- Step across a single `Op.loadPair64` in `evalPureOps` and match it against the corresponding
    `readMemRegions16` bind in shallow extracted code, then reduce any following `.pure` ops. -/
macro "ir_pure_blk_loadPair64" : tactic => `(tactic| (
  rw [evalPureOps_loadPair64_step]
  dsimp (config := { zeta := false }) only [envGet, Val.as64, Val.as32, Val.as128, Val.asFlags]
  refine option_bind_bind_congr_map _ _ _ _ _ fun _ => ?_
  ir_pure_headPair_let
  ir_pure_blk_ops))

/-- Step across a single `Op.loadD` in `evalPureOps` and match it against the corresponding
    `readMemRegions ... .X64` bind in shallow extracted code, then reduce any following `.pure` ops. -/
macro "ir_pure_blk_loadD" : tactic => `(tactic| (
  rw [evalPureOps_loadD_step]
  dsimp (config := { zeta := false }) only [envGet, Val.as64, Val.as32, Val.as128, Val.asFlags]
  refine option_bind_bind_congr_map _ _ _ _ _ fun _ => ?_
  ir_pure_head_let
  ir_pure_blk_ops))

/-- Left-identity for `Option.bind` (avoids unfolding `Option.bind` into a `match` in the kernel). -/
theorem option_bind_some_left {α β : Type} (a : α) (f : α → Option β) :
    (some a).bind f = f a := rfl

/-- Close a `.ret` terminator block after all `.pure` and `.load` ops have been stepped. -/
macro "ir_pure_blk_ret" : tactic => `(tactic| (
  rw [evalPureOps_nil, option_bind_some_left] <;> rfl))

/-- Reduce the final `evalPureOps []` and `(some env).bind k` terminator step via `rw` + `dsimp`. -/
macro "ir_pure_blk_term" : tactic => `(tactic| (
  rw [evalPureOps_nil, option_bind_some_left] <;>
  dsimp only [
    evalCond, envGet, envGetList,
    Val.as64, Val.as32, Val.as128, Val.asFlags
  ]))

/-- Single-block reduction tactic for `evalPureFuel_succ` / `evalPureOps` (does not unfold recursive
    `evalPureFuel` calls, making it safe for fuel-indexed loop proofs). -/
macro "ir_extract_step" : tactic => `(tactic| (
  simp only [
    evalPureOps, evalPureOp, evalCond,
    envGet, envGetList,
    Val.as64, Val.as32, Val.as128, Val.asFlags,
    List.reverse, List.reverseAux, List.append,
    List.getElem?_cons_zero, List.getElem?_cons_succ,
    Option.bind_some, Bind.bind, Pure.pure, Option.bind
  ]))

/-- Reduce `evalPure` / `evalPureFuel` / `evalPureOps` / `evalPureOp` / `evalCond` and De Bruijn
    environment lookups on a concrete acyclic `IRFn` without unfolding symbolic arithmetic or memory reads. -/
macro "ir_extract_eq" : tactic => `(tactic| (
  simp only [
    evalPure, evalPureFuel, evalPureOps, evalPureOp, evalCond,
    envGet, envGetList,
    Val.as64, Val.as32, Val.as128, Val.asFlags,
    List.reverse, List.reverseAux, List.append,
    List.getElem?_cons_zero, List.getElem?_cons_succ,
    Option.bind_some, Bind.bind, Pure.pure, Option.bind
  ]))

end VDec.Extract
