/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.World
public import ProofLib.Pure.Slice
public import ProofLib.VDec.IR.Syntax
import ProofLib.Sep.Tactics
import ProofLib.Sep.Focus

/-!
# Shallow-over-Deep `LowIR` Weakest Precondition into `Carbon.SepProp` (`VDec.IR.WP`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Design**:
  - `wpOps`, `wpTerm`, and `wpBlock` interpret deep `LowIR` syntax directly into `Carbon.SepProp`
    with zero secondary heap model and zero `env.get`/`Env.set` simplification overhead.
  - `IRReaches` is defined inductively (least fixpoint), so total-correctness transfer to
    `Carbon.Reaches` is direct structural induction with zero fuel or stuttering arguments.
-/

public section

set_option autoImplicit false

namespace VDec.IR

open Arm64 Arm64.Process Carbon

/-- Function contract at the `LowIR` level: pure argument/return `Val` lists + `Carbon.SepProp` heap. -/
structure IRCallSpec where
  pre : List Val → SepProp
  post : List Val → List Val → SepProp

/-- Environment mapping interned `SymId`s and indirect target addresses to callable `IRCallSpec`s. -/
structure CalleeEnv where
  symAddr : SymId → BitVec 64
  hasCall : SymId → IRCallSpec → Prop
  hasCallAddr : BitVec 64 → IRCallSpec → Prop := fun _ _ => False

/-- Single-operation step relation for `LowIR` weakest preconditions. -/
@[expose, reducible] def wpOpStep (callees : CalleeEnv) (allocaBase : AllocaId → BitVec 64) :
    Op → List Val → SepProp → (List Val → SepProp → Prop) → Prop
  | .pure op args, env, P, k =>
      let v := evalPureOp callees.symAddr allocaBase op (envGetList env args)
      k (v :: env) P
  | .undef64, env, P, k =>
      ∀ v : BitVec 64, k (.i64 v :: env) P
  | .load w signed out64 addrIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      ∃ (dq : Dfrac) (bs : List (BitVec 8)) (R : SepProp),
        bs.length = w.bytes ∧
        (P ⊢ ptsTo addr dq bs ∗ R) ∧
        k (decodeLoadVal w signed out64 bs :: env) (ptsTo addr dq bs ∗ R)
  | .loadPair64 addrIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      ∃ (dq : Dfrac) (bs1 bs2 : List (BitVec 8)) (R : SepProp),
        bs1.length = 8 ∧ bs2.length = 8 ∧
        (P ⊢ ptsTo addr dq bs1 ∗ ptsTo (addr + 8#64) dq bs2 ∗ R) ∧
        k (.i64 (Arm64.word64OfBytesLE bs2 0) :: .i64 (Arm64.word64OfBytesLE bs1 0) :: env)
          (ptsTo addr dq bs1 ∗ ptsTo (addr + 8#64) dq bs2 ∗ R)
  | .loadD addrIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      ∃ (dq : Dfrac) (bs : List (BitVec 8)) (R : SepProp),
        bs.length = 8 ∧
        (P ⊢ ptsTo addr dq bs ∗ R) ∧
        k (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env)
          (ptsTo addr dq bs ∗ R)
  | .loadQ addrIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      ∃ (dq : Dfrac) (bs : List (BitVec 8)) (R : SepProp),
        bs.length = 16 ∧
        (P ⊢ ptsTo addr dq bs ∗ R) ∧
        k (.v128 (Arm64.word128OfBytesLE bs 0) :: env)
          (ptsTo addr dq bs ∗ R)
  | .loadPairQ addrIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      ∃ (dq : Dfrac) (bs1 bs2 : List (BitVec 8)) (R : SepProp),
        bs1.length = 16 ∧ bs2.length = 16 ∧
        (P ⊢ ptsTo addr dq bs1 ∗ ptsTo (addr + 16#64) dq bs2 ∗ R) ∧
        k (.v128 (Arm64.word128OfBytesLE bs2 0) :: .v128 (Arm64.word128OfBytesLE bs1 0) :: env)
          (ptsTo addr dq bs1 ∗ ptsTo (addr + 16#64) dq bs2 ∗ R)
  | .loadVecN q n addrIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let total := n * (if q then 16 else 8)
      ∃ (dq : Dfrac) (bs : List (BitVec 8)) (R : SepProp),
        bs.length = total ∧
        (P ⊢ ptsTo addr dq bs ∗ R) ∧
        k ((decodeVecN q n bs).reverse ++ env) (ptsTo addr dq bs ∗ R)
  | .store w addrIdx valIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let bsNew := encodeStoreVal w (envGet env valIdx)
      ∃ (R : SepProp),
        ((P ⊢ ptsToUninit addr w.bytes ∗ R) ∨
          (∃ oldBs : List (BitVec 8), oldBs.length = w.bytes ∧ (P ⊢ ptsTo addr .full oldBs ∗ R))) ∧
        k env (ptsTo addr .full bsNew ∗ R)
  | .storePair64 addrIdx val1Idx val2Idx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let bs1 := leBytes64 (envGet env val1Idx).as64
      let bs2 := leBytes64 (envGet env val2Idx).as64
      ∃ (R : SepProp),
        (P ⊢ |==> (ptsToUninit addr 16 ∗ R)) ∧
        k env (ptsTo addr .full bs1 ∗ ptsTo (addr + 8#64) .full bs2 ∗ R)
  | .storeD addrIdx valIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let bsNew := leBytes64 ((envGet env valIdx).as128.truncate 64)
      ∃ (R : SepProp),
        ((P ⊢ ptsToUninit addr 8 ∗ R) ∨
          (∃ oldBs : List (BitVec 8), oldBs.length = 8 ∧ (P ⊢ ptsTo addr .full oldBs ∗ R))) ∧
        k env (ptsTo addr .full bsNew ∗ R)
  | .storeQ addrIdx valIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let bsNew := leBytes128 (envGet env valIdx).as128
      ∃ (R : SepProp),
        ((P ⊢ ptsToUninit addr 16 ∗ R) ∨
          (∃ oldBs : List (BitVec 8), oldBs.length = 16 ∧ (P ⊢ ptsTo addr .full oldBs ∗ R))) ∧
        k env (ptsTo addr .full bsNew ∗ R)
  | .storePairQ addrIdx val1Idx val2Idx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let bs1 := leBytes128 (envGet env val1Idx).as128
      let bs2 := leBytes128 (envGet env val2Idx).as128
      ∃ (R : SepProp),
        (P ⊢ |==> (ptsToUninit addr 32 ∗ R)) ∧
        k env (ptsTo addr .full bs1 ∗ ptsTo (addr + 16#64) .full bs2 ∗ R)
  | .storeVecN q addrIdx valIdxs, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let bsNew := encodeVecN q (envGetList env valIdxs)
      let total := valIdxs.length * (if q then 16 else 8)
      ∃ (R : SepProp),
        ((P ⊢ ptsToUninit addr total ∗ R) ∨
          (∃ oldBs : List (BitVec 8), oldBs.length = total ∧ (P ⊢ ptsTo addr .full oldBs ∗ R))) ∧
        k env (ptsTo addr .full bsNew ∗ R)
  | .loadAtomic w out64 addrIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      w.isAligned addr = true ∧
      ∃ (dq : Dfrac) (bs : List (BitVec 8)) (R : SepProp),
        bs.length = w.bytes ∧
        (P ⊢ ptsTo addr dq bs ∗ R) ∧
        k (decodeLoadVal w false out64 bs :: env) (ptsTo addr dq bs ∗ R)
  | .storeAtomic w addrIdx valIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let bsNew := encodeStoreVal w (envGet env valIdx)
      w.isAligned addr = true ∧
      ∃ (R : SepProp),
        (P ⊢ |==> (ptsToUninit addr w.bytes ∗ R)) ∧
        k env (ptsTo addr .full bsNew ∗ R)
  | .atomicRmw op w out64 addrIdx valIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let argVal := envGet env valIdx
      w.isAligned addr = true ∧
      ∃ (oldBs : List (BitVec 8)) (R : SepProp),
        oldBs.length = w.bytes ∧
        (P ⊢ ptsTo addr .full oldBs ∗ R) ∧
        k (decodeLoadVal w false out64 oldBs :: env)
          (ptsTo addr .full (encodeAtomicRmwBytes op w oldBs argVal) ∗ R)
  | .cas w out64 addrIdx cmpIdx newValIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let cmpVal := envGet env cmpIdx
      let newVal := envGet env newValIdx
      w.isAligned addr = true ∧
      ∃ (oldBs : List (BitVec 8)) (R : SepProp),
        oldBs.length = w.bytes ∧
        (P ⊢ ptsTo addr .full oldBs ∗ R) ∧
        k (decodeLoadVal w false out64 oldBs :: env)
          (ptsTo addr .full (encodeCasBytes w oldBs cmpVal newVal) ∗ R)
  | .stxr w addrIdx valIdx, env, P, k =>
      let addr := (envGet env addrIdx).as64
      let bsNew := encodeStoreVal w (envGet env valIdx)
      w.isAligned addr = true ∧
      ∃ (fuel : Nat) (oldBs : List (BitVec 8)) (R : SepProp),
        oldBs.length = w.bytes ∧
        (P ⊢ ptsTo addr .full oldBs ∗ exclFuel fuel ∗ R) ∧
        k (.i32 0#32 :: env) (ptsTo addr .full bsNew ∗ exclFuel fuel ∗ R) ∧
        (0 < fuel → k (.i32 1#32 :: env) (ptsTo addr .full oldBs ∗ exclFuel (fuel - 1) ∗ R))
  | .call sym argIdxs retCount, env, P, k =>
      let argVals := envGetList env argIdxs
      ∃ (spec : IRCallSpec) (R : SepProp),
        callees.hasCall sym spec ∧
        (P ⊢ spec.pre argVals ∗ R) ∧
        (∀ retVals : List Val, retVals.length = retCount →
          (∀ v ∈ retVals, ∃ x : BitVec 64, v = .i64 x) →
          k (retVals.reverse ++ env) (spec.post argVals retVals ∗ R))
  | .callIndirect targetIdx argIdxs retCount, env, P, k =>
      let target := (envGet env targetIdx).as64
      let argVals := envGetList env argIdxs
      ∃ (spec : IRCallSpec) (R : SepProp),
        callees.hasCallAddr target spec ∧
        (P ⊢ spec.pre argVals ∗ R) ∧
        (∀ retVals : List Val, retVals.length = retCount →
          (∀ v ∈ retVals, ∃ x : BitVec 64, v = .i64 x) →
          k (retVals.reverse ++ env) (spec.post argVals retVals ∗ R))

/-- Weakest precondition for a straight-line sequence of `LowIR` operations, with mid-block
    consequence, basic update, pure-left, existential-left, and uninitialized-memory
    materialization structural rules. -/
inductive wpOps (callees : CalleeEnv) (allocaBase : AllocaId → BitVec 64) :
    List Op → List Val → SepProp → (List Val → SepProp → Prop) → Prop where
  | nil {env P k} : k env P → wpOps callees allocaBase [] env P k
  | step {op rest env P} {k K : List Val → SepProp → Prop} :
      wpOpStep callees allocaBase op env P K →
      (∀ env' P', K env' P' → wpOps callees allocaBase rest env' P' k) →
      wpOps callees allocaBase (op :: rest) env P k
  | conseq {ops env P Q k} :
      (P ⊢ Q) → wpOps callees allocaBase ops env Q k → wpOps callees allocaBase ops env P k
  | bupd {ops env P k} :
      wpOps callees allocaBase ops env P k → wpOps callees allocaBase ops env (|==> P) k
  | pure_left {ops env} {φ : Prop} {P k} :
      (φ → wpOps callees allocaBase ops env P k) → wpOps callees allocaBase ops env (⌜φ⌝ ∗ P) k
  | exists_left {α : Type} {ops env} {f : α → SepProp} {k} :
      (∀ x : α, wpOps callees allocaBase ops env (f x) k) →
      wpOps callees allocaBase ops env (∃ₛ x, f x) k
  | materialize_uninit {ops env R k} (addr : BitVec 64) (len : Nat) :
      (∀ bs : List (BitVec 8), bs.length = len →
        wpOps callees allocaBase ops env (ptsTo addr .full bs ∗ R) k) →
      wpOps callees allocaBase ops env (ptsToUninit addr len ∗ R) k

/-- Direct single-op step constructor instantiating the continuation predicate to `wpOps`. -/
theorem wpOps_step {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {op : Op} {rest : List Op} {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop}
    (h : wpOpStep callees allocaBase op env P (fun env' P' => wpOps callees allocaBase rest env' P' k)) :
    wpOps callees allocaBase (op :: rest) env P k :=
  .step h (fun _ _ h' => h')

/-- Weakest precondition for a multi-way `Term.switch` terminator over concrete `v : BitVec 64`. -/
@[expose] def wpSwitch (onJump : BlockId → List Val → SepProp → Prop)
    (env : List Val) (v : BitVec 64) (P : SepProp) :
    List (BitVec 64 × BlockId × List Nat) → Prop
  | [] => False
  | (k, tgt, args) :: rest =>
      (v = k → onJump tgt (envGetList env args) P) ∧
      (v ≠ k → wpSwitch onJump env v P rest)

/-- Ownership of all escaped `alloca` buffers at entry/exit of `fn`. -/
@[expose] def allocasUninit (allocaBase : AllocaId → BitVec 64) : List Nat → Nat → SepProp
  | [], _ => emp
  | sz :: rest, idx => ptsToUninit (allocaBase idx) sz ∗ allocasUninit allocaBase rest (idx + 1)

/-- Weakest precondition for a basic-block terminator.
    When `allocas` is non-empty, `.tailCall` and `.tailCallIndirect` reclaim
    `allocasUninit allocaBase allocas 0` before transferring control and check the
    callee's return against `onTailRet`. -/
@[expose, reducible] def wpTerm (callees : CalleeEnv)
    (onJump : BlockId → List Val → SepProp → Prop)
    (onRet : List Val → SepProp → Prop)
    (t : Term) (env : List Val) (P : SepProp)
    (allocas : List Nat := [])
    (allocaBase : AllocaId → BitVec 64 := fun _ => 0#64)
    (onTailRet : List Val → SepProp → Prop := onRet) : Prop :=
  match t with
  | .jump target argIdxs =>
      onJump target (envGetList env argIdxs) P
  | .condBr c tTarget tArgs fTarget fArgs =>
      (evalCond env c = true → onJump tTarget (envGetList env tArgs) P) ∧
      (evalCond env c = false → onJump fTarget (envGetList env fArgs) P)
  | .ret valIdxs =>
      onRet (envGetList env valIdxs) P
  | .tailCall sym argIdxs =>
      let argVals := envGetList env argIdxs
      match allocas with
      | [] =>
          ∃ (spec : IRCallSpec) (R : SepProp),
            callees.hasCall sym spec ∧
            (P ⊢ spec.pre argVals ∗ R) ∧
            (∀ retVals : List Val, onRet retVals (spec.post argVals retVals ∗ R))
      | _ :: _ =>
          ∃ (spec : IRCallSpec) (R : SepProp),
            callees.hasCall sym spec ∧
            (P ⊢ spec.pre argVals ∗ allocasUninit allocaBase allocas 0 ∗ R) ∧
            (∀ retVals : List Val, onTailRet retVals (spec.post argVals retVals ∗ R))
  | .callNoRet sym argIdxs =>
      let argVals := envGetList env argIdxs
      ∃ (spec : IRCallSpec) (R : SepProp),
        callees.hasCall sym spec ∧
        (P ⊢ spec.pre argVals ∗ R) ∧
        (∀ retVals : List Val, spec.post argVals retVals ⊢ ⌜False⌝)
  | .tailCallIndirect targetIdx argIdxs =>
      let target := (envGet env targetIdx).as64
      let argVals := envGetList env argIdxs
      match allocas with
      | [] =>
          ∃ (spec : IRCallSpec) (R : SepProp),
            callees.hasCallAddr target spec ∧
            (P ⊢ spec.pre argVals ∗ R) ∧
            (∀ retVals : List Val, onRet retVals (spec.post argVals retVals ∗ R))
      | _ :: _ =>
          ∃ (spec : IRCallSpec) (R : SepProp),
            callees.hasCallAddr target spec ∧
            (P ⊢ spec.pre argVals ∗ allocasUninit allocaBase allocas 0 ∗ R) ∧
            (∀ retVals : List Val, onTailRet retVals (spec.post argVals retVals ∗ R))
  | .switch scrut cases =>
      wpSwitch onJump env (envGet env scrut).as64 P cases
  | .unreachable => False

/-- Weakest precondition for a complete `BasicBlock` starting with block arguments `args`
    (passed in parameter order; reversed into the De Bruijn environment so param `k` has index
    `params.length - 1 - k` at block entry). -/
@[expose, reducible] def wpBlock (callees : CalleeEnv) (allocaBase : AllocaId → BitVec 64)
    (b : BasicBlock)
    (onJump : BlockId → List Val → SepProp → Prop)
    (onRet : List Val → SepProp → Prop)
    (args : List Val) (P : SepProp)
    (allocas : List Nat := [])
    (onTailRet : List Val → SepProp → Prop := onRet) : Prop :=
  wpOps callees allocaBase b.ops args.reverse P fun env' P' =>
    wpTerm callees onJump onRet b.term env' P' allocas allocaBase onTailRet

/-- Core total-correctness inductive Hoare judgment for `LowIR` with explicit `post` (normal
    return) and `tailPost` (tail-call return when `fn.allocas` is non-empty). Both postconditions
    are inductive parameters so structural `induction` works on arbitrary expressions. -/
inductive IRReachesCore (fn : IRFn) (callees : CalleeEnv) (allocaBase : AllocaId → BitVec 64)
    (post tailPost : List Val → SepProp) : BlockId → List Val → SepProp → Prop where
  | conseq {bid args P P'} :
      (P ⊢ P') →
      IRReachesCore fn callees allocaBase post tailPost bid args P' →
      IRReachesCore fn callees allocaBase post tailPost bid args P
  | bupd {bid args P P'} :
      (P ⊢ |==> P') →
      IRReachesCore fn callees allocaBase post tailPost bid args P' →
      IRReachesCore fn callees allocaBase post tailPost bid args P
  | pure_left {bid args} {φ : Prop} {P} :
      (φ → IRReachesCore fn callees allocaBase post tailPost bid args P) →
      IRReachesCore fn callees allocaBase post tailPost bid args (⌜φ⌝ ∗ P)
  | exists_left {α : Type} {bid args} {Φ : α → SepProp} :
      (∀ x, IRReachesCore fn callees allocaBase post tailPost bid args (Φ x)) →
      IRReachesCore fn callees allocaBase post tailPost bid args (∃ₛ x, Φ x)
  | materialize_uninit {bid args R} (addr : BitVec 64) (len : Nat) :
      (∀ bs : List (BitVec 8), bs.length = len →
        IRReachesCore fn callees allocaBase post tailPost bid args (ptsTo addr .full bs ∗ R)) →
      IRReachesCore fn callees allocaBase post tailPost bid args (ptsToUninit addr len ∗ R)
  | step_block {bid args P} {b : BasicBlock} {K : BlockId → List Val → SepProp → Prop} :
      fn.blocks[bid]? = some b →
      wpBlock callees allocaBase b K (fun retVals P' => P' ⊢ |==> post retVals) args P
        fn.allocas (fun retVals P' => P' ⊢ |==> tailPost retVals) →
      (∀ nextBid nextArgs P', K nextBid nextArgs P' →
        IRReachesCore fn callees allocaBase post tailPost nextBid nextArgs P') →
      IRReachesCore fn callees allocaBase post tailPost bid args P

/-- Total-correctness inductive Hoare judgment for `LowIR`:
    starting at block `bid` with arguments `args` and heap `P`, execution terminates at a `ret`
    satisfying `post retVals` (or at a tail call with non-empty `fn.allocas` reclaiming allocas
    and satisfying `tailPost retVals`, defaulting to `post`). -/
abbrev IRReaches (fn : IRFn) (callees : CalleeEnv) (allocaBase : AllocaId → BitVec 64)
    (post : List Val → SepProp) (bid : BlockId) (args : List Val) (P : SepProp)
    (tailPost : List Val → SepProp := post) : Prop :=
  IRReachesCore fn callees allocaBase post tailPost bid args P

theorem IRReaches.conseq {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P P' : SepProp}
    (hpre : P ⊢ P')
    (h : IRReaches fn callees allocaBase post bid args P' tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost :=
  IRReachesCore.conseq hpre h

theorem IRReaches.bupd {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P P' : SepProp}
    (hupd : P ⊢ |==> P')
    (h : IRReaches fn callees allocaBase post bid args P' tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost :=
  IRReachesCore.bupd hupd h

theorem IRReaches.pure_left {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {φ : Prop}
    {P : SepProp}
    (h : φ → IRReaches fn callees allocaBase post bid args P tailPost) :
    IRReaches fn callees allocaBase post bid args (⌜φ⌝ ∗ P) tailPost :=
  IRReachesCore.pure_left h

theorem IRReaches.exists_left {α : Sort _} {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {Φ : α → SepProp}
    (h : ∀ x, IRReaches fn callees allocaBase post bid args (Φ x) tailPost) :
    IRReaches fn callees allocaBase post bid args (∃ₛ x, Φ x) tailPost := by
  have hent : (∃ₛ x : α, Φ x) ⊢ ∃ₛ (p : { P : SepProp // ∃ x : α, Φ x = P }), p.val :=
    sepExists_elim fun x =>
      sepExists_intro (fun p : { P : SepProp // ∃ y : α, Φ y = P } => p.val) ⟨Φ x, x, rfl⟩
  refine IRReachesCore.conseq hent (IRReachesCore.exists_left fun p => ?_)
  obtain ⟨P, x, rfl⟩ := p
  exact h x

/-- Materialize `ptsToUninit addr len` into `ptsTo addr .full bs` (`bs.length = len`) inside
    `IRReaches`, preserving frame `R`. -/
theorem IRReaches.materialize_uninit {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {R : SepProp}
    (addr : BitVec 64) (len : Nat)
    (h : ∀ bs : List (BitVec 8), bs.length = len →
      IRReaches fn callees allocaBase post bid args (ptsTo addr .full bs ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args (ptsToUninit addr len ∗ R) tailPost :=
  IRReachesCore.materialize_uninit addr len h

/-- Materialize `ptsToUninit addr len` from any precondition `P ⊢ ptsToUninit addr len ∗ R`
    inside `IRReaches`. -/
theorem IRReaches.materialize_uninit_pre {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {P R : SepProp}
    (addr : BitVec 64) (len : Nat)
    (hent : P ⊢ ptsToUninit addr len ∗ R)
    (h : ∀ bs : List (BitVec 8), bs.length = len →
      IRReaches fn callees allocaBase post bid args (ptsTo addr .full bs ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost :=
  IRReachesCore.conseq hent (IRReachesCore.materialize_uninit addr len h)

/-- Split a spatial disjunction `P1 ∨ₛ P2` at the precondition of `IRReaches`. -/
theorem IRReaches.or_left {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P1 P2 : SepProp}
    (h1 : IRReaches fn callees allocaBase post bid args P1 tailPost)
    (h2 : IRReaches fn callees allocaBase post bid args P2 tailPost) :
    IRReaches fn callees allocaBase post bid args (P1 ∨ₛ P2) tailPost :=
  IRReachesCore.conseq
    (sepOr_elim
      (sepExists_intro (fun b : Bool => if b then P1 else P2) true)
      (sepExists_intro (fun b : Bool => if b then P1 else P2) false))
    (IRReachesCore.exists_left fun b => by cases b <;> assumption)

/-- Split a framed spatial disjunction `(P1 ∨ₛ P2) ∗ R` at the precondition of `IRReaches`. -/
theorem IRReaches.or_left_frame {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P1 P2 R : SepProp}
    (h1 : IRReaches fn callees allocaBase post bid args (P1 ∗ R) tailPost)
    (h2 : IRReaches fn callees allocaBase post bid args (P2 ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args ((P1 ∨ₛ P2) ∗ R) tailPost :=
  IRReachesCore.conseq (Entails.of_eq (sepOr_sepConj_left P1 P2 R)) (IRReaches.or_left h1 h2)

/-- Pure invariants guaranteed for every stack-allocated buffer `i` of `fn`:
    non-null (`≠ 0`), 8-byte alignment (`% 8 = 0`), and no 64-bit wraparound
    (`toNat + sz ≤ USER_VA_LIMIT`). -/
@[expose] def AllocaBaseOk (allocas : List Nat) (allocaBase : AllocaId → BitVec 64) : Prop :=
  ∀ (i sz : Nat), allocas[i]? = some sz →
    allocaBase i ≠ 0#64 ∧
    (allocaBase i).toNat % 8 = 0 ∧
    (allocaBase i).toNat + sz ≤ USER_VA_LIMIT

/-- Alignment-agnostic stack-alloca invariants guaranteed for every stack-allocated buffer `i`
    of `fn`: non-null (`≠ 0`) and no 64-bit wraparound (`toNat + sz ≤ USER_VA_LIMIT`).
    Unlike `AllocaBaseOk`, this does not require 8-byte alignment, so it holds for 4-byte- or
    1-byte-aligned C/Rust stack locals (`int`, `struct qoi_desc`, `[u8; N]`, etc.). -/
@[expose] def AllocaBaseBoundsOk (allocas : List Nat) (allocaBase : AllocaId → BitVec 64) : Prop :=
  ∀ (i sz : Nat), allocas[i]? = some sz →
    allocaBase i ≠ 0#64 ∧
    (allocaBase i).toNat + sz ≤ USER_VA_LIMIT

theorem AllocaBaseOk.toBoundsOk {allocas : List Nat} {allocaBase : AllocaId → BitVec 64}
    (h : AllocaBaseOk allocas allocaBase) : AllocaBaseBoundsOk allocas allocaBase :=
  fun i sz hi => let ⟨hnn, _, hle⟩ := h i sz hi; ⟨hnn, hle⟩

/-- Exact per-alloca mod-16 alignment invariant: for each alloca `i` at frame-bottom offset `off`
    (`allocaOffs[i]? = some off`), `(allocaBase i).toNat % 16 = off % 16`.
    Since AArch64 `rb0.sp % 16 = 0` and `frameSize % 16 = 0`, this holds unconditionally for every
    valid `FrameLayout`, yielding exact 2-, 4-, 8-, and 16-byte alignment per individual alloca
    without a global `allAllocasAligned8` boolean. -/
@[expose] def AllocaBaseMod16Ok (allocaOffs : List Nat) (allocaBase : AllocaId → BitVec 64) : Prop :=
  ∀ (i off : Nat), allocaOffs[i]? = some off →
    (allocaBase i).toNat % 16 = off % 16

/-- Combined stack-alloca bounds + exact per-alloca mod-16 alignment invariant (`AllocaBaseBoundsOk`
    plus `AllocaBaseMod16Ok`). -/
@[expose] def AllocaBaseBoundsMod16Ok (allocas allocaOffs : List Nat)
    (allocaBase : AllocaId → BitVec 64) : Prop :=
  AllocaBaseBoundsOk allocas allocaBase ∧ AllocaBaseMod16Ok allocaOffs allocaBase

theorem AllocaBaseMod16Ok.mod16 {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off : Nat} (hi : allocaOffs[i]? = some off) :
    (ab i).toNat % 16 = off % 16 :=
  h i off hi

theorem AllocaBaseMod16Ok.mod8_eq {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off : Nat} (hi : allocaOffs[i]? = some off) :
    (ab i).toNat % 8 = off % 8 := by
  have hm := h i off hi; omega

theorem AllocaBaseMod16Ok.mod4_eq {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off : Nat} (hi : allocaOffs[i]? = some off) :
    (ab i).toNat % 4 = off % 4 := by
  have hm := h i off hi; omega

theorem AllocaBaseMod16Ok.mod2_eq {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off : Nat} (hi : allocaOffs[i]? = some off) :
    (ab i).toNat % 2 = off % 2 := by
  have hm := h i off hi; omega

theorem AllocaBaseMod16Ok.align8 {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off : Nat} (hi : allocaOffs[i]? = some off)
    (hoff : off % 8 = 0) : (ab i).toNat % 8 = 0 := by
  have hm := h i off hi; omega

theorem AllocaBaseMod16Ok.align4 {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off : Nat} (hi : allocaOffs[i]? = some off)
    (hoff : off % 4 = 0) : (ab i).toNat % 4 = 0 := by
  have hm := h i off hi; omega

theorem AllocaBaseMod16Ok.align2 {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off : Nat} (hi : allocaOffs[i]? = some off)
    (hoff : off % 2 = 0) : (ab i).toNat % 2 = 0 := by
  have hm := h i off hi; omega

private theorem nat_mul_two_pow_lor_eq_add (q : Nat) :
    ∀ p m : Nat, m < 2 ^ p → (q * 2 ^ p) ||| m = q * 2 ^ p + m
  | 0, m, hm => by
      have hm0 : m = 0 := by omega
      subst hm0; simp
  | p + 1, m, hm => by
      have hih := nat_mul_two_pow_lor_eq_add q p (m / 2) (by rw [Nat.pow_succ] at hm; omega)
      have heq : q * 2 ^ (p + 1) = 2 * (q * 2 ^ p) := by
        rw [Nat.pow_succ, Nat.mul_comm (2 ^ p) 2, Nat.mul_left_comm]
      have hlor : (2 * (q * 2 ^ p)) ||| m = 2 * ((q * 2 ^ p) ||| (m / 2)) + m % 2 := by
        apply Nat.eq_of_testBit_eq
        intro k
        cases k with
        | zero =>
            rw [Nat.testBit_or, Nat.testBit_zero, Nat.testBit_zero, Nat.testBit_zero]
            have h1 : (2 * (q * 2 ^ p)) % 2 = 0 := by omega
            have h2 : (2 * (q * 2 ^ p ||| m / 2) + m % 2) % 2 = m % 2 := by omega
            simp [h1, h2]
        | succ k =>
            rw [Nat.testBit_or, Nat.testBit_succ, Nat.testBit_succ, Nat.testBit_succ]
            have h1 : (2 * (q * 2 ^ p)) / 2 = q * 2 ^ p := by omega
            have h2 : (2 * (q * 2 ^ p ||| m / 2) + m % 2) / 2 = (q * 2 ^ p) ||| (m / 2) := by omega
            rw [h1, h2, Nat.testBit_or]
      rw [heq, hlor, hih]; omega

/-- Bitwise `ab i ||| m = ab i + m` when alloca `i`'s frame offset is aligned to `2^p` (`p ≤ 4`)
    and `m < 2^p` (e.g., Clang's `orr x0, x8, #1` on a 4-byte-aligned stack buffer). -/
theorem AllocaBaseMod16Ok.or_mask_eq_add {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off p m : Nat}
    (hi : allocaOffs[i]? = some off) (hp : p ≤ 4) (hoff : off % (2 ^ p) = 0) (hm : m < 2 ^ p) :
    ab i ||| BitVec.ofNat 64 m = ab i + BitVec.ofNat 64 m := by
  have hmod16 := h i off hi
  have hmodP : (ab i).toNat % (2 ^ p) = 0 := by
    have hdvd : 2 ^ p ∣ 16 := by
      have : 16 = 2 ^ 4 := by decide
      rw [this]; exact Nat.pow_dvd_pow 2 hp
    have h1 := Nat.mod_mod_of_dvd (ab i).toNat hdvd
    have h2 := Nat.mod_mod_of_dvd off hdvd
    rw [← h1, hmod16, h2, hoff]
  have hlt16 : 2 ^ p ≤ 16 := by
    have : 16 = 2 ^ 4 := by decide
    rw [this]; exact Nat.pow_le_pow_right (by omega) hp
  have hmlt64 : m < 2 ^ 64 := by omega
  have habEq : (ab i).toNat = ((ab i).toNat / 2 ^ p) * 2 ^ p := by
    have hdm := Nat.div_add_mod (ab i).toNat (2 ^ p)
    rw [hmodP, Nat.add_zero, Nat.mul_comm] at hdm
    exact hdm.symm
  have hsumLt : (ab i).toNat + m < 2 ^ 64 := by
    have hlt := (ab i).isLt
    have h64 : 2 ^ 64 = (2 ^ (64 - p)) * 2 ^ p := by
      rw [← Nat.pow_add, Nat.sub_add_cancel (by omega)]
    rw [habEq] at hlt ⊢
    rw [h64] at hlt
    have hqlt : (ab i).toNat / 2 ^ p < 2 ^ (64 - p) :=
      Nat.lt_of_mul_lt_mul_right hlt
    have : ((ab i).toNat / 2 ^ p + 1) * 2 ^ p ≤ 2 ^ (64 - p) * 2 ^ p :=
      Nat.mul_le_mul_right _ hqlt
    rw [Nat.add_mul, Nat.one_mul] at this
    omega
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_or, BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hmlt64,
      Nat.mod_eq_of_lt hsumLt, habEq]
  exact nat_mul_two_pow_lor_eq_add ((ab i).toNat / 2 ^ p) p m hm

/-- Specialized `ab i ||| 1#64 = ab i + 1#64` for any even-offset (`off % 2 = 0`) stack alloca. -/
theorem AllocaBaseMod16Ok.or_one_eq_add_one {allocaOffs : List Nat} {ab : AllocaId → BitVec 64}
    (h : AllocaBaseMod16Ok allocaOffs ab) {i off : Nat} (hi : allocaOffs[i]? = some off)
    (hoff : off % 2 = 0) :
    ab i ||| 1#64 = ab i + 1#64 :=
  h.or_mask_eq_add hi (p := 1) (m := 1) (by omega) hoff (by omega)

theorem AllocaBaseBoundsMod16Ok.toBoundsOk {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab) :
    AllocaBaseBoundsOk allocas ab := h.1

theorem AllocaBaseBoundsMod16Ok.toMod16Ok {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab) :
    AllocaBaseMod16Ok allocaOffs ab := h.2

theorem AllocaBaseBoundsMod16Ok.nonNull {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab)
    {i sz : Nat} (hi : allocas[i]? = some sz) : ab i ≠ 0#64 :=
  (h.1 i sz hi).1

theorem AllocaBaseBoundsMod16Ok.vaBound {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab)
    {i sz : Nat} (hi : allocas[i]? = some sz) : (ab i).toNat + sz ≤ USER_VA_LIMIT :=
  (h.1 i sz hi).2

theorem AllocaBaseBoundsMod16Ok.mod16 {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab)
    {i off : Nat} (hi : allocaOffs[i]? = some off) : (ab i).toNat % 16 = off % 16 :=
  h.2 i off hi

theorem AllocaBaseBoundsMod16Ok.align8 {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab)
    {i off : Nat} (hi : allocaOffs[i]? = some off) (hoff : off % 8 = 0) :
    (ab i).toNat % 8 = 0 :=
  h.2.align8 hi hoff

theorem AllocaBaseBoundsMod16Ok.align4 {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab)
    {i off : Nat} (hi : allocaOffs[i]? = some off) (hoff : off % 4 = 0) :
    (ab i).toNat % 4 = 0 :=
  h.2.align4 hi hoff

theorem AllocaBaseBoundsMod16Ok.align2 {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab)
    {i off : Nat} (hi : allocaOffs[i]? = some off) (hoff : off % 2 = 0) :
    (ab i).toNat % 2 = 0 :=
  h.2.align2 hi hoff

theorem AllocaBaseBoundsMod16Ok.or_one_eq_add_one {allocas allocaOffs : List Nat}
    {ab : AllocaId → BitVec 64} (h : AllocaBaseBoundsMod16Ok allocas allocaOffs ab)
    {i off : Nat} (hi : allocaOffs[i]? = some off) (hoff : off % 2 = 0) :
    ab i ||| 1#64 = ab i + 1#64 :=
  h.2.or_one_eq_add_one hi hoff

/-- Whole-function `LowIR` correctness judgment: for any valid alloca placement and entry arguments,
    the function satisfies `spec` while reclaiming all escaped `alloca` buffers at exit. -/
@[expose] def IRFnOk (fn : IRFn) (callees : CalleeEnv) (spec : IRCallSpec) : Prop :=
  ∀ (allocaBase : AllocaId → BitVec 64) (args : List Val),
    IRReaches fn callees allocaBase
      (fun retVals => spec.post args retVals ∗ allocasUninit allocaBase fn.allocas 0)
      fn.entry args
      (spec.pre args ∗ allocasUninit allocaBase fn.allocas 0)
      (tailPost := match fn.allocas with
        | [] => fun rv => spec.post args rv ∗ allocasUninit allocaBase [] 0
        | _ => spec.post args)

/-- Whole-function `LowIR` correctness judgment parameterized by a pure alloca-base invariant `inv`. -/
@[expose] def IRFnOkWith (inv : (AllocaId → BitVec 64) → Prop)
    (fn : IRFn) (callees : CalleeEnv) (spec : IRCallSpec) : Prop :=
  ∀ (allocaBase : AllocaId → BitVec 64) (args : List Val),
    inv allocaBase →
    IRReaches fn callees allocaBase
      (fun retVals => spec.post args retVals ∗ allocasUninit allocaBase fn.allocas 0)
      fn.entry args
      (spec.pre args ∗ allocasUninit allocaBase fn.allocas 0)
      (tailPost := match fn.allocas with
        | [] => fun rv => spec.post args rv ∗ allocasUninit allocaBase [] 0
        | _ => spec.post args)

/-- Whole-function `LowIR` correctness judgment assuming `AllocaBaseOk fn.allocas allocaBase`. -/
abbrev IRFnOkAlloca (fn : IRFn) (callees : CalleeEnv) (spec : IRCallSpec) : Prop :=
  IRFnOkWith (AllocaBaseOk fn.allocas) fn callees spec

/-- Whole-function `LowIR` correctness judgment assuming alignment-agnostic
    `AllocaBaseBoundsOk fn.allocas allocaBase` (non-null + `USER_VA_LIMIT` bounds). -/
abbrev IRFnOkAllocaBounds (fn : IRFn) (callees : CalleeEnv) (spec : IRCallSpec) : Prop :=
  IRFnOkWith (AllocaBaseBoundsOk fn.allocas) fn callees spec

/-- Whole-function `LowIR` correctness judgment assuming `AllocaBaseBoundsMod16Ok` (non-null,
    `USER_VA_LIMIT` bounds, and exact per-alloca `(allocaBase i).toNat % 16 = off % 16`). -/
abbrev IRFnOkAllocaBoundsMod16 (allocaOffs : List Nat) (fn : IRFn) (callees : CalleeEnv)
    (spec : IRCallSpec) : Prop :=
  IRFnOkWith (AllocaBaseBoundsMod16Ok fn.allocas allocaOffs) fn callees spec

theorem IRFnOk.toWith {inv : (AllocaId → BitVec 64) → Prop}
    {fn : IRFn} {callees : CalleeEnv} {spec : IRCallSpec}
    (h : IRFnOk fn callees spec) : IRFnOkWith inv fn callees spec :=
  fun allocaBase args _ => h allocaBase args

private theorem allocasUninit_extract_from {ab : AllocaId → BitVec 64} :
    ∀ (allocas : List Nat) (idx i sz : Nat),
      allocas[i]? = some sz →
      allocasUninit ab allocas idx ⊢ ∃ₛ R : SepProp, ptsToUninit (ab (idx + i)) sz ∗ R
  | [], _, _, _, hi => by simp at hi
  | sz0 :: rest, idx, 0, sz, hi => by
      simp only [List.getElem?_cons_zero, Option.some.injEq] at hi
      subst hi
      simp only [Nat.add_zero, allocasUninit]
      exact sepExists_intro (fun R => ptsToUninit (ab idx) sz0 ∗ R) (allocasUninit ab rest (idx + 1))
  | sz0 :: rest, idx, i + 1, sz, hi => by
      simp only [List.getElem?_cons_succ] at hi
      have ih := allocasUninit_extract_from (ab := ab) rest (idx + 1) i sz hi
      have hidx : idx + 1 + i = idx + (i + 1) := by omega
      rw [hidx] at ih
      simp only [allocasUninit]
      refine Entails.trans (sepConj_mono_right (ptsToUninit (ab idx) sz0) ih) ?_
      rw [sepExists_sepConj_right]
      refine sepExists_elim fun R => ?_
      refine Entails.trans (Entails.of_eq (by sep_perm))
        (sepExists_intro (fun R' => ptsToUninit (ab (idx + (i + 1))) sz ∗ R')
          (ptsToUninit (ab idx) sz0 ∗ R))

/-- Extract the `i`-th stack-alloca buffer out of `allocasUninit ab allocas 0` with a residual frame `R`. -/
theorem allocasUninit_extract {ab : AllocaId → BitVec 64} {allocas : List Nat} {i sz : Nat}
    (hi : allocas[i]? = some sz) :
    allocasUninit ab allocas 0 ⊢ ∃ₛ R : SepProp, ptsToUninit (ab i) sz ∗ R := by
  simpa only [Nat.zero_add] using allocasUninit_extract_from allocas 0 i sz hi

/-- Expose the `i`-th stack-alloca buffer out of `allocasUninit ab allocas 0` via affine weakening. -/
theorem allocasUninit_mem_entails {ab : AllocaId → BitVec 64} {allocas : List Nat} {i sz : Nat}
    (hi : allocas[i]? = some sz) :
    allocasUninit ab allocas 0 ⊢ ptsToUninit (ab i) sz :=
  Entails.trans (allocasUninit_extract hi) (sepExists_elim fun R => sepConj_elim_left _ R)

/-- Derive the upper user-VA non-wraparound bound for the `i`-th stack-alloca buffer. -/
theorem allocasUninit_va_bound {ab : AllocaId → BitVec 64} {allocas : List Nat} {i sz : Nat}
    (hi : allocas[i]? = some sz) (hpos : 0 < sz) :
    allocasUninit ab allocas 0 ⊢ ⌜(ab i).toNat + sz ≤ USER_VA_LIMIT⌝ :=
  Entails.trans (allocasUninit_mem_entails hi) (Carbon.ptsToUninit_va_bound hpos)

/-- Address-range disjointness between a non-empty `ptsTo` buffer and the `i`-th stack alloca. -/
theorem allocasUninit_disjoint_ptsTo {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {i sz : Nat} {ptr : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)}
    (hi : allocas[i]? = some sz) (hsz : 0 < sz) (hbs : 0 < bs.length) :
    (ptsTo ptr dq bs ∗ allocasUninit ab allocas 0) ⊢
      ⌜(ab i).toNat + sz ≤ ptr.toNat ∨ ptr.toNat + bs.length ≤ (ab i).toNat⌝ := by
  refine Entails.trans (sepConj_mono_right (ptsTo ptr dq bs) (allocasUninit_mem_entails hi)) ?_
  refine Entails.trans (Entails.of_eq (sepConj_comm _ _)) ?_
  refine Entails.trans Carbon.ptsToUninit_disjoint_ptsTo ?_
  exact pure_elim fun h => pure_intro (by omega)

/-- Address-range disjointness between a non-empty `ptsToUninit` buffer and the `i`-th stack alloca. -/
theorem allocasUninit_disjoint_uninit {ab : AllocaId → BitVec 64} {allocas : List Nat}
    {i sz : Nat} {ptr : BitVec 64} {n : Nat}
    (hi : allocas[i]? = some sz) (hsz : 0 < sz) (hn : 0 < n) :
    (ptsToUninit ptr n ∗ allocasUninit ab allocas 0) ⊢
      ⌜(ab i).toNat + sz ≤ ptr.toNat ∨ ptr.toNat + n ≤ (ab i).toNat⌝ := by
  refine Entails.trans (sepConj_mono_right (ptsToUninit ptr n) (allocasUninit_mem_entails hi)) ?_
  refine Entails.trans (Entails.of_eq (sepConj_comm _ _)) ?_
  refine Entails.trans Carbon.ptsToUninit_disjoint_uninit ?_
  exact pure_elim fun h => pure_intro (by omega)

/-! ## Structural, Monotonicity, Append, & `Reaches` Transfer Lemmas -/

theorem wpOpStep_mono {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {op : Op} {env : List Val} {P : SepProp} {k1 k2 : List Val → SepProp → Prop}
    (hk : ∀ env' P', k1 env' P' → k2 env' P')
    (h : wpOpStep callees allocaBase op env P k1) :
    wpOpStep callees allocaBase op env P k2 := by
  cases op with
  | pure p args => exact hk _ _ h
  | undef64 => intro v; exact hk _ _ (h v)
  | load w s o a =>
    rcases h with ⟨dq, bs, R, hlen, hent, hnext⟩
    exact ⟨dq, bs, R, hlen, hent, hk _ _ hnext⟩
  | loadPair64 a =>
    rcases h with ⟨dq, bs1, bs2, R, hlen1, hlen2, hent, hnext⟩
    exact ⟨dq, bs1, bs2, R, hlen1, hlen2, hent, hk _ _ hnext⟩
  | loadD a =>
    rcases h with ⟨dq, bs, R, hlen, hent, hnext⟩
    exact ⟨dq, bs, R, hlen, hent, hk _ _ hnext⟩
  | loadQ a =>
    rcases h with ⟨dq, bs, R, hlen, hent, hnext⟩
    exact ⟨dq, bs, R, hlen, hent, hk _ _ hnext⟩
  | loadPairQ a =>
    rcases h with ⟨dq, bs1, bs2, R, hlen1, hlen2, hent, hnext⟩
    exact ⟨dq, bs1, bs2, R, hlen1, hlen2, hent, hk _ _ hnext⟩
  | loadVecN q n a =>
    rcases h with ⟨dq, bs, R, hlen, hent, hnext⟩
    exact ⟨dq, bs, R, hlen, hent, hk _ _ hnext⟩
  | store w a v =>
    rcases h with ⟨R, hpre, hnext⟩
    exact ⟨R, hpre, hk _ _ hnext⟩
  | storePair64 a v1 v2 =>
    rcases h with ⟨R, hpre, hnext⟩
    exact ⟨R, hpre, hk _ _ hnext⟩
  | storeD a v =>
    rcases h with ⟨R, hpre, hnext⟩
    exact ⟨R, hpre, hk _ _ hnext⟩
  | storeQ a v =>
    rcases h with ⟨R, hpre, hnext⟩
    exact ⟨R, hpre, hk _ _ hnext⟩
  | storePairQ a v1 v2 =>
    rcases h with ⟨R, hpre, hnext⟩
    exact ⟨R, hpre, hk _ _ hnext⟩
  | storeVecN q a vs =>
    rcases h with ⟨R, hpre, hnext⟩
    exact ⟨R, hpre, hk _ _ hnext⟩
  | loadAtomic w o a =>
    rcases h with ⟨hal, dq, bs, R, hlen, hent, hnext⟩
    exact ⟨hal, dq, bs, R, hlen, hent, hk _ _ hnext⟩
  | storeAtomic w a v =>
    rcases h with ⟨hal, R, hpre, hnext⟩
    exact ⟨hal, R, hpre, hk _ _ hnext⟩
  | atomicRmw op w o a v =>
    rcases h with ⟨hal, oldBs, R, hlen, hent, hnext⟩
    exact ⟨hal, oldBs, R, hlen, hent, hk _ _ hnext⟩
  | cas w o a c nv =>
    rcases h with ⟨hal, oldBs, R, hlen, hent, hnext⟩
    exact ⟨hal, oldBs, R, hlen, hent, hk _ _ hnext⟩
  | stxr w a v =>
    rcases h with ⟨hal, fuel, oldBs, R, hlen, hent, hok, hfail⟩
    exact ⟨hal, fuel, oldBs, R, hlen, hent, hk _ _ hok, fun hf => hk _ _ (hfail hf)⟩
  | call sym args rc =>
    rcases h with ⟨sp, R, hcall, hent, hnext⟩
    exact ⟨sp, R, hcall, hent, fun rv hlen hi64 => hk _ _ (hnext rv hlen hi64)⟩
  | callIndirect tgt args rc =>
    rcases h with ⟨sp, R, hcall, hent, hnext⟩
    exact ⟨sp, R, hcall, hent, fun rv hlen hi64 => hk _ _ (hnext rv hlen hi64)⟩

theorem wpOpStep_frame {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {op : Op} {env : List Val} {P F : SepProp} {k : List Val → SepProp → Prop}
    (h : wpOpStep callees allocaBase op env P (fun env' P' => k env' (P' ∗ F))) :
    wpOpStep callees allocaBase op env (P ∗ F) k := by
  cases op with
  | pure p args => exact h
  | undef64 => intro v; exact h v
  | load w s o a =>
    rcases h with ⟨dq, bs, R, hlen, hent, hnext⟩
    refine ⟨dq, bs, R ∗ F, hlen,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    rw [← sepConj_assoc]; exact hnext
  | loadPair64 a =>
    rcases h with ⟨dq, bs1, bs2, R, hlen1, hlen2, hent, hnext⟩
    refine ⟨dq, bs1, bs2, R ∗ F, hlen1, hlen2,
      Entails.trans (sepConj_mono_left F hent)
        (Entails.of_eq (by rw [sepConj_assoc, sepConj_assoc])), ?_⟩
    have heq : (ptsTo (envGet env a).as64 dq bs1 ∗ ptsTo ((envGet env a).as64 + 8#64) dq bs2 ∗ (R ∗ F)) =
        ((ptsTo (envGet env a).as64 dq bs1 ∗ ptsTo ((envGet env a).as64 + 8#64) dq bs2 ∗ R) ∗ F) := by
      rw [sepConj_assoc, sepConj_assoc]
    rw [heq]; exact hnext
  | loadD a =>
    rcases h with ⟨dq, bs, R, hlen, hent, hnext⟩
    refine ⟨dq, bs, R ∗ F, hlen,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    rw [← sepConj_assoc]; exact hnext
  | loadQ a =>
    rcases h with ⟨dq, bs, R, hlen, hent, hnext⟩
    refine ⟨dq, bs, R ∗ F, hlen,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    rw [← sepConj_assoc]; exact hnext
  | loadPairQ a =>
    rcases h with ⟨dq, bs1, bs2, R, hlen1, hlen2, hent, hnext⟩
    refine ⟨dq, bs1, bs2, R ∗ F, hlen1, hlen2,
      Entails.trans (sepConj_mono_left F hent)
        (Entails.of_eq (by rw [sepConj_assoc, sepConj_assoc])), ?_⟩
    have heq : (ptsTo (envGet env a).as64 dq bs1 ∗ ptsTo ((envGet env a).as64 + 16#64) dq bs2 ∗ (R ∗ F)) =
        ((ptsTo (envGet env a).as64 dq bs1 ∗ ptsTo ((envGet env a).as64 + 16#64) dq bs2 ∗ R) ∗ F) := by
      rw [sepConj_assoc, sepConj_assoc]
    rw [heq]; exact hnext
  | loadVecN q n a =>
    rcases h with ⟨dq, bs, R, hlen, hent, hnext⟩
    refine ⟨dq, bs, R ∗ F, hlen,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    rw [← sepConj_assoc]; exact hnext
  | store w a v =>
    rcases h with ⟨R, hpre, hnext⟩
    refine ⟨R ∗ F, ?_, ?_⟩
    · rcases hpre with hu | ⟨oldBs, hlen, hp⟩
      · exact Or.inl (Entails.trans (sepConj_mono_left F hu) (Entails.of_eq (sepConj_assoc _ _ _)))
      · exact Or.inr ⟨oldBs, hlen, Entails.trans (sepConj_mono_left F hp) (Entails.of_eq (sepConj_assoc _ _ _))⟩
    · rw [← sepConj_assoc]; exact hnext
  | storePair64 a v1 v2 =>
    rcases h with ⟨R, hpre, hnext⟩
    refine ⟨R ∗ F, ?_, ?_⟩
    · exact Entails.trans (sepConj_mono_left F hpre)
        (Entails.trans (bupd_frame_r _ _) (bupd_mono (Entails.of_eq (sepConj_assoc _ _ _))))
    · have heq : (ptsTo (envGet env a).as64 .full (leBytes64 (envGet env v1).as64) ∗
          ptsTo ((envGet env a).as64 + 8#64) .full (leBytes64 (envGet env v2).as64) ∗ (R ∗ F)) =
          ((ptsTo (envGet env a).as64 .full (leBytes64 (envGet env v1).as64) ∗
            ptsTo ((envGet env a).as64 + 8#64) .full (leBytes64 (envGet env v2).as64) ∗ R) ∗ F) := by
        rw [sepConj_assoc, sepConj_assoc]
      rw [heq]; exact hnext
  | storeD a v =>
    rcases h with ⟨R, hpre, hnext⟩
    refine ⟨R ∗ F, ?_, ?_⟩
    · rcases hpre with hu | ⟨oldBs, hlen, hp⟩
      · exact Or.inl (Entails.trans (sepConj_mono_left F hu) (Entails.of_eq (sepConj_assoc _ _ _)))
      · exact Or.inr ⟨oldBs, hlen, Entails.trans (sepConj_mono_left F hp) (Entails.of_eq (sepConj_assoc _ _ _))⟩
    · rw [← sepConj_assoc]; exact hnext
  | storeQ a v =>
    rcases h with ⟨R, hpre, hnext⟩
    refine ⟨R ∗ F, ?_, ?_⟩
    · rcases hpre with hu | ⟨oldBs, hlen, hp⟩
      · exact Or.inl (Entails.trans (sepConj_mono_left F hu) (Entails.of_eq (sepConj_assoc _ _ _)))
      · exact Or.inr ⟨oldBs, hlen, Entails.trans (sepConj_mono_left F hp) (Entails.of_eq (sepConj_assoc _ _ _))⟩
    · rw [← sepConj_assoc]; exact hnext
  | storePairQ a v1 v2 =>
    rcases h with ⟨R, hpre, hnext⟩
    refine ⟨R ∗ F, ?_, ?_⟩
    · exact Entails.trans (sepConj_mono_left F hpre)
        (Entails.trans (bupd_frame_r _ _) (bupd_mono (Entails.of_eq (sepConj_assoc _ _ _))))
    · have heq : (ptsTo (envGet env a).as64 .full (leBytes128 (envGet env v1).as128) ∗
          ptsTo ((envGet env a).as64 + 16#64) .full (leBytes128 (envGet env v2).as128) ∗ (R ∗ F)) =
          ((ptsTo (envGet env a).as64 .full (leBytes128 (envGet env v1).as128) ∗
            ptsTo ((envGet env a).as64 + 16#64) .full (leBytes128 (envGet env v2).as128) ∗ R) ∗ F) := by
        rw [sepConj_assoc, sepConj_assoc]
      rw [heq]; exact hnext
  | storeVecN q a vs =>
    rcases h with ⟨R, hpre, hnext⟩
    refine ⟨R ∗ F, ?_, ?_⟩
    · rcases hpre with hu | ⟨oldBs, hlen, hp⟩
      · exact Or.inl (Entails.trans (sepConj_mono_left F hu) (Entails.of_eq (sepConj_assoc _ _ _)))
      · exact Or.inr ⟨oldBs, hlen, Entails.trans (sepConj_mono_left F hp) (Entails.of_eq (sepConj_assoc _ _ _))⟩
    · rw [← sepConj_assoc]; exact hnext
  | loadAtomic w o a =>
    rcases h with ⟨hal, dq, bs, R, hlen, hent, hnext⟩
    refine ⟨hal, dq, bs, R ∗ F, hlen,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    rw [← sepConj_assoc]; exact hnext
  | storeAtomic w a v =>
    rcases h with ⟨hal, R, hpre, hnext⟩
    refine ⟨hal, R ∗ F, ?_, ?_⟩
    · exact Entails.trans (sepConj_mono_left F hpre)
        (Entails.trans (bupd_frame_r _ _) (bupd_mono (Entails.of_eq (sepConj_assoc _ _ _))))
    · rw [← sepConj_assoc]; exact hnext
  | atomicRmw op w o a v =>
    rcases h with ⟨hal, oldBs, R, hlen, hent, hnext⟩
    refine ⟨hal, oldBs, R ∗ F, hlen,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    rw [← sepConj_assoc]; exact hnext
  | cas w o a c nv =>
    rcases h with ⟨hal, oldBs, R, hlen, hent, hnext⟩
    refine ⟨hal, oldBs, R ∗ F, hlen,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    rw [← sepConj_assoc]; exact hnext
  | stxr w a v =>
    rcases h with ⟨hal, fuel, oldBs, R, hlen, hent, hok, hfail⟩
    refine ⟨hal, fuel, oldBs, R ∗ F, hlen,
      Entails.trans (sepConj_mono_left F hent)
        (Entails.of_eq (by rw [sepConj_assoc, sepConj_assoc])), ?_, ?_⟩
    · have heq : (ptsTo (envGet env a).as64 .full (encodeStoreVal w (envGet env v)) ∗ exclFuel fuel ∗ (R ∗ F)) =
          ((ptsTo (envGet env a).as64 .full (encodeStoreVal w (envGet env v)) ∗ exclFuel fuel ∗ R) ∗ F) := by
        rw [sepConj_assoc, sepConj_assoc]
      rw [heq]; exact hok
    · intro hf
      have heq : (ptsTo (envGet env a).as64 .full oldBs ∗ exclFuel (fuel - 1) ∗ (R ∗ F)) =
          ((ptsTo (envGet env a).as64 .full oldBs ∗ exclFuel (fuel - 1) ∗ R) ∗ F) := by
        rw [sepConj_assoc, sepConj_assoc]
      rw [heq]; exact hfail hf
  | call sym args rc =>
    rcases h with ⟨sp, R, hcall, hent, hnext⟩
    refine ⟨sp, R ∗ F, hcall,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    intro rv hlen hi64
    rw [← sepConj_assoc]; exact hnext rv hlen hi64
  | callIndirect tgt args rc =>
    rcases h with ⟨sp, R, hcall, hent, hnext⟩
    refine ⟨sp, R ∗ F, hcall,
      Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)), ?_⟩
    intro rv hlen hi64
    rw [← sepConj_assoc]; exact hnext rv hlen hi64

theorem wpOps_mono {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P : SepProp} {k1 k2 : List Val → SepProp → Prop}
    (hk : ∀ env' P', k1 env' P' → k2 env' P')
    (h : wpOps callees allocaBase ops env P k1) :
    wpOps callees allocaBase ops env P k2 := by
  induction h with
  | nil h0 => exact .nil (hk _ _ h0)
  | step hs _ ih => exact .step hs (fun e' Q' hK => ih e' Q' hK hk)
  | conseq hPQ _ ih => exact .conseq hPQ (ih hk)
  | bupd _ ih => exact .bupd (ih hk)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hk
  | exists_left _ ih => exact .exists_left fun x => ih x hk
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs hk

theorem wpOps_mono_k {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P : SepProp} {k1 k2 : List Val → SepProp → Prop}
    (hk : ∀ env' P', k1 env' P' → k2 env' P')
    (h : wpOps callees allocaBase ops env P k1) :
    wpOps callees allocaBase ops env P k2 :=
  wpOps_mono hk h

theorem wpSwitch_map {j1 j2 : BlockId → List Val → SepProp → Prop}
    {env : List Val} {v : BitVec 64} {P1 P2 : SepProp}
    {cases : List (BitVec 64 × BlockId × List Nat)}
    (hj : ∀ b a, j1 b a P1 → j2 b a P2)
    (h : wpSwitch j1 env v P1 cases) :
    wpSwitch j2 env v P2 cases := by
  induction cases with
  | nil => exact h
  | cons c rest ih =>
    rcases c with ⟨k, tgt, args⟩
    exact ⟨fun heq => hj tgt _ (h.1 heq), fun hne => ih (h.2 hne)⟩

theorem wpSwitch_mono {j1 j2 : BlockId → List Val → SepProp → Prop}
    {env : List Val} {v : BitVec 64} {P : SepProp}
    {cases : List (BitVec 64 × BlockId × List Nat)}
    (hj : ∀ b a P', j1 b a P' → j2 b a P')
    (h : wpSwitch j1 env v P cases) :
    wpSwitch j2 env v P cases :=
  wpSwitch_map (fun b a h1 => hj b a P h1) h

theorem wpTerm_mono_tail {callees : CalleeEnv}
    {j1 j2 : BlockId → List Val → SepProp → Prop}
    {r1 r2 tr1 tr2 : List Val → SepProp → Prop}
    {allocas : List Nat} {allocaBase : AllocaId → BitVec 64}
    {t : Term} {env : List Val} {P : SepProp}
    (hj : ∀ b a P', j1 b a P' → j2 b a P')
    (hr : ∀ vs P', r1 vs P' → r2 vs P')
    (htr : ∀ vs P', tr1 vs P' → tr2 vs P')
    (h : wpTerm callees j1 r1 t env P allocas allocaBase tr1) :
    wpTerm callees j2 r2 t env P allocas allocaBase tr2 := by
  cases t with
  | jump b args => exact hj b _ P h
  | condBr c tb ta fb fa => exact ⟨fun ht => hj tb _ P (h.1 ht), fun hf => hj fb _ P (h.2 hf)⟩
  | ret vals => exact hr _ P h
  | tailCall sym args =>
    cases allocas with
    | nil =>
      rcases h with ⟨sp, R, hcall, hent, hnext⟩
      exact ⟨sp, R, hcall, hent, fun rv => hr rv _ (hnext rv)⟩
    | cons _ _ =>
      rcases h with ⟨sp, R, hcall, hent, hnext⟩
      exact ⟨sp, R, hcall, hent, fun rv => htr rv _ (hnext rv)⟩
  | callNoRet sym args =>
    rcases h with ⟨sp, R, hcall, hent, hfalse⟩
    exact ⟨sp, R, hcall, hent, hfalse⟩
  | tailCallIndirect tgt args =>
    cases allocas with
    | nil =>
      rcases h with ⟨sp, R, hcall, hent, hnext⟩
      exact ⟨sp, R, hcall, hent, fun rv => hr rv _ (hnext rv)⟩
    | cons _ _ =>
      rcases h with ⟨sp, R, hcall, hent, hnext⟩
      exact ⟨sp, R, hcall, hent, fun rv => htr rv _ (hnext rv)⟩
  | switch scrut cases => exact wpSwitch_mono hj h
  | unreachable => exact h

theorem wpTerm_mono {callees : CalleeEnv}
    {j1 j2 : BlockId → List Val → SepProp → Prop}
    {r1 r2 : List Val → SepProp → Prop}
    {allocas : List Nat} {allocaBase : AllocaId → BitVec 64}
    {t : Term} {env : List Val} {P : SepProp}
    (hj : ∀ b a P', j1 b a P' → j2 b a P')
    (hr : ∀ vs P', r1 vs P' → r2 vs P')
    (h : wpTerm callees j1 r1 t env P allocas allocaBase r1) :
    wpTerm callees j2 r2 t env P allocas allocaBase r2 :=
  wpTerm_mono_tail hj hr hr h

theorem IRReaches.step_block {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P : SepProp}
    {b : BasicBlock} {K : BlockId → List Val → SepProp → Prop}
    (hb : fn.blocks[bid]? = some b)
    (hwp : wpBlock callees allocaBase b K (fun retVals P' => P' ⊢ post retVals) args P
      fn.allocas (fun retVals P' => P' ⊢ tailPost retVals))
    (hk : ∀ nextBid nextArgs P', K nextBid nextArgs P' →
      IRReaches fn callees allocaBase post nextBid nextArgs P' tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost :=
  IRReachesCore.step_block hb
    (wpOps_mono (fun _ _ ht =>
      wpTerm_mono_tail (fun _ _ _ h => h)
        (fun vs _ hret => Entails.trans hret (bupd_intro (post vs)))
        (fun vs _ hret => Entails.trans hret (bupd_intro (tailPost vs)))
        ht) hwp)
    hk

/-- Direct block-stepping rule instantiating the continuation predicate `K` to `IRReaches`. -/
theorem IRReaches.step {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P : SepProp}
    {b : BasicBlock}
    (hb : fn.blocks[bid]? = some b)
    (hwp : wpBlock callees allocaBase b
      (fun nextBid nextArgs P' => IRReaches fn callees allocaBase post nextBid nextArgs P' tailPost)
      (fun retVals P' => P' ⊢ post retVals)
      args P
      fn.allocas (fun retVals P' => P' ⊢ tailPost retVals)) :
    IRReaches fn callees allocaBase post bid args P tailPost :=
  IRReaches.step_block hb hwp (fun _ _ _ h => h)

theorem IRReaches.mono_posts {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post1 post2 tailPost1 tailPost2 : List Val → SepProp}
    {bid : BlockId} {args : List Val} {P : SepProp}
    (hmono : ∀ vs, post1 vs ⊢ post2 vs)
    (htail : ∀ vs, tailPost1 vs ⊢ tailPost2 vs)
    (h : IRReaches fn callees allocaBase post1 bid args P tailPost1) :
    IRReaches fn callees allocaBase post2 bid args P tailPost2 := by
  induction h with
  | conseq hpre _ ih => exact .conseq hpre ih
  | bupd hupd _ ih => exact .bupd hupd ih
  | pure_left _ ih => exact .pure_left fun hp => ih hp
  | exists_left _ ih => exact .exists_left fun x => ih x
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs
  | step_block hb hwp _ ih =>
    refine IRReachesCore.step_block hb ?_ ih
    exact wpOps_mono (fun _ _ ht =>
      wpTerm_mono_tail
        (fun _ _ _ hk => hk)
        (fun vs _ hret => Entails.trans hret (bupd_mono (hmono vs)))
        (fun vs _ hret => Entails.trans hret (bupd_mono (htail vs)))
        ht) hwp

/-- Typeclass backing the default `htail` argument of `IRReaches.mono_post` and
    `IRReaches.frame_const`: resolves to `Entails.rfl` when `tailPost1 = tailPost2` and reuses
    `hmono` when `tailPost1 = post1` and `tailPost2 = post2`. -/
class TailPostEntails (post1 post2 tailPost1 tailPost2 : List Val → SepProp) : Prop where
  entails : (∀ vs, post1 vs ⊢ post2 vs) → ∀ vs, tailPost1 vs ⊢ tailPost2 vs

instance {post1 post2 tp : List Val → SepProp} :
    TailPostEntails post1 post2 tp tp where
  entails _ _ := Entails.rfl

instance (priority := low) {post1 post2 : List Val → SepProp} :
    TailPostEntails post1 post2 post1 post2 where
  entails h := h

theorem IRReaches.mono_post {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post1 post2 tailPost1 tailPost2 : List Val → SepProp} {bid : BlockId} {args : List Val}
    {P : SepProp}
    (hmono : ∀ vs, post1 vs ⊢ post2 vs)
    (h : IRReaches fn callees allocaBase post1 bid args P tailPost1)
    [ht : TailPostEntails post1 post2 tailPost1 tailPost2] :
    IRReaches fn callees allocaBase post2 bid args P tailPost2 :=
  IRReaches.mono_posts hmono (ht.entails hmono) h

/-- Eliminate a basic update (`|==>`) from both normal-return and tail-return postconditions
    of `IRReaches`. -/
theorem IRReaches.bupd_post {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P : SepProp}
    (h : IRReaches fn callees allocaBase (fun rv => |==> post rv) bid args P
      (fun rv => |==> tailPost rv)) :
    IRReaches fn callees allocaBase post bid args P tailPost := by
  induction h with
  | conseq hpre _ ih => exact .conseq hpre ih
  | bupd hupd _ ih => exact .bupd hupd ih
  | pure_left _ ih => exact .pure_left fun hp => ih hp
  | exists_left _ ih => exact .exists_left fun x => ih x
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs
  | step_block hb hwp _ ih =>
    refine IRReachesCore.step_block hb ?_ ih
    exact wpOps_mono (fun _ _ ht =>
      wpTerm_mono_tail
        (fun _ _ _ hk => hk)
        (fun vs _ hret => Entails.trans hret (Entails.of_eq (bupd_trans (post vs))))
        (fun vs _ hret => Entails.trans hret (Entails.of_eq (bupd_trans (tailPost vs))))
        ht) hwp

/-- Eliminate a basic update (`|==>`) from the normal-return postcondition of `IRReaches`,
    keeping `tailPost` unchanged. -/
theorem IRReaches.bupd_ret_post {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P : SepProp}
    (h : IRReaches fn callees allocaBase (fun rv => |==> post rv) bid args P tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost :=
  IRReaches.bupd_post
    (IRReaches.mono_posts (fun _ => Entails.rfl) (fun vs => bupd_intro (tailPost vs)) h)

/-- `true` when a `Term` is neither `.tailCall` nor `.tailCallIndirect`. -/
@[expose] def Term.noTailCall : Term → Bool
  | .tailCall _ _ => false
  | .tailCallIndirect _ _ => false
  | _ => true

/-- `true` when a `BasicBlock`'s terminator is neither `.tailCall` nor `.tailCallIndirect`. -/
@[expose] def BasicBlock.noTailCall (b : BasicBlock) : Bool :=
  b.term.noTailCall

/-- When no block in `fn` terminates in a tail call, `tailPost` is unreachable and may be
    replaced arbitrarily. -/
theorem IRReaches.change_tailPost_of_noTailCall
    {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost1 tailPost2 : List Val → SepProp} {bid : BlockId} {args : List Val} {P : SepProp}
    (hnoTail : fn.blocks.all BasicBlock.noTailCall = true := by decide)
    (h : IRReaches fn callees allocaBase post bid args P tailPost1) :
    IRReaches fn callees allocaBase post bid args P tailPost2 := by
  induction h with
  | conseq hpre _ ih => exact .conseq hpre ih
  | bupd hupd _ ih => exact .bupd hupd ih
  | pure_left _ ih => exact .pure_left fun hp => ih hp
  | exists_left _ ih => exact .exists_left fun x => ih x
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs
  | @step_block _ _ _ b K hb hwp _ ih =>
    have hnt : b.noTailCall = true := List.all_eq_true.mp hnoTail b (List.mem_of_getElem? hb)
    refine IRReachesCore.step_block hb ?_ ih
    refine wpOps_mono (fun env' P' ht => ?_) hwp
    cases hbt : b.term with
    | jump t a => rw [hbt] at ht; exact ht
    | condBr c tb ta fb fa => rw [hbt] at ht; exact ht
    | ret vals => rw [hbt] at ht; exact ht
    | tailCall sym a => simp [BasicBlock.noTailCall, Term.noTailCall, hbt] at hnt
    | callNoRet sym a => rw [hbt] at ht; exact ht
    | tailCallIndirect tgt a => simp [BasicBlock.noTailCall, Term.noTailCall, hbt] at hnt
    | switch scrut cases => rw [hbt] at ht; exact ht
    | unreachable => rw [hbt] at ht; exact ht

theorem wpOps_frame {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P F : SepProp} {k : List Val → SepProp → Prop}
    (h : wpOps callees allocaBase ops env P (fun env' P' => k env' (P' ∗ F))) :
    wpOps callees allocaBase ops env (P ∗ F) k := by
  have hgen : ∀ {k0 : List Val → SepProp → Prop},
      wpOps callees allocaBase ops env P k0 →
      (∀ e' Q', k0 e' Q' → k e' (Q' ∗ F)) →
      wpOps callees allocaBase ops env (P ∗ F) k := by
    clear h
    intro k0 h0
    induction h0 with
    | nil hk0 => intro himp; exact .nil (himp _ _ hk0)
    | @step op rest env' P' k0 K hs _ ih =>
      intro himp
      refine .step (K := fun e' Q' => ∃ P0, K e' P0 ∧ Q' = P0 ∗ F)
        (wpOpStep_frame (wpOpStep_mono (fun e' P0 hK => ⟨P0, hK, rfl⟩) hs)) ?_
      rintro e' Q' ⟨P0, hK, rfl⟩
      exact ih e' P0 hK himp
    | conseq hPQ _ ih => intro himp; exact .conseq (sepConj_mono_left F hPQ) (ih himp)
    | bupd _ ih => intro himp; exact .conseq (bupd_frame_r _ _) (.bupd (ih himp))
    | pure_left _ ih =>
      intro himp
      exact .conseq (Entails.of_eq (sepConj_assoc _ _ _)) (.pure_left fun hφ => ih hφ himp)
    | exists_left _ ih =>
      intro himp
      exact .conseq (Entails.of_eq (sepExists_sepConj_left _ _)) (.exists_left fun x => ih x himp)
    | materialize_uninit addr len _ ih =>
      intro himp
      exact .conseq (Entails.of_eq (sepConj_assoc _ _ _))
        (.materialize_uninit addr len fun bs hbs =>
          .conseq (Entails.of_eq (sepConj_assoc _ _ _).symm) (ih bs hbs himp))
  exact hgen h (fun _ _ h0 => h0)

theorem wpOps_append_mp {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops1 ops2 : List Op} {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop}
    (hwp : wpOps callees allocaBase (ops1 ++ ops2) env P k) :
    wpOps callees allocaBase ops1 env P (fun env' P' => wpOps callees allocaBase ops2 env' P' k) := by
  generalize hops : ops1 ++ ops2 = ops at hwp
  induction hwp generalizing ops1 with
  | nil hk =>
    cases ops1 with
    | nil =>
      cases hops
      exact .nil (.nil hk)
    | cons _ _ => cases hops
  | step hs hcont ih =>
    cases ops1 with
    | nil =>
      cases hops
      exact .nil (.step hs hcont)
    | cons op1 rest1 =>
      injection hops with h1 h2; subst h1; subst h2
      exact .step hs (fun e' Q' hK => ih e' Q' hK rfl)
  | conseq hPQ _ ih => exact .conseq hPQ (ih hops)
  | bupd _ ih => exact .bupd (ih hops)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hops
  | exists_left _ ih => exact .exists_left fun x => ih x hops
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs hops

theorem wpOps_pure_inv {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} {P : SepProp}
    {k : List Val → SepProp → Prop}
    (hwp : wpOps callees allocaBase (.pure op args :: rest) env P k) :
    wpOps callees allocaBase rest
      (evalPureOp callees.symAddr allocaBase op (envGetList env args) :: env) P k := by
  generalize hops : Op.pure op args :: rest = ops at hwp
  induction hwp with
  | nil => cases hops
  | step hs hcont _ =>
    injection hops with h1 h2; subst h1; subst h2
    exact hcont _ _ hs
  | conseq hPQ _ ih => exact .conseq hPQ (ih hops)
  | bupd _ ih => exact .bupd (ih hops)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hops
  | exists_left _ ih => exact .exists_left fun x => ih x hops
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs hops

theorem wpOps_undef64_inv {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {rest : List Op} {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop}
    (hwp : wpOps callees allocaBase (.undef64 :: rest) env P k) (v : BitVec 64) :
    wpOps callees allocaBase rest (.i64 v :: env) P k := by
  generalize hops : Op.undef64 :: rest = ops at hwp
  induction hwp with
  | nil => cases hops
  | step hs hcont _ =>
    injection hops with h1 h2; subst h1; subst h2
    exact hcont _ _ (hs v)
  | conseq hPQ _ ih => exact .conseq hPQ (ih hops)
  | bupd _ ih => exact .bupd (ih hops)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hops
  | exists_left _ ih => exact .exists_left fun x => ih x hops
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs hops

/-- Lift mid-block `conseq`/`bupd`/`pure_left`/`exists_left`/`materialize_uninit` rules from
    `wpOps` into `Reaches`. -/
theorem wpOps_ind_reaches {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {post : BitVec 64 → SepProp} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P F : SepProp} {k : List Val → SepProp → Prop}
    (hwp : wpOps callees ab ops env P k)
    (hnil : ∀ Q, ops = [] → k env Q → Reaches onExit pc (Q ∗ F) post)
    (hstep : ∀ op rest Q, ops = op :: rest →
      wpOpStep callees ab op env Q (fun e' Q' => wpOps callees ab rest e' Q' k) →
      Reaches onExit pc (Q ∗ F) post) :
    Reaches onExit pc (P ∗ F) post := by
  induction hwp with
  | nil hk => exact hnil _ rfl hk
  | step hs hcont _ => exact hstep _ _ _ rfl (wpOpStep_mono hcont hs)
  | conseq hPQ _ ih =>
    exact Reaches.conseq (sepConj_mono_left F hPQ) (fun _ => Entails.rfl) (ih hnil hstep)
  | bupd _ ih =>
    exact Reaches.bupd_left (bupd_frame_r _ _) (ih hnil hstep)
  | pure_left _ ih =>
    exact Reaches.conseq (Entails.of_eq (sepConj_assoc _ _ _)) (fun _ => Entails.rfl)
      (Reaches.pure_left fun hφ => ih hφ hnil hstep)
  | exists_left _ ih =>
    exact Reaches.conseq (Entails.of_eq (sepExists_sepConj_left _ _)) (fun _ => Entails.rfl)
      (Reaches.exists_left fun x => ih x hnil hstep)
  | materialize_uninit addr len _ ih =>
    exact Reaches.conseq (Entails.of_eq (sepConj_assoc _ _ _)) (fun _ => Entails.rfl)
      (Reaches.materialize_uninit addr len fun bs hbs =>
        Reaches.conseq (Entails.of_eq (sepConj_assoc _ _ _).symm) (fun _ => Entails.rfl)
          (ih bs hbs hnil hstep))

/-- Right-framed variant of `wpOps_ind_reaches` for goals of the form `Reaches onExit pc (F ∗ P) post`. -/
theorem wpOps_ind_reaches_right {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {post : BitVec 64 → SepProp} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {F P : SepProp} {k : List Val → SepProp → Prop}
    (hwp : wpOps callees ab ops env P k)
    (hnil : ∀ Q, ops = [] → k env Q → Reaches onExit pc (F ∗ Q) post)
    (hstep : ∀ op rest Q, ops = op :: rest →
      wpOpStep callees ab op env Q (fun e' Q' => wpOps callees ab rest e' Q' k) →
      Reaches onExit pc (F ∗ Q) post) :
    Reaches onExit pc (F ∗ P) post :=
  Reaches.conseq (Entails.of_eq (sepConj_comm F P)) (fun _ => Entails.rfl)
    (wpOps_ind_reaches hwp
      (fun Q h0 hk => Reaches.conseq (Entails.of_eq (sepConj_comm Q F)) (fun _ => Entails.rfl) (hnil Q h0 hk))
      (fun op rest Q hc hs =>
        Reaches.conseq (Entails.of_eq (sepConj_comm Q F)) (fun _ => Entails.rfl) (hstep op rest Q hc hs)))

/-- Unpack one non-empty `wpOps` step into `Reaches` under a 2-atom prefix `A ∗ B ∗ P`. -/
theorem wpOps_step_reaches2 {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {post : BitVec 64 → SepProp} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {op : Op} {rest : List Op} {env : List Val} {A B P : SepProp} {k : List Val → SepProp → Prop}
    (hwp : wpOps callees ab (op :: rest) env P k)
    (h : ∀ Q, wpOpStep callees ab op env Q (fun e' Q' => wpOps callees ab rest e' Q' k) →
      Reaches onExit pc (A ∗ B ∗ Q) post) :
    Reaches onExit pc (A ∗ B ∗ P) post := by
  have heq : ∀ Q, (A ∗ B ∗ Q) = (A ∗ B) ∗ Q := fun Q => (sepConj_assoc A B Q).symm
  rw [heq P]
  refine wpOps_ind_reaches_right hwp (fun _ hc => nomatch hc) fun _ _ Q hc hs => ?_
  injection hc with h1 h2; subst h1; subst h2
  rw [← heq Q]
  exact h Q hs

/-- Unpack an empty `wpOps []` continuation into `Reaches` under a 2-atom prefix `A ∗ B ∗ P`. -/
theorem wpOps_nil_reaches2 {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {post : BitVec 64 → SepProp} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {env : List Val} {A B P : SepProp} {k : List Val → SepProp → Prop}
    (hwp : wpOps callees ab [] env P k)
    (h : ∀ Q, k env Q → Reaches onExit pc (A ∗ B ∗ Q) post) :
    Reaches onExit pc (A ∗ B ∗ P) post := by
  have heq : ∀ Q, (A ∗ B ∗ Q) = (A ∗ B) ∗ Q := fun Q => (sepConj_assoc A B Q).symm
  rw [heq P]
  refine wpOps_ind_reaches_right hwp (fun Q _ hk => ?_) (fun _ _ _ hc => nomatch hc)
  rw [← heq Q]
  exact h Q hk

/-- Unpack one non-empty `wpOps` step into `Reaches` under a 4-atom prefix `A ∗ B ∗ C ∗ D ∗ P`. -/
theorem wpOps_step_reaches4 {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {post : BitVec 64 → SepProp} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {op : Op} {rest : List Op} {env : List Val} {A B C D P : SepProp}
    {k : List Val → SepProp → Prop}
    (hwp : wpOps callees ab (op :: rest) env P k)
    (h : ∀ Q, wpOpStep callees ab op env Q (fun e' Q' => wpOps callees ab rest e' Q' k) →
      Reaches onExit pc (A ∗ B ∗ C ∗ D ∗ Q) post) :
    Reaches onExit pc (A ∗ B ∗ C ∗ D ∗ P) post := by
  have heq : ∀ Q, (A ∗ B ∗ C ∗ D ∗ Q) = (((A ∗ B) ∗ C) ∗ D) ∗ Q := fun Q => by
    simp only [sepConj_assoc]
  rw [heq P]
  refine wpOps_ind_reaches_right hwp (fun _ hc => nomatch hc) fun _ _ Q hc hs => ?_
  injection hc with h1 h2; subst h1; subst h2
  rw [← heq Q]
  exact h Q hs

/-- Unpack an empty `wpOps []` continuation into `Reaches` under a 4-atom prefix `A ∗ B ∗ C ∗ D ∗ P`. -/
theorem wpOps_nil_reaches4 {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {post : BitVec 64 → SepProp} {callees : CalleeEnv} {ab : AllocaId → BitVec 64}
    {env : List Val} {A B C D P : SepProp} {k : List Val → SepProp → Prop}
    (hwp : wpOps callees ab [] env P k)
    (h : ∀ Q, k env Q → Reaches onExit pc (A ∗ B ∗ C ∗ D ∗ Q) post) :
    Reaches onExit pc (A ∗ B ∗ C ∗ D ∗ P) post := by
  have heq : ∀ Q, (A ∗ B ∗ C ∗ D ∗ Q) = (((A ∗ B) ∗ C) ∗ D) ∗ Q := fun Q => by
    simp only [sepConj_assoc]
  rw [heq P]
  refine wpOps_ind_reaches_right hwp (fun Q _ hk => ?_) (fun _ _ _ hc => nomatch hc)
  rw [← heq Q]
  exact h Q hk

theorem IRReaches.frame {fn : IRFn} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {bid : BlockId} {args : List Val} {P : SepProp} (F : SepProp)
    (h : IRReaches fn callees allocaBase post bid args P tailPost) :
    IRReaches fn callees allocaBase (fun vs => post vs ∗ F) bid args (P ∗ F)
      (fun vs => tailPost vs ∗ F) := by
  induction h with
  | conseq hpre _ ih => exact .conseq (sepConj_mono_left F hpre) ih
  | bupd hupd _ ih =>
    exact .bupd (Entails.trans (sepConj_mono_left F hupd) (bupd_frame_r _ _)) ih
  | pure_left _ ih =>
    exact .conseq (Entails.of_eq (sepConj_assoc _ _ _)) (.pure_left fun hp => ih hp)
  | @exists_left _ _ _ Φ _ ih =>
    have hdist : (∃ₛ x, Φ x) ∗ F ⊢ ∃ₛ x, (Φ x ∗ F) :=
      sepImp_elim (sepExists_elim fun x => sepImp_intro (sepExists_intro (fun y => Φ y ∗ F) x))
    exact .conseq hdist (.exists_left fun x => ih x)
  | materialize_uninit addr len _ ih =>
    exact .conseq (Entails.of_eq (sepConj_assoc _ _ _))
      (.materialize_uninit addr len fun bs hbs =>
        .conseq (Entails.of_eq (sepConj_assoc _ _ _).symm) (ih bs hbs))
  | @step_block _ _ _ b K hb hwp _ ih =>
    refine IRReachesCore.step_block (K := fun b a P'' => ∃ P0, K b a P0 ∧ P'' = P0 ∗ F) hb
      (wpOps_frame (wpOps_mono (fun _ P' ht => ?_) hwp)) ?_
    · cases hbt : b.term with
      | jump t args => rw [hbt] at ht; exact ⟨P', ht, rfl⟩
      | condBr c tb ta fb fa =>
        rw [hbt] at ht
        exact ⟨fun h1 => ⟨P', ht.1 h1, rfl⟩, fun h2 => ⟨P', ht.2 h2, rfl⟩⟩
      | ret vals => rw [hbt] at ht; exact Entails.trans (sepConj_mono_left F ht) (bupd_frame_r _ _)
      | tailCall sym args =>
        rw [hbt] at ht
        cases hall : fn.allocas with
        | nil =>
          rw [hall] at ht
          rcases ht with ⟨sp, R, hcall, hent, hnext⟩
          refine ⟨sp, R ∗ F, hcall,
            Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)),
            fun rv => ?_⟩
          rw [← sepConj_assoc]
          exact Entails.trans (sepConj_mono_left F (hnext rv)) (bupd_frame_r _ _)
        | cons sz rest =>
          rw [hall] at ht
          rcases ht with ⟨sp, R, hcall, hent, hnext⟩
          refine ⟨sp, R ∗ F, hcall,
            Entails.trans (sepConj_mono_left F hent)
              (Entails.of_eq (by rw [sepConj_assoc, sepConj_assoc])),
            fun rv => ?_⟩
          rw [← sepConj_assoc]
          exact Entails.trans (sepConj_mono_left F (hnext rv)) (bupd_frame_r _ _)
      | callNoRet sym args =>
        rw [hbt] at ht
        rcases ht with ⟨sp, R, hcall, hent, hfalse⟩
        exact ⟨sp, R ∗ F, hcall,
          Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)),
          hfalse⟩
      | tailCallIndirect tgt args =>
        rw [hbt] at ht
        cases hall : fn.allocas with
        | nil =>
          rw [hall] at ht
          rcases ht with ⟨sp, R, hcall, hent, hnext⟩
          refine ⟨sp, R ∗ F, hcall,
            Entails.trans (sepConj_mono_left F hent) (Entails.of_eq (sepConj_assoc _ _ _)),
            fun rv => ?_⟩
          rw [← sepConj_assoc]
          exact Entails.trans (sepConj_mono_left F (hnext rv)) (bupd_frame_r _ _)
        | cons sz rest =>
          rw [hall] at ht
          rcases ht with ⟨sp, R, hcall, hent, hnext⟩
          refine ⟨sp, R ∗ F, hcall,
            Entails.trans (sepConj_mono_left F hent)
              (Entails.of_eq (by rw [sepConj_assoc, sepConj_assoc])),
            fun rv => ?_⟩
          rw [← sepConj_assoc]
          exact Entails.trans (sepConj_mono_left F (hnext rv)) (bupd_frame_r _ _)
      | switch scrut cases =>
        rw [hbt] at ht
        exact wpSwitch_map (fun _ _ hk => ⟨P', hk, rfl⟩) ht
      | unreachable => rw [hbt] at ht; exact ht
    · rintro b a P'' ⟨P0, hk, rfl⟩
      exact ih b a P0 hk

/-! ## Ergonomic Load / Store / Pure Helpers for `IRProofLib` -/

theorem wpOps_bupd {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P Q : SepProp} {k : List Val → SepProp → Prop}
    (hupd : P ⊢ |==> Q)
    (h : wpOps callees allocaBase ops env Q k) :
    wpOps callees allocaBase ops env P k :=
  .conseq hupd (.bupd h)

theorem wpOps_bupd_frame_r {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P R : SepProp} {k : List Val → SepProp → Prop}
    (h : wpOps callees allocaBase ops env (P ∗ R) k) :
    wpOps callees allocaBase ops env ((|==> P) ∗ R) k :=
  .conseq (bupd_frame_r P R) (.bupd h)

theorem wpOps_bupd_frame_l {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {R P : SepProp} {k : List Val → SepProp → Prop}
    (h : wpOps callees allocaBase ops env (R ∗ P) k) :
    wpOps callees allocaBase ops env (R ∗ (|==> P)) k :=
  .conseq (bupd_frame_l R P) (.bupd h)

theorem wpOps_pure_left {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {φ : Prop} {P : SepProp} {k : List Val → SepProp → Prop}
    (h : φ → wpOps callees allocaBase ops env P k) :
    wpOps callees allocaBase ops env (⌜φ⌝ ∗ P) k :=
  .pure_left h

theorem wpOps_pure_left_frame {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {φ : Prop} {P R : SepProp} {k : List Val → SepProp → Prop}
    (h : φ → wpOps callees allocaBase ops env (P ∗ R) k) :
    wpOps callees allocaBase ops env ((⌜φ⌝ ∗ P) ∗ R) k :=
  .conseq (Entails.of_eq (sepConj_assoc _ _ _)) (.pure_left h)

theorem wpOps_exists_left {α : Sort _} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {f : α → SepProp} {k : List Val → SepProp → Prop}
    (h : ∀ x : α, wpOps callees allocaBase ops env (f x) k) :
    wpOps callees allocaBase ops env (∃ₛ x, f x) k := by
  have hent : (∃ₛ x : α, f x) ⊢ ∃ₛ (p : { P : SepProp // ∃ x : α, f x = P }), p.val :=
    sepExists_elim fun x =>
      sepExists_intro (fun p : { P : SepProp // ∃ y : α, f y = P } => p.val) ⟨f x, x, rfl⟩
  refine .conseq hent (.exists_left fun p => ?_)
  obtain ⟨P, x, rfl⟩ := p
  exact h x

theorem wpOps_exists_left_frame {α : Sort _} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {f : α → SepProp} {R : SepProp}
    {k : List Val → SepProp → Prop}
    (h : ∀ x : α, wpOps callees allocaBase ops env (f x ∗ R) k) :
    wpOps callees allocaBase ops env ((∃ₛ x, f x) ∗ R) k :=
  .conseq (Entails.of_eq (sepExists_sepConj_left f R)) (wpOps_exists_left h)

theorem wpOps_exists_left_frame_r {α : Sort _} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {ops : List Op} {env : List Val}
    {R : SepProp} {f : α → SepProp} {k : List Val → SepProp → Prop}
    (h : ∀ x : α, wpOps callees allocaBase ops env (R ∗ f x) k) :
    wpOps callees allocaBase ops env (R ∗ (∃ₛ x, f x)) k :=
  .conseq (Entails.of_eq (sepExists_sepConj_right R f)) (wpOps_exists_left h)

theorem wpOps_exists_left_prop {φ : Prop} {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {f : φ → SepProp} {k : List Val → SepProp → Prop}
    (h : ∀ hp : φ, wpOps callees allocaBase ops env (f hp) k) :
    wpOps callees allocaBase ops env (∃ₛ hp : φ, f hp) k := by
  have hdup : (∃ₛ hp : φ, f hp) ⊢ ⌜φ⌝ ∗ (∃ₛ hp : φ, f hp) :=
    (sepAnd_intro (sepExists_elim fun hp => pure_intro hp) (Entails.refl _)).trans
      (Entails.of_eq (pers_and_eq_sepConj _ _))
  refine .conseq hdup (.pure_left fun hp => .conseq ?_ (h hp))
  exact sepExists_elim fun hp' => Entails.of_eq (congrArg f (Subsingleton.elim hp' hp))

/-- Materialize `ptsToUninit addr len` into `ptsTo addr .full bs` (`bs.length = len`) mid-block
    inside `wpOps`, preserving frame `R`. -/
theorem wpOps_materialize_uninit {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {R : SepProp} {k : List Val → SepProp → Prop}
    (addr : BitVec 64) (len : Nat)
    (h : ∀ bs : List (BitVec 8), bs.length = len →
      wpOps callees allocaBase ops env (ptsTo addr .full bs ∗ R) k) :
    wpOps callees allocaBase ops env (ptsToUninit addr len ∗ R) k :=
  .materialize_uninit addr len h

/-- Materialize `ptsToUninit addr len` from any precondition `P ⊢ ptsToUninit addr len ∗ R`
    mid-block inside `wpOps`. -/
theorem wpOps_materialize_uninit_pre {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P R : SepProp} {k : List Val → SepProp → Prop}
    (addr : BitVec 64) (len : Nat)
    (hent : P ⊢ ptsToUninit addr len ∗ R)
    (h : ∀ bs : List (BitVec 8), bs.length = len →
      wpOps callees allocaBase ops env (ptsTo addr .full bs ∗ R) k) :
    wpOps callees allocaBase ops env P k :=
  .conseq hent (.materialize_uninit addr len h)

/-- Split a spatial disjunction `P1 ∨ₛ P2` mid-block inside `wpOps`. -/
theorem wpOps_or_left {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P1 P2 : SepProp} {k : List Val → SepProp → Prop}
    (h1 : wpOps callees allocaBase ops env P1 k)
    (h2 : wpOps callees allocaBase ops env P2 k) :
    wpOps callees allocaBase ops env (P1 ∨ₛ P2) k :=
  .conseq
    (sepOr_elim
      (sepExists_intro (fun b : Bool => if b then P1 else P2) true)
      (sepExists_intro (fun b : Bool => if b then P1 else P2) false))
    (.exists_left fun b => by cases b <;> assumption)

/-- Split a framed spatial disjunction `(P1 ∨ₛ P2) ∗ R` mid-block inside `wpOps`. -/
theorem wpOps_or_left_frame {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P1 P2 R : SepProp} {k : List Val → SepProp → Prop}
    (h1 : wpOps callees allocaBase ops env (P1 ∗ R) k)
    (h2 : wpOps callees allocaBase ops env (P2 ∗ R) k) :
    wpOps callees allocaBase ops env ((P1 ∨ₛ P2) ∗ R) k :=
  .conseq (Entails.of_eq (sepOr_sepConj_left P1 P2 R)) (wpOps_or_left h1 h2)

theorem wpOps_load64 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {v : BitVec 64} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToU64 (envGet env addrIdx).as64 dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 v :: env)
      (ptsToU64 (envGet env addrIdx).as64 dq v ∗ R) k) :
    wpOps callees allocaBase (.load .X64 false true addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, leBytes64 v, R, by simp [leBytes64], hent, ?_⟩
  have hdec : decodeLoadVal .X64 false true (leBytes64 v) = .i64 v := by
    simp [decodeLoadVal, Carbon.Pure.word64OfBytesLE_leBytes64]
  rw [hdec]
  exact hnext

theorem wpOps_load8_u32 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {b : BitVec 8} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo (envGet env addrIdx).as64 dq [b] ∗ R)
    (hnext : wpOps callees allocaBase rest (.i32 (b.zeroExtend 32) :: env)
      (ptsTo (envGet env addrIdx).as64 dq [b] ∗ R) k) :
    wpOps callees allocaBase (.load .B8 false false addrIdx :: rest) env P k :=
  wpOps_step ⟨dq, [b], R, rfl, hent, hnext⟩

theorem wpOps_load8_s32 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {b : BitVec 8} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo (envGet env addrIdx).as64 dq [b] ∗ R)
    (hnext : wpOps callees allocaBase rest (.i32 (b.signExtend 32) :: env)
      (ptsTo (envGet env addrIdx).as64 dq [b] ∗ R) k) :
    wpOps callees allocaBase (.load .B8 true false addrIdx :: rest) env P k :=
  wpOps_step ⟨dq, [b], R, rfl, hent, hnext⟩

theorem wpOps_load8_s64 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {b : BitVec 8} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo (envGet env addrIdx).as64 dq [b] ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 (b.signExtend 64) :: env)
      (ptsTo (envGet env addrIdx).as64 dq [b] ∗ R) k) :
    wpOps callees allocaBase (.load .B8 true true addrIdx :: rest) env P k :=
  wpOps_step ⟨dq, [b], R, rfl, hent, hnext⟩

theorem wpOps_store64 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {oldV : BitVec 64} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToU64 (envGet env addrIdx).as64 .full oldV ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 (envGet env addrIdx).as64 .full (envGet env valIdx).as64 ∗ R) k) :
    wpOps callees allocaBase (.store .X64 addrIdx valIdx :: rest) env P k :=
  wpOps_step ⟨R, Or.inr ⟨leBytes64 oldV, by simp [leBytes64], hent⟩, hnext⟩

theorem wpOps_store64_uninit {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToUninit (envGet env addrIdx).as64 8 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 (envGet env addrIdx).as64 .full (envGet env valIdx).as64 ∗ R) k) :
    wpOps callees allocaBase (.store .X64 addrIdx valIdx :: rest) env P k :=
  wpOps_step ⟨R, Or.inl hent, hnext⟩

theorem wpOps_store8 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {oldB : BitVec 8} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo (envGet env addrIdx).as64 .full [oldB] ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo (envGet env addrIdx).as64 .full [(envGet env valIdx).as32.truncate 8] ∗ R) k) :
    wpOps callees allocaBase (.store .B8 addrIdx valIdx :: rest) env P k :=
  wpOps_step ⟨R, Or.inr ⟨[oldB], rfl, hent⟩, hnext⟩

theorem wpOps_loadD {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {bs : List (BitVec 8)} {k : List Val → SepProp → Prop}
    (hlen : bs.length = 8)
    (hent : P ⊢ ptsTo (envGet env addrIdx).as64 dq bs ∗ R)
    (hnext : wpOps callees allocaBase rest (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env)
      (ptsTo (envGet env addrIdx).as64 dq bs ∗ R) k) :
    wpOps callees allocaBase (.loadD addrIdx :: rest) env P k :=
  wpOps_step ⟨dq, bs, R, hlen, hent, hnext⟩

/-- 128-bit Q-register load (`ldr q, [addr]`) from a 16-byte `ptsTo` cell. -/
theorem wpOps_loadQ {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {bs : List (BitVec 8)} {k : List Val → SepProp → Prop}
    (hlen : bs.length = 16)
    (hent : P ⊢ ptsTo (envGet env addrIdx).as64 dq bs ∗ R)
    (hnext : wpOps callees allocaBase rest (.v128 (Arm64.word128OfBytesLE bs 0) :: env)
      (ptsTo (envGet env addrIdx).as64 dq bs ∗ R) k) :
    wpOps callees allocaBase (.loadQ addrIdx :: rest) env P k :=
  wpOps_step ⟨dq, bs, R, hlen, hent, hnext⟩

/-- 128-bit Q-register store (`str q, [addr]`) into 16 uninitialized bytes. -/
theorem wpOps_storeQ_uninit {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToUninit (envGet env addrIdx).as64 16 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo (envGet env addrIdx).as64 .full (leBytes128 (envGet env valIdx).as128) ∗ R) k) :
    wpOps callees allocaBase (.storeQ addrIdx valIdx :: rest) env P k :=
  wpOps_step ⟨R, Or.inl hent, hnext⟩

/-- 256-bit pair Q-register store (`stp q1, q2, [addr]`) into 32 uninitialized bytes. -/
theorem wpOps_storePairQ_uninit {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx val1Idx val2Idx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToUninit (envGet env addrIdx).as64 32 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo (envGet env addrIdx).as64 .full (leBytes128 (envGet env val1Idx).as128) ∗
        ptsTo ((envGet env addrIdx).as64 + 16#64) .full (leBytes128 (envGet env val2Idx).as128) ∗ R) k) :
    wpOps callees allocaBase (.storePairQ addrIdx val1Idx val2Idx :: rest) env P k :=
  wpOps_step ⟨R, Entails.trans hent (bupd_intro _), hnext⟩

/-- Contiguous multi-vector load (`Op.loadVecN`) from a single `n * (if q then 16 else 8)`-byte `ptsTo` cell. -/
theorem wpOps_loadVecN {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {q : Bool} {n addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {bs : List (BitVec 8)} {k : List Val → SepProp → Prop}
    (hlen : bs.length = n * (if q then 16 else 8))
    (hent : P ⊢ ptsTo (envGet env addrIdx).as64 dq bs ∗ R)
    (hnext : wpOps callees allocaBase rest ((decodeVecN q n bs).reverse ++ env)
      (ptsTo (envGet env addrIdx).as64 dq bs ∗ R) k) :
    wpOps callees allocaBase (.loadVecN q n addrIdx :: rest) env P k :=
  wpOps_step ⟨dq, bs, R, hlen, hent, hnext⟩

/-- Contiguous multi-vector store (`Op.storeVecN`) into an initialized `ptsTo` cell. -/
theorem wpOps_storeVecN_init {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {q : Bool} {addrIdx : Nat} {valIdxs : List Nat} {rest : List Op} {env : List Val}
    {P R : SepProp} {oldBs : List (BitVec 8)} {k : List Val → SepProp → Prop}
    (hlen : oldBs.length = valIdxs.length * (if q then 16 else 8))
    (hent : P ⊢ ptsTo (envGet env addrIdx).as64 .full oldBs ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo (envGet env addrIdx).as64 .full (encodeVecN q (envGetList env valIdxs)) ∗ R) k) :
    wpOps callees allocaBase (.storeVecN q addrIdx valIdxs :: rest) env P k :=
  wpOps_step ⟨R, Or.inr ⟨oldBs, hlen, hent⟩, hnext⟩

/-- Contiguous multi-vector store (`Op.storeVecN`) into uninitialized bytes. -/
theorem wpOps_storeVecN_uninit {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {q : Bool} {addrIdx : Nat} {valIdxs : List Nat} {rest : List Op} {env : List Val}
    {P R : SepProp} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToUninit (envGet env addrIdx).as64 (valIdxs.length * (if q then 16 else 8)) ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo (envGet env addrIdx).as64 .full (encodeVecN q (envGetList env valIdxs)) ∗ R) k) :
    wpOps callees allocaBase (.storeVecN q addrIdx valIdxs :: rest) env P k :=
  wpOps_step ⟨R, Or.inl hent, hnext⟩

/-- 32-bit store (`str w, [addr]`) into 4 uninitialized bytes. -/
theorem wpOps_store32_uninit {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToUninit (envGet env addrIdx).as64 4 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU32 (envGet env addrIdx).as64 .full (envGet env valIdx).as32 ∗ R) k) :
    wpOps callees allocaBase (.store .W32 addrIdx valIdx :: rest) env P k :=
  wpOps_step ⟨R, Or.inl hent, hnext⟩

/-! ## Flag-Elimination & Value-Projection `simp` Helpers -/

@[simp] theorem val_as64_i64 (v : BitVec 64) : (Val.i64 v).as64 = v := rfl
@[simp] theorem val_as64_i32 (v : BitVec 32) : (Val.i32 v).as64 = v.zeroExtend 64 := rfl
@[simp] theorem val_as32_i32 (v : BitVec 32) : (Val.i32 v).as32 = v := rfl
@[simp] theorem val_as32_i64 (v : BitVec 64) : (Val.i64 v).as32 = v.truncate 32 := rfl
@[simp] theorem val_as128_v128 (v : BitVec 128) : (Val.v128 v).as128 = v := rfl
@[simp] theorem val_asFlags_flags (ps : PState) : (Val.flags ps).asFlags = ps := rfl

/-! ## Pure-Step Reduction & Slice-Focused Memory Helpers -/

theorem wpOps_pure_intro {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {op : PureOp} {args : List Nat} {rest : List Op} {env : List Val} {P : SepProp}
    {k : List Val → SepProp → Prop}
    (h : wpOps callees allocaBase rest
      (evalPureOp callees.symAddr allocaBase op (envGetList env args) :: env) P k) :
    wpOps callees allocaBase (.pure op args :: rest) env P k :=
  wpOps_step h

theorem wpOps_undef64_intro {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {rest : List Op} {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop}
    (h : ∀ v : BitVec 64, wpOps callees allocaBase rest (.i64 v :: env) P k) :
    wpOps callees allocaBase (.undef64 :: rest) env P k :=
  wpOps_step h

theorem wpOps_nil_intro {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop}
    (h : k env P) :
    wpOps callees allocaBase [] env P k :=
  .nil h

theorem wpOps_nil_jump_intro {callees : CalleeEnv} {allocaBase allocaBaseTerm : AllocaId → BitVec 64}
    {env : List Val} {P : SepProp}
    {onJ : BlockId → List Val → SepProp → Prop} {onR : List Val → SepProp → Prop}
    {allocas : List Nat} {onTR : List Val → SepProp → Prop}
    {t : BlockId} {xs : List Nat}
    (h : onJ t (envGetList env xs) P) :
    wpOps callees allocaBase [] env P
      (fun e Q => wpTerm callees onJ onR (.jump t xs) e Q allocas allocaBaseTerm onTR) :=
  .nil h

theorem wpOps_nil_condBr_intro {callees : CalleeEnv} {allocaBase allocaBaseTerm : AllocaId → BitVec 64}
    {env : List Val} {P : SepProp}
    {onJ : BlockId → List Val → SepProp → Prop} {onR : List Val → SepProp → Prop}
    {allocas : List Nat} {onTR : List Val → SepProp → Prop}
    {c : Cond} {tb : BlockId} {ta : List Nat} {fb : BlockId} {fa : List Nat}
    (h : (evalCond env c = true → onJ tb (envGetList env ta) P) ∧
         (evalCond env c = false → onJ fb (envGetList env fa) P)) :
    wpOps callees allocaBase [] env P
      (fun e Q => wpTerm callees onJ onR (.condBr c tb ta fb fa) e Q allocas allocaBaseTerm onTR) :=
  .nil h

theorem wpOps_nil_ret_intro {callees : CalleeEnv} {allocaBase allocaBaseTerm : AllocaId → BitVec 64}
    {env : List Val} {P : SepProp}
    {onJ : BlockId → List Val → SepProp → Prop} {onR : List Val → SepProp → Prop}
    {allocas : List Nat} {onTR : List Val → SepProp → Prop}
    {xs : List Nat}
    (h : onR (envGetList env xs) P) :
    wpOps callees allocaBase [] env P
      (fun e Q => wpTerm callees onJ onR (.ret xs) e Q allocas allocaBaseTerm onTR) :=
  .nil h

theorem wpOps_nil_switch_intro {callees : CalleeEnv} {allocaBase allocaBaseTerm : AllocaId → BitVec 64}
    {env : List Val} {P : SepProp}
    {onJ : BlockId → List Val → SepProp → Prop} {onR : List Val → SepProp → Prop}
    {allocas : List Nat} {onTR : List Val → SepProp → Prop}
    {scrut : Nat} {cases : List (BitVec 64 × BlockId × List Nat)}
    (h : wpSwitch onJ env (envGet env scrut).as64 P cases) :
    wpOps callees allocaBase [] env P
      (fun e Q => wpTerm callees onJ onR (.switch scrut cases) e Q allocas allocaBaseTerm onTR) :=
  .nil h

/-- Return `true` iff every operation in `ops` is `.pure`. -/
@[expose, reducible] def isPureOnlyOps (ops : List Op) : Bool :=
  ops.all fun | .pure _ _ => true | _ => false

/-- Evaluate a sequence of `.pure` operations directly over the De Bruijn environment
    (leaving `env` unchanged on any non-pure op). -/
@[expose, reducible] def evalPureOnlyOps (symAddr : SymId → BitVec 64)
    (allocaBase : AllocaId → BitVec 64) : List Op → List Val → List Val
  | [], env => env
  | .pure op args :: rest, env =>
      evalPureOnlyOps symAddr allocaBase rest
        (evalPureOp symAddr allocaBase op (envGetList env args) :: env)
  | _ :: rest, env => evalPureOnlyOps symAddr allocaBase rest env

/-- Step a pure-only prefix `ops1` of `ops1 ++ ops2` in one shot into `evalPureOnlyOps`. -/
theorem wpOps_pureOnly {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops1 ops2 : List Op} {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop}
    (hpure : isPureOnlyOps ops1 = true)
    (h : wpOps callees allocaBase ops2
      (evalPureOnlyOps callees.symAddr allocaBase ops1 env) P k) :
    wpOps callees allocaBase (ops1 ++ ops2) env P k := by
  induction ops1 generalizing env with
  | nil => exact h
  | cons op rest ih =>
    cases op with
    | pure pop args =>
      simp only [isPureOnlyOps, List.all_cons, Bool.true_and] at hpure
      exact wpOps_pure_intro (ih hpure h)
    | _ => simp [isPureOnlyOps] at hpure

/-- Collapse an entire pure-only `List Op` directly to its continuation `k` in one shot. -/
theorem wpOps_pureOnly_all {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P : SepProp} {k : List Val → SepProp → Prop}
    (hpure : isPureOnlyOps ops = true)
    (h : k (evalPureOnlyOps callees.symAddr allocaBase ops env) P) :
    wpOps callees allocaBase ops env P k := by
  simpa only [List.append_nil] using wpOps_pureOnly (ops2 := []) hpure (.nil h)

theorem wpTerm_conseq {callees : CalleeEnv} {fn : IRFn} {allocaBase : AllocaId → BitVec 64}
    {post tailPost : List Val → SepProp} {allocas : List Nat}
    {t : Term} {env : List Val} {P1 P2 : SepProp}
    (hpre : P1 ⊢ P2)
    (h : wpTerm callees (fun b a Q => IRReaches fn callees allocaBase post b a Q tailPost)
      (fun rv P => P ⊢ post rv) t env P2 allocas allocaBase (fun rv P => P ⊢ tailPost rv)) :
    wpTerm callees (fun b a Q => IRReaches fn callees allocaBase post b a Q tailPost)
      (fun rv P => P ⊢ post rv) t env P1 allocas allocaBase (fun rv P => P ⊢ tailPost rv) := by
  cases t with
  | jump b args => exact .conseq hpre h
  | condBr c tb ta fb fa => exact ⟨fun ht => .conseq hpre (h.1 ht), fun hf => .conseq hpre (h.2 hf)⟩
  | ret vals => exact Entails.trans hpre h
  | tailCall sym args =>
    cases allocas with
    | nil =>
      rcases h with ⟨sp, R, hcall, hent, hnext⟩
      exact ⟨sp, R, hcall, Entails.trans hpre hent, hnext⟩
    | cons _ _ =>
      rcases h with ⟨sp, R, hcall, hent, hnext⟩
      exact ⟨sp, R, hcall, Entails.trans hpre hent, hnext⟩
  | callNoRet sym args =>
    rcases h with ⟨sp, R, hcall, hent, hfalse⟩
    exact ⟨sp, R, hcall, Entails.trans hpre hent, hfalse⟩
  | tailCallIndirect tgt args =>
    cases allocas with
    | nil =>
      rcases h with ⟨sp, R, hcall, hent, hnext⟩
      exact ⟨sp, R, hcall, Entails.trans hpre hent, hnext⟩
    | cons _ _ =>
      rcases h with ⟨sp, R, hcall, hent, hnext⟩
      exact ⟨sp, R, hcall, Entails.trans hpre hent, hnext⟩
  | switch scrut cases => exact wpSwitch_map (fun _ _ h0 => .conseq hpre h0) h
  | unreachable => exact h

theorem wpOps_conseq {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {ops : List Op} {env : List Val} {P1 P2 : SepProp} {k : List Val → SepProp → Prop}
    (hpre : P1 ⊢ P2)
    (h : wpOps callees allocaBase ops env P2 k) :
    wpOps callees allocaBase ops env P1 k :=
  .conseq hpre h

theorem readSlice_one_eq {bs : List (BitVec 8)} {off : Nat} (hoff : off < bs.length) :
    Carbon.Pure.readSlice bs off 1 = [bs[off]'hoff] := by
  unfold Carbon.Pure.readSlice
  cases h : bs.drop off with
  | nil =>
    have := congrArg List.length h
    simp at this; omega
  | cons x xs =>
    have hget : bs[off]'hoff = x := by
      have : (bs.drop off)[0]? = bs[off]? := by simp [List.getElem?_drop]
      rw [h] at this; simp [hoff] at this; exact this.symm
    simp [hget]

theorem writeSlice_singleton_eq_set {bs : List (BitVec 8)} {off : Nat} {b : BitVec 8}
    (hoff : off < bs.length) :
    Carbon.Pure.writeSlice bs off [b] = bs.set off b := by
  unfold Carbon.Pure.writeSlice
  apply List.ext_getElem
  · simp; omega
  · intro i h1 h2
    simp only [List.length_set] at h2
    rw [List.getElem_set]
    by_cases hlt : i < off
    · have hne : off ≠ i := by omega
      simp only [hne, ↓reduceIte]
      rw [List.getElem_append_left (by simp; omega), List.getElem_append_left (by simp; omega)]
      simp
    · by_cases heq : i = off
      · subst heq
        simp only [↓reduceIte]
        rw [List.getElem_append_left (by simp; omega), List.getElem_append_right (by simp; omega)]
        simp [Nat.min_eq_left (by omega : i ≤ bs.length)]
      · have hne : off ≠ i := by omega
        simp only [hne, ↓reduceIte]
        rw [List.getElem_append_right (by simp; omega)]
        simp only [List.length_append, List.length_take, List.length_singleton,
          Nat.min_eq_left (by omega : off ≤ bs.length), List.getElem_drop]
        congr 1; omega

/-- An in-bounds `Carbon.Pure.writeSlice bs off patch` preserves `bs.length`. -/
theorem writeSlice_length_of_le {bs : List (BitVec 8)} {off : Nat} {patch : List (BitVec 8)}
    (h : off + patch.length ≤ bs.length) :
    (Carbon.Pure.writeSlice bs off patch).length = bs.length :=
  Carbon.Pure.writeSlice_length h

theorem wpOps_loadD_slice {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hbnd : off + 8 ≤ fullBs.length)
    (hnext : wpOps callees allocaBase rest
      (.v128 ((Arm64.word64OfBytesLE (Carbon.Pure.readSlice fullBs off 8) 0).zeroExtend 128) :: env)
      (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.loadD addrIdx :: rest) env P k := by
  have hlen : (Carbon.Pure.readSlice fullBs off 8).length = 8 := by
    simp [Carbon.Pure.readSlice]; omega
  refine wpOps_loadD (dq := dq) (R := PtsToFocusedRest base dq fullBs off 8 ∗ R) hlen ?_ ?_
  · exact Entails.trans hent (Entails.trans
      (sepConj_mono_left R (Entails.of_eq (ptsTo_focus_eq haddr hbnd)))
      (Entails.of_eq (sepConj_assoc _ _ _)))
  · refine .conseq ?_ hnext
    rw [← sepConj_assoc]
    exact sepConj_mono_left R (ptsTo_unfocus_ro haddr rfl)

theorem wpOps_load8_s32_byte {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hoff : off < fullBs.length)
    (hnext : wpOps callees allocaBase rest
      (.i32 ((fullBs[off]'hoff).signExtend 32) :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .B8 true false addrIdx :: rest) env P k := by
  have hslice := readSlice_one_eq hoff
  refine wpOps_load8_s32 (dq := dq) (b := fullBs[off]'hoff) (R := PtsToFocusedRest base dq fullBs off 1 ∗ R) ?_ ?_
  · exact Entails.trans hent (Entails.trans
      (sepConj_mono_left R (Entails.of_eq (ptsTo_focus_eq_simplified haddr (by omega) hslice)))
      (Entails.of_eq (sepConj_assoc _ _ _)))
  · refine .conseq ?_ hnext
    rw [← sepConj_assoc]
    exact sepConj_mono_left R (ptsTo_unfocus_ro haddr hslice.symm)

/-- Arbitrary-`dq` signed 8-bit byte load to 32-bit from a byte slice `ptsTo base dq fullBs`. -/
theorem wpOps_load8_s32_byte_dq {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hoff : off < fullBs.length)
    (hnext : wpOps callees allocaBase rest
      (.i32 ((fullBs[off]'hoff).signExtend 32) :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .B8 true false addrIdx :: rest) env P k :=
  wpOps_load8_s32_byte hent haddr hoff hnext

/-- Signed 8-bit byte load to 64-bit (`ldrsb x`) from a byte slice `ptsTo base dq fullBs`. -/
theorem wpOps_load8_s64_byte {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hoff : off < fullBs.length)
    (hnext : wpOps callees allocaBase rest
      (.i64 ((fullBs[off]'hoff).signExtend 64) :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .B8 true true addrIdx :: rest) env P k := by
  have hslice := readSlice_one_eq hoff
  refine wpOps_load8_s64 (dq := dq) (b := fullBs[off]'hoff) (R := PtsToFocusedRest base dq fullBs off 1 ∗ R) ?_ ?_
  · exact Entails.trans hent (Entails.trans
      (sepConj_mono_left R (Entails.of_eq (ptsTo_focus_eq_simplified haddr (by omega) hslice)))
      (Entails.of_eq (sepConj_assoc _ _ _)))
  · refine .conseq ?_ hnext
    rw [← sepConj_assoc]
    exact sepConj_mono_left R (ptsTo_unfocus_ro haddr hslice.symm)

theorem wpOps_load8_u32_byte {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {dq : Dfrac} {fullBs : List (BitVec 8)} {off : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base dq fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hoff : off < fullBs.length)
    (hnext : wpOps callees allocaBase rest
      (.i32 ((fullBs[off]'hoff).zeroExtend 32) :: env) (ptsTo base dq fullBs ∗ R) k) :
    wpOps callees allocaBase (.load .B8 false false addrIdx :: rest) env P k := by
  have hslice := readSlice_one_eq hoff
  refine wpOps_load8_u32 (dq := dq) (b := fullBs[off]'hoff) (R := PtsToFocusedRest base dq fullBs off 1 ∗ R) ?_ ?_
  · exact Entails.trans hent (Entails.trans
      (sepConj_mono_left R (Entails.of_eq (ptsTo_focus_eq_simplified haddr (by omega) hslice)))
      (Entails.of_eq (sepConj_assoc _ _ _)))
  · refine .conseq ?_ hnext
    rw [← sepConj_assoc]
    exact sepConj_mono_left R (ptsTo_unfocus_ro haddr hslice.symm)

theorem wpOps_store8_byte {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {base : BitVec 64} {fullBs : List (BitVec 8)} {off : Nat}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsTo base .full fullBs ∗ R)
    (haddr : (envGet env addrIdx).as64 = base + BitVec.ofNat 64 off)
    (hoff : off < fullBs.length)
    (hnext : wpOps callees allocaBase rest env
      (ptsTo base .full (fullBs.set off ((envGet env valIdx).as32.truncate 8)) ∗ R) k) :
    wpOps callees allocaBase (.store .B8 addrIdx valIdx :: rest) env P k := by
  have hslice := readSlice_one_eq hoff
  refine wpOps_store8 (oldB := fullBs[off]'hoff) (R := PtsToFocusedRest base .full fullBs off 1 ∗ R) ?_ ?_
  · exact Entails.trans hent (Entails.trans
      (sepConj_mono_left R (Entails.of_eq (ptsTo_focus_eq_simplified haddr (by omega) hslice)))
      (Entails.of_eq (sepConj_assoc _ _ _)))
  · refine .conseq ?_ hnext
    rw [← sepConj_assoc]
    exact sepConj_mono_left R (ptsTo_unfocus_write haddr rfl (writeSlice_singleton_eq_set hoff))

theorem wpOps_load_keep {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {w : MemWidth} {signed out64 : Bool} {addrIdx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {dq : Dfrac} {bs : List (BitVec 8)}
    {k : List Val → SepProp → Prop}
    (hlen : bs.length = w.bytes)
    (hsplit : P ⊢ ptsTo (envGet env addrIdx).as64 dq bs ∗ R)
    (hunsplit : ptsTo (envGet env addrIdx).as64 dq bs ∗ R ⊢ P)
    (hnext : wpOps callees allocaBase rest (decodeLoadVal w signed out64 bs :: env) P k) :
    wpOps callees allocaBase (.load w signed out64 addrIdx :: rest) env P k :=
  wpOps_step ⟨dq, bs, R, hlen, hsplit, .conseq hunsplit hnext⟩

theorem wpOps_loadD_keep {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {dq : Dfrac} {bs : List (BitVec 8)}
    {k : List Val → SepProp → Prop}
    (hlen : bs.length = 8)
    (hsplit : P ⊢ ptsTo (envGet env addrIdx).as64 dq bs ∗ R)
    (hunsplit : ptsTo (envGet env addrIdx).as64 dq bs ∗ R ⊢ P)
    (hnext : wpOps callees allocaBase rest
      (.v128 ((Arm64.word64OfBytesLE bs 0).zeroExtend 128) :: env) P k) :
    wpOps callees allocaBase (.loadD addrIdx :: rest) env P k :=
  wpOps_step ⟨dq, bs, R, hlen, hsplit, .conseq hunsplit hnext⟩

theorem wpOps_load32_u32 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {v : BitVec 32} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToU32 (envGet env addrIdx).as64 dq v ∗ R)
    (hnext : wpOps callees allocaBase rest (.i32 v :: env)
      (ptsToU32 (envGet env addrIdx).as64 dq v ∗ R) k) :
    wpOps callees allocaBase (.load .W32 false false addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, leBytes32 v, R, by simp [leBytes32], hent, ?_⟩
  have hdec : decodeLoadVal .W32 false false (leBytes32 v) = .i32 v := by
    simp [decodeLoadVal, Carbon.Pure.word32OfBytesLE_leBytes32]
  rw [hdec]
  exact hnext

theorem wpOps_loadPair64_u64 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {dq : Dfrac} {v1 v2 : BitVec 64} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToU64 (envGet env addrIdx).as64 dq v1 ∗
      ptsToU64 ((envGet env addrIdx).as64 + 8#64) dq v2 ∗ R)
    (hnext : wpOps callees allocaBase rest (.i64 v2 :: .i64 v1 :: env)
      (ptsToU64 (envGet env addrIdx).as64 dq v1 ∗
        ptsToU64 ((envGet env addrIdx).as64 + 8#64) dq v2 ∗ R) k) :
    wpOps callees allocaBase (.loadPair64 addrIdx :: rest) env P k := by
  refine wpOps_step ⟨dq, leBytes64 v1, leBytes64 v2, R, by simp, by simp, hent, ?_⟩
  simpa [ptsToU64, word64OfBytesLE_leBytes64] using hnext

theorem wpOps_storePair64_u64 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx val1Idx val2Idx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {old1 old2 : BitVec 64} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToU64 (envGet env addrIdx).as64 .full old1 ∗
      ptsToU64 ((envGet env addrIdx).as64 + 8#64) .full old2 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 (envGet env addrIdx).as64 .full (envGet env val1Idx).as64 ∗
        ptsToU64 ((envGet env addrIdx).as64 + 8#64) .full (envGet env val2Idx).as64 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx val1Idx val2Idx :: rest) env P k := by
  refine wpOps_step ⟨R, ?_, hnext⟩
  refine Entails.trans hent ?_
  have h1 : ptsToU64 (envGet env addrIdx).as64 .full old1 ⊢ |==> ptsToUninit (envGet env addrIdx).as64 8 := by
    simpa [ptsToU64, leBytes64] using ptsTo_uninit_of_full (envGet env addrIdx).as64 (leBytes64 old1)
  have h2 : ptsToU64 ((envGet env addrIdx).as64 + 8#64) .full old2 ⊢
      |==> ptsToUninit ((envGet env addrIdx).as64 + 8#64) 8 := by
    simpa [ptsToU64, leBytes64] using ptsTo_uninit_of_full ((envGet env addrIdx).as64 + 8#64) (leBytes64 old2)
  have h12 : (ptsToU64 (envGet env addrIdx).as64 .full old1 ∗
      ptsToU64 ((envGet env addrIdx).as64 + 8#64) .full old2) ⊢
      |==> ptsToUninit (envGet env addrIdx).as64 16 := by
    refine Entails.trans (sepConj_mono h1 h2) (Entails.trans (bupd_sepConj _ _) (bupd_mono ?_))
    exact Entails.of_eq (ptsToUninit_add (addr := (envGet env addrIdx).as64) (m := 8) (n := 8) (by decide)).symm
  refine Entails.trans (Entails.of_eq (sepConj_assoc _ _ _).symm) ?_
  exact Entails.trans (sepConj_mono_left R h12) (bupd_frame_r _ _)

theorem wpOps_storePair64_uninit {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx val1Idx val2Idx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToUninit (envGet env addrIdx).as64 16 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 (envGet env addrIdx).as64 .full (envGet env val1Idx).as64 ∗
        ptsToU64 ((envGet env addrIdx).as64 + 8#64) .full (envGet env val2Idx).as64 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx val1Idx val2Idx :: rest) env P k :=
  wpOps_step ⟨R, Entails.trans hent (bupd_intro _), hnext⟩

theorem wpOps_storePair64_uninit8 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx val1Idx val2Idx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToUninit (envGet env addrIdx).as64 8 ∗
      ptsToUninit ((envGet env addrIdx).as64 + 8#64) 8 ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU64 (envGet env addrIdx).as64 .full (envGet env val1Idx).as64 ∗
        ptsToU64 ((envGet env addrIdx).as64 + 8#64) .full (envGet env val2Idx).as64 ∗ R) k) :
    wpOps callees allocaBase (.storePair64 addrIdx val1Idx val2Idx :: rest) env P k := by
  refine wpOps_storePair64_uninit (Entails.trans hent ?_) hnext
  rw [← sepConj_assoc, ← ptsToUninit_add (addr := (envGet env addrIdx).as64) (m := 8) (n := 8) (by decide)]
  exact Entails.rfl

theorem wpOps_store32 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {addrIdx valIdx : Nat} {rest : List Op} {env : List Val} {P R : SepProp}
    {oldV : BitVec 32} {k : List Val → SepProp → Prop}
    (hent : P ⊢ ptsToU32 (envGet env addrIdx).as64 .full oldV ∗ R)
    (hnext : wpOps callees allocaBase rest env
      (ptsToU32 (envGet env addrIdx).as64 .full (envGet env valIdx).as32 ∗ R) k) :
    wpOps callees allocaBase (.store .W32 addrIdx valIdx :: rest) env P k :=
  wpOps_step ⟨R, Or.inr ⟨leBytes32 oldV, by simp [leBytes32], hent⟩, hnext⟩

/-- Extract any pure fact `P ⊢ ⌜φ⌝` into the Lean context while keeping `P` intact. -/
theorem IRReaches.assert_pure {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {P : SepProp} {φ : Prop}
    (hpure : P ⊢ ⌜φ⌝)
    (h : φ → IRReaches fn callees allocaBase post bid args P tailPost) :
    IRReaches fn callees allocaBase post bid args P tailPost := by
  have hdup : P ⊢ ⌜φ⌝ ∗ P :=
    (sepAnd_intro hpure (Entails.refl _)).trans (Entails.of_eq (pers_and_eq_sepConj _ _))
  exact IRReaches.conseq hdup (IRReaches.pure_left h)

theorem IRReaches.ptsToUninit_va_bound {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {ptr : BitVec 64} {len : Nat} {R : SepProp}
    (hpos : 0 < len)
    (h : ptr.toNat + len ≤ USER_VA_LIMIT →
      IRReaches fn callees allocaBase post bid args (ptsToUninit ptr len ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args (ptsToUninit ptr len ∗ R) tailPost :=
  IRReaches.assert_pure (Entails.trans (sepConj_elim_left _ _) (Carbon.ptsToUninit_va_bound hpos)) h

/-- Extract address-range disjointness between `ptsToUninit` and `ptsTo` inside `IRReaches`. -/
theorem IRReaches.ptsToUninit_disjoint_ptsTo {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val}
    {a1 a2 : BitVec 64} {n1 : Nat} {dq : Dfrac} {bs : List (BitVec 8)} {R : SepProp}
    (h : (n1 = 0 ∨ bs.length = 0 ∨ a1.toNat + n1 ≤ a2.toNat ∨ a2.toNat + bs.length ≤ a1.toNat) →
      IRReaches fn callees allocaBase post bid args (ptsToUninit a1 n1 ∗ ptsTo a2 dq bs ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args (ptsToUninit a1 n1 ∗ ptsTo a2 dq bs ∗ R) tailPost :=
  IRReaches.assert_pure
    (Entails.trans (Entails.of_eq (sepConj_assoc _ _ _).symm)
      (Entails.trans (sepConj_elim_left _ _) Carbon.ptsToUninit_disjoint_ptsTo)) h

/-- Extract address-range disjointness between two `ptsToUninit` regions inside `IRReaches`. -/
theorem IRReaches.ptsToUninit_disjoint_uninit {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val}
    {a1 a2 : BitVec 64} {n1 n2 : Nat} {R : SepProp}
    (h : (n1 = 0 ∨ n2 = 0 ∨ a1.toNat + n1 ≤ a2.toNat ∨ a2.toNat + n2 ≤ a1.toNat) →
      IRReaches fn callees allocaBase post bid args (ptsToUninit a1 n1 ∗ ptsToUninit a2 n2 ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args (ptsToUninit a1 n1 ∗ ptsToUninit a2 n2 ∗ R) tailPost :=
  IRReaches.assert_pure
    (Entails.trans (Entails.of_eq (sepConj_assoc _ _ _).symm)
      (Entails.trans (sepConj_elim_left _ _) Carbon.ptsToUninit_disjoint_uninit)) h

/-- Extract the user-VA non-wraparound bound for the `i`-th stack alloca inside `IRReaches`. -/
theorem IRReaches.alloca_va_bound {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {allocas : List Nat} {i sz : Nat} {R : SepProp}
    (hi : allocas[i]? = some sz) (hpos : 0 < sz)
    (h : (allocaBase i).toNat + sz ≤ USER_VA_LIMIT →
      IRReaches fn callees allocaBase post bid args (allocasUninit allocaBase allocas 0 ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args (allocasUninit allocaBase allocas 0 ∗ R) tailPost :=
  IRReaches.assert_pure (Entails.trans (sepConj_elim_left _ _) (allocasUninit_va_bound hi hpos)) h

/-- Extract disjointness between a non-empty `ptsTo` buffer and the `i`-th stack alloca inside `IRReaches`. -/
theorem IRReaches.alloca_disjoint_ptsTo {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {allocas : List Nat} {i sz : Nat}
    {ptr : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)} {R : SepProp}
    (hi : allocas[i]? = some sz) (hsz : 0 < sz) (hbs : 0 < bs.length)
    (h : ((allocaBase i).toNat + sz ≤ ptr.toNat ∨ ptr.toNat + bs.length ≤ (allocaBase i).toNat) →
      IRReaches fn callees allocaBase post bid args
        (ptsTo ptr dq bs ∗ allocasUninit allocaBase allocas 0 ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args
      (ptsTo ptr dq bs ∗ allocasUninit allocaBase allocas 0 ∗ R) tailPost :=
  IRReaches.assert_pure
    (Entails.trans (Entails.of_eq (sepConj_assoc _ _ _).symm)
      (Entails.trans (sepConj_elim_left _ _) (allocasUninit_disjoint_ptsTo hi hsz hbs))) h

/-- Extract disjointness between a non-empty `ptsToUninit` buffer and the `i`-th stack alloca inside `IRReaches`. -/
theorem IRReaches.alloca_disjoint_uninit {fn : IRFn} {callees : CalleeEnv}
    {allocaBase : AllocaId → BitVec 64} {post tailPost : List Val → SepProp}
    {bid : BlockId} {args : List Val} {allocas : List Nat} {i sz : Nat}
    {ptr : BitVec 64} {n : Nat} {R : SepProp}
    (hi : allocas[i]? = some sz) (hsz : 0 < sz) (hn : 0 < n)
    (h : ((allocaBase i).toNat + sz ≤ ptr.toNat ∨ ptr.toNat + n ≤ (allocaBase i).toNat) →
      IRReaches fn callees allocaBase post bid args
        (ptsToUninit ptr n ∗ allocasUninit allocaBase allocas 0 ∗ R) tailPost) :
    IRReaches fn callees allocaBase post bid args
      (ptsToUninit ptr n ∗ allocasUninit allocaBase allocas 0 ∗ R) tailPost :=
  IRReaches.assert_pure
    (Entails.trans (Entails.of_eq (sepConj_assoc _ _ _).symm)
      (Entails.trans (sepConj_elim_left _ _) (allocasUninit_disjoint_uninit hi hsz hn))) h

theorem wpOps_call {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {retCount : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hnext : ∀ retVals : List Val, retVals.length = retCount →
      (∀ v ∈ retVals, ∃ x : BitVec 64, v = .i64 x) →
      wpOps callees allocaBase rest (retVals.reverse ++ env)
        (spec.post (envGetList env argIdxs) retVals ∗ R) k) :
    wpOps callees allocaBase (.call sym argIdxs retCount :: rest) env P k :=
  wpOps_step ⟨spec, R, hcall, hent, hnext⟩

theorem wpOps_call0 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hnext : wpOps callees allocaBase rest env (spec.post (envGetList env argIdxs) [] ∗ R) k) :
    wpOps callees allocaBase (.call sym argIdxs 0 :: rest) env P k :=
  wpOps_step ⟨spec, R, hcall, hent, fun rv hlen _ => by
    cases rv with
    | nil => exact hnext
    | cons _ _ => simp at hlen⟩

theorem wpOps_call1 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hnext : ∀ v0 : BitVec 64,
      wpOps callees allocaBase rest (.i64 v0 :: env) (spec.post (envGetList env argIdxs) [.i64 v0] ∗ R) k) :
    wpOps callees allocaBase (.call sym argIdxs 1 :: rest) env P k :=
  wpOps_step ⟨spec, R, hcall, hent, fun rv hlen hi64 => by
    rcases rv with _ | ⟨v0, _ | _⟩
    · simp at hlen
    · obtain ⟨x0, rfl⟩ := hi64 v0 (by simp)
      exact hnext x0
    · simp at hlen⟩

theorem wpOps_call2 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hnext : ∀ v0 v1 : BitVec 64,
      wpOps callees allocaBase rest (.i64 v1 :: .i64 v0 :: env)
        (spec.post (envGetList env argIdxs) [.i64 v0, .i64 v1] ∗ R) k) :
    wpOps callees allocaBase (.call sym argIdxs 2 :: rest) env P k :=
  wpOps_step ⟨spec, R, hcall, hent, fun rv hlen hi64 => by
    rcases rv with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩
    · simp at hlen
    · simp at hlen
    · obtain ⟨x0, rfl⟩ := hi64 v0 (by simp)
      obtain ⟨x1, rfl⟩ := hi64 v1 (by simp)
      exact hnext x0 x1
    · simp at hlen⟩

theorem wpOps_callIndirect {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {targetIdx : VarId} {argIdxs : List VarId} {retCount : Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCallAddr (envGet env targetIdx).as64 spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hnext : ∀ retVals : List Val, retVals.length = retCount →
      (∀ v ∈ retVals, ∃ x : BitVec 64, v = .i64 x) →
      wpOps callees allocaBase rest (retVals.reverse ++ env)
        (spec.post (envGetList env argIdxs) retVals ∗ R) k) :
    wpOps callees allocaBase (.callIndirect targetIdx argIdxs retCount :: rest) env P k :=
  wpOps_step ⟨spec, R, hcall, hent, hnext⟩

theorem wpOps_callIndirect0 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {targetIdx : VarId} {argIdxs : List VarId} {rest : List Op}
    {env : List Val} {P R : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCallAddr (envGet env targetIdx).as64 spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hnext : wpOps callees allocaBase rest env (spec.post (envGetList env argIdxs) [] ∗ R) k) :
    wpOps callees allocaBase (.callIndirect targetIdx argIdxs 0 :: rest) env P k :=
  wpOps_step ⟨spec, R, hcall, hent, fun rv hlen _ => by
    cases rv with
    | nil => exact hnext
    | cons _ _ => simp at hlen⟩

theorem wpOps_callIndirect1 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {targetIdx : VarId} {argIdxs : List VarId} {rest : List Op}
    {env : List Val} {P R : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCallAddr (envGet env targetIdx).as64 spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hnext : ∀ v0 : BitVec 64,
      wpOps callees allocaBase rest (.i64 v0 :: env) (spec.post (envGetList env argIdxs) [.i64 v0] ∗ R) k) :
    wpOps callees allocaBase (.callIndirect targetIdx argIdxs 1 :: rest) env P k :=
  wpOps_step ⟨spec, R, hcall, hent, fun rv hlen hi64 => by
    rcases rv with _ | ⟨v0, _ | _⟩
    · simp at hlen
    · obtain ⟨x0, rfl⟩ := hi64 v0 (by simp)
      exact hnext x0
    · simp at hlen⟩

theorem wpOps_callIndirect2 {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {targetIdx : VarId} {argIdxs : List VarId} {rest : List Op}
    {env : List Val} {P R : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCallAddr (envGet env targetIdx).as64 spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hnext : ∀ v0 v1 : BitVec 64,
      wpOps callees allocaBase rest (.i64 v1 :: .i64 v0 :: env)
        (spec.post (envGetList env argIdxs) [.i64 v0, .i64 v1] ∗ R) k) :
    wpOps callees allocaBase (.callIndirect targetIdx argIdxs 2 :: rest) env P k :=
  wpOps_step ⟨spec, R, hcall, hent, fun rv hlen hi64 => by
    rcases rv with _ | ⟨v0, _ | ⟨v1, _ | _⟩⟩
    · simp at hlen
    · simp at hlen
    · obtain ⟨x0, rfl⟩ := hi64 v0 (by simp)
      obtain ⟨x1, rfl⟩ := hi64 v1 (by simp)
      exact hnext x0 x1
    · simp at hlen⟩

/-! ## Reduced-Postcondition Call & Tail-Call Helpers (for `ir_call`) -/

theorem wpOps_call0_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {rest : List Op}
    {env : List Val} {P R postP : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ |==> (spec.pre (envGetList env argIdxs) ∗ R))
    (hpostEq : spec.post (envGetList env argIdxs) [] = postP)
    (hnext : wpOps callees allocaBase rest env (postP ∗ R) k) :
    wpOps callees allocaBase (.call sym argIdxs 0 :: rest) env P k :=
  wpOps_bupd hent (wpOps_call0 hcall Entails.rfl (hpostEq ▸ hnext))

theorem wpOps_call1_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {postP : BitVec 64 → SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ |==> (spec.pre (envGetList env argIdxs) ∗ R))
    (hpostEq : ∀ v0 : BitVec 64, spec.post (envGetList env argIdxs) [.i64 v0] = postP v0)
    (hnext : ∀ v0 : BitVec 64, wpOps callees allocaBase rest (.i64 v0 :: env) (postP v0 ∗ R) k) :
    wpOps callees allocaBase (.call sym argIdxs 1 :: rest) env P k :=
  wpOps_bupd hent (wpOps_call1 hcall Entails.rfl fun v0 => (hpostEq v0) ▸ hnext v0)

theorem wpOps_call2_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {rest : List Op}
    {env : List Val} {P R : SepProp} {postP : BitVec 64 → BitVec 64 → SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ |==> (spec.pre (envGetList env argIdxs) ∗ R))
    (hpostEq : ∀ v0 v1 : BitVec 64,
      spec.post (envGetList env argIdxs) [.i64 v0, .i64 v1] = postP v0 v1)
    (hnext : ∀ v0 v1 : BitVec 64,
      wpOps callees allocaBase rest (.i64 v1 :: .i64 v0 :: env) (postP v0 v1 ∗ R) k) :
    wpOps callees allocaBase (.call sym argIdxs 2 :: rest) env P k :=
  wpOps_bupd hent (wpOps_call2 hcall Entails.rfl fun v0 v1 => (hpostEq v0 v1) ▸ hnext v0 v1)

theorem wpOps_callIndirect0_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {targetIdx : VarId} {argIdxs : List VarId} {rest : List Op}
    {env : List Val} {P R postP : SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCallAddr (envGet env targetIdx).as64 spec)
    (hent : P ⊢ |==> (spec.pre (envGetList env argIdxs) ∗ R))
    (hpostEq : spec.post (envGetList env argIdxs) [] = postP)
    (hnext : wpOps callees allocaBase rest env (postP ∗ R) k) :
    wpOps callees allocaBase (.callIndirect targetIdx argIdxs 0 :: rest) env P k :=
  wpOps_bupd hent (wpOps_callIndirect0 hcall Entails.rfl (hpostEq ▸ hnext))

theorem wpOps_callIndirect1_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {targetIdx : VarId} {argIdxs : List VarId} {rest : List Op}
    {env : List Val} {P R : SepProp} {postP : BitVec 64 → SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCallAddr (envGet env targetIdx).as64 spec)
    (hent : P ⊢ |==> (spec.pre (envGetList env argIdxs) ∗ R))
    (hpostEq : ∀ v0 : BitVec 64, spec.post (envGetList env argIdxs) [.i64 v0] = postP v0)
    (hnext : ∀ v0 : BitVec 64, wpOps callees allocaBase rest (.i64 v0 :: env) (postP v0 ∗ R) k) :
    wpOps callees allocaBase (.callIndirect targetIdx argIdxs 1 :: rest) env P k :=
  wpOps_bupd hent (wpOps_callIndirect1 hcall Entails.rfl fun v0 => (hpostEq v0) ▸ hnext v0)

theorem wpOps_callIndirect2_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {targetIdx : VarId} {argIdxs : List VarId} {rest : List Op}
    {env : List Val} {P R : SepProp} {postP : BitVec 64 → BitVec 64 → SepProp} {spec : IRCallSpec}
    {k : List Val → SepProp → Prop}
    (hcall : callees.hasCallAddr (envGet env targetIdx).as64 spec)
    (hent : P ⊢ |==> (spec.pre (envGetList env argIdxs) ∗ R))
    (hpostEq : ∀ v0 v1 : BitVec 64,
      spec.post (envGetList env argIdxs) [.i64 v0, .i64 v1] = postP v0 v1)
    (hnext : ∀ v0 v1 : BitVec 64,
      wpOps callees allocaBase rest (.i64 v1 :: .i64 v0 :: env) (postP v0 v1 ∗ R) k) :
    wpOps callees allocaBase (.callIndirect targetIdx argIdxs 2 :: rest) env P k :=
  wpOps_bupd hent (wpOps_callIndirect2 hcall Entails.rfl fun v0 v1 => (hpostEq v0 v1) ▸ hnext v0 v1)

theorem wpOps_tailCall_nil_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {env : List Val} {P R : SepProp}
    {postP : List Val → SepProp} {spec : IRCallSpec}
    {onJump : BlockId → List Val → SepProp → Prop}
    {onRet onTailRet : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ |==> (spec.pre (envGetList env argIdxs) ∗ R))
    (hpostEq : ∀ rv : List Val, spec.post (envGetList env argIdxs) rv = postP rv)
    (hret : ∀ rv : List Val, onRet rv (postP rv ∗ R)) :
    wpOps callees allocaBase [] env P
      (fun env' P' => wpTerm callees onJump onRet (.tailCall sym argIdxs) env' P' [] allocaBase onTailRet) :=
  wpOps_bupd hent (wpOps_nil_intro ⟨spec, R, hcall, Entails.rfl, fun rv => (hpostEq rv) ▸ hret rv⟩)

theorem wpOps_tailCall_alloca_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {env : List Val} {P R : SepProp}
    {sz : Nat} {restAllocas : List Nat}
    {postP : List Val → SepProp} {spec : IRCallSpec}
    {onJump : BlockId → List Val → SepProp → Prop}
    {onRet onTailRet : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ |==> (spec.pre (envGetList env argIdxs) ∗ allocasUninit allocaBase (sz :: restAllocas) 0 ∗ R))
    (hpostEq : ∀ rv : List Val, spec.post (envGetList env argIdxs) rv = postP rv)
    (hret : ∀ rv : List Val, onTailRet rv (postP rv ∗ R)) :
    wpOps callees allocaBase [] env P
      (fun env' P' => wpTerm callees onJump onRet (.tailCall sym argIdxs) env' P'
        (sz :: restAllocas) allocaBase onTailRet) :=
  wpOps_bupd hent (wpOps_nil_intro ⟨spec, R, hcall, Entails.rfl, fun rv => (hpostEq rv) ▸ hret rv⟩)

theorem wpTerm_tailCall_nil_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {env : List Val} {P R : SepProp}
    {postP : List Val → SepProp} {spec : IRCallSpec}
    {onJump : BlockId → List Val → SepProp → Prop}
    {onRet onTailRet : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ R)
    (hpostEq : ∀ rv : List Val, spec.post (envGetList env argIdxs) rv = postP rv)
    (hret : ∀ rv : List Val, onRet rv (postP rv ∗ R)) :
    wpTerm callees onJump onRet (.tailCall sym argIdxs) env P [] allocaBase onTailRet :=
  ⟨spec, R, hcall, hent, fun rv => (hpostEq rv) ▸ hret rv⟩

theorem wpTerm_tailCall_alloca_post_rw {callees : CalleeEnv} {allocaBase : AllocaId → BitVec 64}
    {sym : SymId} {argIdxs : List Nat} {env : List Val} {P R : SepProp}
    {sz : Nat} {restAllocas : List Nat}
    {postP : List Val → SepProp} {spec : IRCallSpec}
    {onJump : BlockId → List Val → SepProp → Prop}
    {onRet onTailRet : List Val → SepProp → Prop}
    (hcall : callees.hasCall sym spec)
    (hent : P ⊢ spec.pre (envGetList env argIdxs) ∗ allocasUninit allocaBase (sz :: restAllocas) 0 ∗ R)
    (hpostEq : ∀ rv : List Val, spec.post (envGetList env argIdxs) rv = postP rv)
    (hret : ∀ rv : List Val, onTailRet rv (postP rv ∗ R)) :
    wpTerm callees onJump onRet (.tailCall sym argIdxs) env P (sz :: restAllocas) allocaBase onTailRet :=
  ⟨spec, R, hcall, hent, fun rv => (hpostEq rv) ▸ hret rv⟩

end VDec.IR
