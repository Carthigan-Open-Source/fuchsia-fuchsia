/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Transfer.Sim
import ProofLib.Sep.Tactics

/-!
# Hybrid Functionalization over Mutable `MProg` (`VDec.Transfer.Functionalize`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Embeds purely functional specifications and proofs directly inside general mutable
  `VDec.Extract.MProg` programs wherever sub-components are functionalizable:
  - Pure value computations (`funcPure`, `MProgOk.of_funcPure`, `MProgOk.of_funcPure_bind`).
  - Pure state-passing region transformers (`FunctionalizesState`, `MProgOk.of_evalMProgPure_bind`,
    `funcStateStep`, `ofState`).
  - Owned struct transformers via `VDec.High.StructCodec` (`FunctionalizesStruct`,
    `funcStructUpdate`, `funcStructUpdate_standalone`, `funcStructUpdate_void`).
  - Contiguous byte/slice loops (`evalMProgPure_forRangeM_byteLoop`, `funcByteLoop`,
    `funcByteLoop_forRangeM`, `funcSliceLoop`, `funcByteLoop_abi_void_sound`,
    `funcByteLoop_abi_sound`).
  - Hybrid composition (`hybrid_block_transfer`, `hybrid_struct_block_transfer`,
    `hybrid_slice_block_transfer`, `hybrid_block_refines`) embedding functionalized inner blocks
    inside larger effectful `MProg` computations with outer calls and mutations.
-/

public section

set_option autoImplicit false

namespace VDec.Transfer

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift VDec.Extract VDec.High

/-! ## 1. Pure Function Embedding (`funcPure`) -/

/-- Embed any pure Lean function `f : α → β` into `MProg`. -/
@[expose] def funcPure {α β : Type} (f : α → β) (a : α) : MProg β :=
  .ret (f a)

/-- Lift a pure functional correctness theorem `∀ x, Pre x → Post (f x)` into `MProgOk` on
    `funcPure f a`. -/
theorem MProgOk.of_funcPure {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β : Type}
    {f : α → β} {a : α} {Pre : α → Prop} {Post : β → Prop}
    {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hpre : Pre a)
    (hspec : ∀ x, Pre x → Post (f x))
    (hpost : Post (f a) → rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q (f a) rw) :
    MProgOk callees ro tailPost (funcPure f a) rw P Q :=
  MProgOk.ret (hpost (hspec a hpre))

/-- Continuation form of `MProgOk.of_funcPure`: reduces `(funcPure f a).bind k` to `k (f a)` with
    `Post (f a)` available in scope. -/
theorem MProgOk.of_funcPure_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β γ : Type}
    {f : α → β} {a : α} {k : β → MProg γ} {Pre : α → Prop} {Post : β → Prop}
    {rw : List RWRegion} {P : SepProp} {Q : γ → List RWRegion → SepProp}
    (hpre : Pre a)
    (hspec : ∀ x, Pre x → Post (f x))
    (hk : Post (f a) → MProgOk callees ro tailPost (k (f a)) rw P Q) :
    MProgOk callees ro tailPost ((funcPure f a).bind k) rw P Q := by
  simp only [funcPure, MProg.ret_bind]
  exact hk (hspec a hpre)

/-- Transfer a pure functional specification on `funcPure f a` through any `MProgRefines` target
    program `pBin`. -/
theorem MProgOk.of_funcPure_refines {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β : Type}
    {f : α → β} {a : α} {pBin : MProg β} {Pre : α → Prop} {Post : β → Prop}
    {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (href : MProgRefines callees ro (funcPure f a) pBin)
    (hpre : Pre a)
    (hspec : ∀ x, Pre x → Post (f x))
    (hpost : Post (f a) → rwRegionsOwn rw ∗ regionsOwn ro ∗ P ⊢ |==> Q (f a) rw) :
    MProgOk callees ro tailPost pBin rw P Q :=
  href tailPost rw P Q (MProgOk.of_funcPure hpre hspec hpost)

/-! ## 2. Pure State-Transformer Embedding (`funcStateStep`, `ofState`) -/

/-- Zero-separation-logic bind reduction for call-free `MProg` steps: if `evalMProgPure` evaluates
    `p` on `(ro, rw)` to `some (a, rw')`, then `MProgOk` on `p.bind k` reduces directly to `k a`
    on `rw'` without touching `P` or `Q`. -/
theorem MProgOk.of_evalMProgPure_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β : Type} :
    ∀ {p : MProg α} {k : α → MProg β} {rw rw' : List RWRegion} {a : α}
      {P : SepProp} {Q : β → List RWRegion → SepProp},
      evalMProgPure (sepRegionsToMem ro) p rw = some (a, rw') →
      MProgOk callees ro tailPost (k a) rw' P Q →
      MProgOk callees ro tailPost (p.bind k) rw P Q
  | .ret a0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure, Option.some.injEq, Prod.mk.injEq] at heval
      rcases heval with ⟨rfl, rfl⟩
      exact hk
  | .fail, _, _, _, _, _, _, heval, _ => by cases heval
  | .undef64 _, _, _, _, _, _, _, heval, _ => by cases heval
  | .readMem addr w k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hmem : readStateMem (sepRegionsToMem ro) rw addr w with
      | none => simp [hmem] at heval
      | some bs =>
          simp only [hmem] at heval
          exact MProgOk.readMem hmem (MProgOk.of_evalMProgPure_bind heval hk)
  | .readMem16 addr k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hmem : readStateMem16 (sepRegionsToMem ro) rw addr with
      | none => simp [hmem] at heval
      | some bs =>
          simp only [hmem] at heval
          exact MProgOk.readMem16 hmem (MProgOk.of_evalMProgPure_bind heval hk)
  | .readMem32 addr k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hmem : readStateMem32 (sepRegionsToMem ro) rw addr with
      | none => simp [hmem] at heval
      | some bs =>
          simp only [hmem] at heval
          exact MProgOk.readMem32 hmem (MProgOk.of_evalMProgPure_bind heval hk)
  | .readMemN addr len k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hmem : readStateMemN (sepRegionsToMem ro) rw addr len with
      | none => simp [hmem] at heval
      | some bs =>
          simp only [hmem] at heval
          exact MProgOk.readMemN hmem (MProgOk.of_evalMProgPure_bind heval hk)
  | .writeMem addr patch k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hwr : writeRWRegions rw addr patch with
      | none => simp [hwr] at heval
      | some rw1 =>
          simp only [hwr] at heval
          exact MProgOk.writeMem hwr (MProgOk.of_evalMProgPure_bind heval hk)
  | .readAtomic addr w k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hal : w.isAligned addr with
      | false => simp [hal] at heval
      | true =>
          simp only [hal, ↓reduceIte] at heval
          cases hmem : readStateMem (sepRegionsToMem ro) rw addr w with
          | none => simp [hmem] at heval
          | some bs =>
              simp only [hmem] at heval
              exact MProgOk.readAtomic hal hmem (MProgOk.of_evalMProgPure_bind heval hk)
  | .writeAtomic addr w patch k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hcond : (w.isAligned addr && patch.length == w.bytes) with
      | false => simp [hcond] at heval
      | true =>
          simp only [hcond, ↓reduceIte] at heval
          have hpair := Bool.and_eq_true_iff.mp hcond
          have hal : w.isAligned addr = true := hpair.1
          have hlen : patch.length = w.bytes := beq_iff_eq.mp hpair.2
          cases hwr : writeRWRegions rw addr patch with
          | none => simp [hwr] at heval
          | some rw1 =>
              simp only [hwr] at heval
              exact MProgOk.writeAtomic hal hlen hwr (MProgOk.of_evalMProgPure_bind heval hk)
  | .atomicRmwOp op w addr val k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hal : w.isAligned addr with
      | false => simp [hal] at heval
      | true =>
          simp only [hal, ↓reduceIte] at heval
          cases hmem : readRWRegions rw addr w with
          | uninit => simp [hmem] at heval
          | miss => simp [hmem] at heval
          | hit oldBs =>
              simp only [hmem] at heval
              cases hwr : writeRWRegions rw addr (encodeAtomicRmwBytes op w oldBs (.i64 val)) with
              | none => simp [hwr] at heval
              | some rw1 =>
                  simp only [hwr] at heval
                  exact MProgOk.atomicRmwOp hal hmem hwr (MProgOk.of_evalMProgPure_bind heval hk)
  | .casOp w addr cmp newVal k0, k, rw, rw', a, P, Q, heval, hk => by
      simp only [evalMProgPure] at heval
      cases hal : w.isAligned addr with
      | false => simp [hal] at heval
      | true =>
          simp only [hal, ↓reduceIte] at heval
          cases hmem : readRWRegions rw addr w with
          | uninit => simp [hmem] at heval
          | miss => simp [hmem] at heval
          | hit oldBs =>
              simp only [hmem] at heval
              cases hwr : writeRWRegions rw addr (encodeCasBytes w oldBs (.i64 cmp) (.i64 newVal)) with
              | none => simp [hwr] at heval
              | some rw1 =>
                  simp only [hwr] at heval
                  exact MProgOk.casOp hal hmem hwr (MProgOk.of_evalMProgPure_bind heval hk)
  | .stxrOp _ _ _ _, _, _, _, _, _, _, heval, _ => by cases heval
  | .call _ _ _ _, _, _, _, _, _, _, heval, _ => by cases heval
  | .callIndirect _ _ _ _, _, _, _, _, _, _, heval, _ => by cases heval
  | .tailCall _ _, _, _, _, _, _, _, heval, _ => by cases heval
  | .tailCallIndirect _ _, _, _, _, _, _, _, heval, _ => by cases heval
  | .callNoRet _ _, _, _, _, _, _, _, heval, _ => by cases heval

/-- Predicate asserting that a call-free `MProg` computation `p` realizes the pure state
    transformer `f : List RWRegion → Option (α × List RWRegion)` under read-only memory `ro`. -/
@[expose] def FunctionalizesState {α : Type} (ro : List ReadRegion)
    (f : List RWRegion → Option (α × List RWRegion)) (p : MProg α) : Prop :=
  ∀ rw a rw', f rw = some (a, rw') → evalMProgPure ro p rw = some (a, rw')

/-- Continuation rule for a functionalized state step: if `p` realizes pure state transformer `f`
    and `f rw = some (a, rw')`, reduce `p.bind k` directly to `k a` on `rw'` with zero separation
    logic. -/
theorem funcStateStep {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β : Type}
    {f : List RWRegion → Option (α × List RWRegion)}
    {p : MProg α} {k : α → MProg β}
    {rw rw' : List RWRegion} {a : α} {P : SepProp}
    {Q : β → List RWRegion → SepProp}
    (hfunc : FunctionalizesState (sepRegionsToMem ro) f p)
    (hf : f rw = some (a, rw'))
    (hk : MProgOk callees ro tailPost (k a) rw' P Q) :
    MProgOk callees ro tailPost (p.bind k) rw P Q :=
  MProgOk.of_evalMProgPure_bind (hfunc rw a rw' hf) hk

/-- Standalone rule (`ofState`) lifting a pure state transformer `f` realized by `p` directly into
    `MProgOk`. -/
theorem ofState {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α : Type}
    {f : List RWRegion → Option (α × List RWRegion)}
    {p : MProg α} {rw rw' : List RWRegion} {a : α} {P : SepProp}
    {Q : α → List RWRegion → SepProp}
    (hfunc : FunctionalizesState (sepRegionsToMem ro) f p)
    (hf : f rw = some (a, rw'))
    (hpost : rwRegionsOwn rw' ∗ regionsOwn ro ∗ P ⊢ |==> Q a rw') :
    MProgOk callees ro tailPost p rw P Q :=
  MProgOk.of_evalMProgPure (hfunc rw a rw' hf) hpost

/-- Lift a pure state-transformer specification `∀ rw, Pre rw → ∃ a rw', f rw = some (a, rw') ∧
    Post a rw'` into `MProgOk` on `p.bind k`. -/
theorem funcStateStep_spec {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β : Type}
    {f : List RWRegion → Option (α × List RWRegion)}
    {p : MProg α} {k : α → MProg β}
    {Pre : List RWRegion → Prop} {Post : α → List RWRegion → Prop}
    {rw : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hfunc : FunctionalizesState (sepRegionsToMem ro) f p)
    (hpre : Pre rw)
    (hspec : ∀ rw0, Pre rw0 → ∃ a rw', f rw0 = some (a, rw') ∧ Post a rw')
    (hk : ∀ a rw', Post a rw' → MProgOk callees ro tailPost (k a) rw' P Q) :
    MProgOk callees ro tailPost (p.bind k) rw P Q := by
  obtain ⟨a, rw', hf, hpost⟩ := hspec rw hpre
  exact funcStateStep hfunc hf (hk a rw' hpost)

/-! ## 3. Owned Struct Functionalization (`funcStructUpdate`) -/

/-- Predicate asserting that a call-free `MProg` computation `p` updates a head `RWRegion` encoding
    `s : S` (via `c : StructCodec S`) in place to `(f s).1` and returns `(f s).2`, leaving all tail
    regions `rest` untouched. -/
@[expose] def FunctionalizesStruct {S α : Type} (ro : List ReadRegion)
    (c : StructCodec S) (base : BitVec 64) (Pre : S → Prop)
    (f : S → S × α) (p : MProg α) : Prop :=
  ∀ (s : S) (rest : List RWRegion), Pre s →
    evalMProgPure ro p ((base, c.encode s) :: rest) =
      some ((f s).2, (base, c.encode (f s).1) :: rest)

/-- Lift a pure functional struct correctness theorem `∀ s, Pre s → Post (f s)` directly into a
    mutable `MProgOk` continuation step on a head `RWRegion` holding `c.encode s`. -/
theorem funcStructUpdate {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {S α β : Type}
    {c : StructCodec S} {base : BitVec 64}
    {Pre : S → Prop} {Post : S × α → Prop}
    {f : S → S × α} {p : MProg α} {k : α → MProg β}
    {s : S} {rest : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hfunc : FunctionalizesStruct (sepRegionsToMem ro) c base Pre f p)
    (hspec : ∀ s0, Pre s0 → Post (f s0))
    (hpre : Pre s)
    (hk : Post (f s) →
      MProgOk callees ro tailPost (k (f s).2) ((base, c.encode (f s).1) :: rest) P Q) :
    MProgOk callees ro tailPost (p.bind k) ((base, c.encode s) :: rest) P Q :=
  MProgOk.of_evalMProgPure_bind (hfunc s rest hpre) (hk (hspec s hpre))

/-- Standalone `MProgOk` rule for `funcStructUpdate` exposing `structOwn c base (f s).1` in the
    postcondition. -/
theorem funcStructUpdate_standalone {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {S α : Type}
    {c : StructCodec S} {base : BitVec 64}
    {Pre : S → Prop} {Post : S × α → Prop}
    {f : S → S × α} {p : MProg α}
    {s : S} {rest : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hfunc : FunctionalizesStruct (sepRegionsToMem ro) c base Pre f p)
    (hspec : ∀ s0, Pre s0 → Post (f s0))
    (hpre : Pre s)
    (hpost : Post (f s) →
      structOwn c base (f s).1 ∗ rwRegionsOwn rest ∗ regionsOwn ro ∗ P ⊢ |==>
        Q (f s).2 ((base, c.encode (f s).1) :: rest)) :
    MProgOk callees ro tailPost p ((base, c.encode s) :: rest) P Q := by
  refine MProgOk.of_evalMProgPure (hfunc s rest hpre) ?_
  have h1 : rwRegionsOwn ((base, c.encode (f s).1) :: rest) ∗ regionsOwn ro ∗ P ⊢
      structOwn c base (f s).1 ∗ rwRegionsOwn rest ∗ regionsOwn ro ∗ P := by
    simp only [rwRegionsOwn, structOwn_eq_rwBytesOwn]
    sep_perm
  exact Entails.trans h1 (hpost (hspec s hpre))

/-- Specialization of `funcStructUpdate` for in-place void (`Unit`-returning) struct transformers
    `f : S → S`. -/
theorem funcStructUpdate_void {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {S β : Type}
    {c : StructCodec S} {base : BitVec 64}
    {Pre Post : S → Prop} {f : S → S} {p : MProg Unit} {k : Unit → MProg β}
    {s : S} {rest : List RWRegion} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hfunc : ∀ (s0 : S) (r : List RWRegion), Pre s0 →
      evalMProgPure (sepRegionsToMem ro) p ((base, c.encode s0) :: r) =
        some ((), (base, c.encode (f s0)) :: r))
    (hspec : ∀ s0, Pre s0 → Post (f s0))
    (hpre : Pre s)
    (hk : Post (f s) →
      MProgOk callees ro tailPost (k ()) ((base, c.encode (f s)) :: rest) P Q) :
    MProgOk callees ro tailPost (p.bind k) ((base, c.encode s) :: rest) P Q :=
  MProgOk.of_evalMProgPure_bind (hfunc s rest hpre) (hk (hspec s hpre))

/-! ## 4. Byte-List & Typed-Slice Loop Functionalization (`funcByteLoop`, `funcSliceLoop`) -/

/-- Stepwise functionalization of an imperative `forRangeM` loop over `RWRegion.init base bs :: rest`
    into `VDec.High.forRangePure n stepPure bs`. -/
theorem evalMProgPure_forRangeM_byteLoop (ro : List ReadRegion)
    (base : BitVec 64) (rest : List RWRegion) (len : Nat)
    (stepM : Nat → Unit → MProg Unit) (stepPure : Nat → List (BitVec 8) → List (BitVec 8)) :
    ∀ (n : Nat) (bs : List (BitVec 8)),
      bs.length = len →
      (∀ i cur, i < n → cur.length = len →
        evalMProgPure ro (stepM i ()) (RWRegion.init base cur :: rest) =
          some ((), RWRegion.init base (stepPure i cur) :: rest) ∧
        (stepPure i cur).length = len) →
      evalMProgPure ro (forRangeM n stepM ()) (RWRegion.init base bs :: rest) =
        some ((), RWRegion.init base (forRangePure n stepPure bs) :: rest) ∧
      (forRangePure n stepPure bs).length = len
  | 0, bs, hlen, _ => ⟨rfl, hlen⟩
  | n + 1, bs, hlen, hstep => by
      have hsub : ∀ i cur, i < n → cur.length = len →
          evalMProgPure ro (stepM i ()) (RWRegion.init base cur :: rest) =
            some ((), RWRegion.init base (stepPure i cur) :: rest) ∧
          (stepPure i cur).length = len :=
        fun i cur hi hcur => hstep i cur (by omega) hcur
      obtain ⟨hprev, hlenPrev⟩ :=
        evalMProgPure_forRangeM_byteLoop ro base rest len stepM stepPure n bs hlen hsub
      obtain ⟨hlast, hlenLast⟩ := hstep n (forRangePure n stepPure bs) (by omega) hlenPrev
      refine ⟨?_, hlenLast⟩
      rw [forRangeM_succ_back, evalMProgPure_bind, hprev]
      simpa only [Option.bind_some, forRangePure_succ] using hlast

/-- Transfer ANY pure functional correctness theorem `∀ bs, Pre bs → Post (f bs)` about a byte-list
    transformer `f : List (BitVec 8) → List (BitVec 8)` directly into `MProgOk` on a mutable loop
    `p` operating on `RWRegion.init base bs :: rest`. -/
theorem funcByteLoop {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β : Type}
    {base : BitVec 64} {rest : List RWRegion}
    {f : List (BitVec 8) → List (BitVec 8)}
    {Pre Post : List (BitVec 8) → Prop}
    {p : MProg α} {k : α → MProg β} {a : α}
    {bs : List (BitVec 8)} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hmatch : ∀ bs0, Pre bs0 →
      evalMProgPure (sepRegionsToMem ro) p (RWRegion.init base bs0 :: rest) =
        some (a, RWRegion.init base (f bs0) :: rest))
    (hspec : ∀ bs0, Pre bs0 → Post (f bs0))
    (hpre : Pre bs)
    (hk : Post (f bs) →
      MProgOk callees ro tailPost (k a) (RWRegion.init base (f bs) :: rest) P Q) :
    MProgOk callees ro tailPost (p.bind k) (RWRegion.init base bs :: rest) P Q :=
  MProgOk.of_evalMProgPure_bind (hmatch bs hpre) (hk (hspec bs hpre))

/-- Specialization of `funcByteLoop` directly for `forRangeM n stepM ()` matched against
    `VDec.High.forRangePure n stepPure`. -/
theorem funcByteLoop_forRangeM {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {β : Type}
    {base : BitVec 64} {rest : List RWRegion} {n len : Nat}
    {stepM : Nat → Unit → MProg Unit}
    {stepPure : Nat → List (BitVec 8) → List (BitVec 8)}
    {Post : List (BitVec 8) → Prop} {k : Unit → MProg β}
    {bs : List (BitVec 8)} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hlen : bs.length = len)
    (hstep : ∀ i cur, i < n → cur.length = len →
      evalMProgPure (sepRegionsToMem ro) (stepM i ()) (RWRegion.init base cur :: rest) =
        some ((), RWRegion.init base (stepPure i cur) :: rest) ∧
      (stepPure i cur).length = len)
    (hspec : Post (forRangePure n stepPure bs))
    (hk : Post (forRangePure n stepPure bs) → (forRangePure n stepPure bs).length = len →
      MProgOk callees ro tailPost (k ())
        (RWRegion.init base (forRangePure n stepPure bs) :: rest) P Q) :
    MProgOk callees ro tailPost ((forRangeM n stepM ()).bind k)
      (RWRegion.init base bs :: rest) P Q := by
  obtain ⟨heval, hlen'⟩ :=
    evalMProgPure_forRangeM_byteLoop (sepRegionsToMem ro) base rest len stepM stepPure n bs
      hlen hstep
  exact MProgOk.of_evalMProgPure_bind heval (hk hspec hlen')

/-- Typed `VDec.High.ByteSlice` loop functionalization preserving slice length `sl.len`. -/
theorem funcSliceLoop {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β : Type}
    {sl : VDec.High.ByteSlice} {rest : List RWRegion}
    {f : List (BitVec 8) → List (BitVec 8)}
    {Pre Post : List (BitVec 8) → Prop}
    {p : MProg α} {k : α → MProg β} {a : α}
    {bs : List (BitVec 8)} {P : SepProp} {Q : β → List RWRegion → SepProp}
    (hlen : bs.length = sl.len)
    (hflen : ∀ bs0, bs0.length = sl.len → Pre bs0 → (f bs0).length = sl.len)
    (hmatch : ∀ bs0, bs0.length = sl.len → Pre bs0 →
      evalMProgPure (sepRegionsToMem ro) p (RWRegion.init sl.base bs0 :: rest) =
        some (a, RWRegion.init sl.base (f bs0) :: rest))
    (hspec : ∀ bs0, bs0.length = sl.len → Pre bs0 → Post (f bs0))
    (hpre : Pre bs)
    (hk : Post (f bs) → (f bs).length = sl.len →
      MProgOk callees ro tailPost (k a) (RWRegion.init sl.base (f bs) :: rest) P Q) :
    MProgOk callees ro tailPost (p.bind k) (RWRegion.init sl.base bs :: rest) P Q :=
  MProgOk.of_evalMProgPure_bind (hmatch bs hlen hpre)
    (hk (hspec bs hlen hpre) (hflen bs hlen hpre))

/-- End-to-end `Carbon.AbiCallOk` transfer for a call-free void (`retCount = 0`) function whose
    mutable `srcProg` is functionalized by a pure byte-list function `f : List (BitVec 8) →
    List (BitVec 8)` (supporting arbitrary escaped stack `fn.allocas` and `-O2` loop unrolling). -/
theorem funcByteLoop_abi_void_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (baseOf : MachineRegs → BitVec 64)
    (bsIn : MachineRegs → List (BitVec 8))
    (restOf : MachineRegs → List RWRegion)
    (f : MachineRegs → List (BitVec 8) → List (BitVec 8))
    (fuelOf : MachineRegs → Nat)
    (srcProg : MachineRegs → MProg (List Val))
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 0)
    (honly : OnlyArgsRets argCount 0
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf
        (fun rb => RWRegion.init (baseOf rb) (bsIn rb) :: restOf rb)
        (fun rb => RWRegion.init (baseOf rb) (f rb (bsIn rb)) :: restOf rb)))
    (hfunc : ∀ rb : MachineRegs, preP rb →
      evalMProgPure (sepRegionsToMem (roOf rb)) (srcProg rb)
        (RWRegion.init (baseOf rb) (bsIn rb) :: restOf rb) =
        some ([], RWRegion.init (baseOf rb) (f rb (bsIn rb)) :: restOf rb))
    (href : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      MProgPureRefines (sepRegionsToMem (roOf rb))
        (allocasToRWRegions ab fn.allocas 0)
        (srcProg rb)
        (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount)))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateVoidAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf
        (fun rb => RWRegion.init (baseOf rb) (bsIn rb) :: restOf rb)
        (fun rb => RWRegion.init (baseOf rb) (f rb (bsIn rb)) :: restOf rb)) :=
  liftFnAtom_transfer_mprogPure_void_sound atom m hints fn argCount
    preP roOf
    (fun rb => RWRegion.init (baseOf rb) (bsIn rb) :: restOf rb)
    (fun rb => RWRegion.init (baseOf rb) (f rb (bsIn rb)) :: restOf rb)
    fuelOf srcProg hctx hdec hall64 hentryBin hlocs hrets honly hfunc href harg

/-- End-to-end `Carbon.AbiCallOk` transfer for a call-free `x0`-returning (`retCount = 1`) function
    whose mutable `srcProg` is functionalized by a pure byte-list function `f` and return function
    `retFn`. -/
theorem funcByteLoop_abi_sound
    {onExit : ProcessOutcome → Prop} {pl : LinkPlacement} {ctx : SepProp} [SepPersistent ctx]
    (atom : CodeAtom) (m : FnMachCFG) (hints : FnHints) (fn : IRFn)
    (argCount : Nat) {entryBin : FnBlockInHint}
    (preP : MachineRegs → Prop)
    (roOf : MachineRegs → List SepRegion)
    (baseOf : MachineRegs → BitVec 64)
    (bsIn : MachineRegs → List (BitVec 8))
    (restOf : MachineRegs → List RWRegion)
    (retFn : MachineRegs → BitVec 64)
    (f : MachineRegs → List (BitVec 8) → List (BitVec 8))
    (fuelOf : MachineRegs → Nat)
    (srcProg : MachineRegs → MProg (List Val))
    (hctx : ctx ⊢ CodeAtomLoaded atom pl)
    (hdec : checkFnDecompiled atom m hints fn = true)
    (hall64 : hints.allBlockIn64 = true)
    (hentryBin : hints.blockIns[m.entry]? = some entryBin)
    (hlocs : entryBin.ssaLocs = abiEntryLocs argCount)
    (hrets : hints.retRegs = abiRetRegs 1)
    (honly : OnlyArgsRets argCount 1
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf
        (fun rb => RWRegion.init (baseOf rb) (bsIn rb) :: restOf rb)
        retFn
        (fun rb => RWRegion.init (baseOf rb) (f rb (bsIn rb)) :: restOf rb)))
    (hfunc : ∀ rb : MachineRegs, preP rb →
      evalMProgPure (sepRegionsToMem (roOf rb)) (srcProg rb)
        (RWRegion.init (baseOf rb) (bsIn rb) :: restOf rb) =
        some ([.i64 (retFn rb)], RWRegion.init (baseOf rb) (f rb (bsIn rb)) :: restOf rb))
    (href : ∀ (rb : MachineRegs) (ab : AllocaId → BitVec 64), preP rb →
      MProgPureRefines (sepRegionsToMem (roOf rb))
        (allocasToRWRegions ab fn.allocas 0)
        (srcProg rb)
        (evalMonadicFuel fn (symAddrOfSigs pl m.symSigs) ab (fuelOf rb) fn.entry
          (readCallArgVals rb argCount)))
    (harg : argCount ≤ 8 := by decide) :
    AbiCallOk onExit (pl.atomAddr atom.id) ctx
      (stateAbiSpec (hints.layout.frameSize + hints.layout.maxCalleeStack)
        preP roOf
        (fun rb => RWRegion.init (baseOf rb) (bsIn rb) :: restOf rb)
        retFn
        (fun rb => RWRegion.init (baseOf rb) (f rb (bsIn rb)) :: restOf rb)) :=
  liftFnAtom_transfer_mprogPure_sound atom m hints fn argCount
    preP roOf
    (fun rb => RWRegion.init (baseOf rb) (bsIn rb) :: restOf rb)
    retFn
    (fun rb => RWRegion.init (baseOf rb) (f rb (bsIn rb)) :: restOf rb)
    fuelOf srcProg hctx hdec hall64 hentryBin hlocs hrets honly hfunc href harg

/-! ## 5. Hybrid Block Composition (`hybrid_block_transfer`) -/

/-- Three-stage hybrid refinement congruence: independently refine an outer mutable prefix, a
    functionalizable inner block, and an outer mutable suffix. -/
theorem hybrid_block_refines {α β γ : Type} (callees : CalleeEnv) (ro : List SepRegion)
    {preSrc preBin : MProg α}
    {innerSrc innerBin : α → MProg β}
    {postSrc postBin : α → β → MProg γ}
    (hpre : MProgRefines callees ro preSrc preBin)
    (hinner : ∀ a, MProgRefines callees ro (innerSrc a) (innerBin a))
    (hpost : ∀ a b, MProgRefines callees ro (postSrc a b) (postBin a b)) :
    MProgRefines callees ro
      (preSrc.bind (fun a => (innerSrc a).bind (postSrc a)))
      (preBin.bind (fun a => (innerBin a).bind (postBin a))) :=
  MProgRefines.bind hpre (fun a => MProgRefines.bind (hinner a) (hpost a))

/-- Hybrid verification & optimization-transfer rule: embeds a functionalized pure state-passing
    inner block (`innerSrc` realized by pure `fInner`, refined by an optimized `-O2` `innerBin`)
    inside a larger mutable `MProg` with outer calls and struct mutations (`preM`, `postM`). -/
theorem hybrid_block_transfer {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β γ : Type}
    {preM : MProg α}
    {innerSrc innerBin : α → MProg β}
    {fInner : α → List RWRegion → Option (β × List RWRegion)}
    {postM : α → β → MProg γ}
    {rw : List RWRegion} {P : SepProp}
    {Mid : α → List RWRegion → SepProp}
    {PreInner : α → List RWRegion → Prop}
    {PostInner : α → β → List RWRegion → Prop}
    {Q : γ → List RWRegion → SepProp}
    (hpreM : MProgOk callees ro tailPost preM rw P
      (fun a rw1 => rwRegionsOwn rw1 ∗ regionsOwn ro ∗ ⌜PreInner a rw1⌝ ∗ Mid a rw1))
    (hfunc : ∀ a, FunctionalizesState (sepRegionsToMem ro) (fInner a) (innerSrc a))
    (hspec : ∀ a rw1, PreInner a rw1 → ∃ b rw2, fInner a rw1 = some (b, rw2) ∧ PostInner a b rw2)
    (href : ∀ a, MProgRefines callees ro (innerSrc a) (innerBin a))
    (hpostM : ∀ a b rw1 rw2, PostInner a b rw2 →
      MProgOk callees ro tailPost (postM a b) rw2 (Mid a rw1) Q) :
    MProgOk callees ro tailPost
      (preM.bind (fun a => (innerBin a).bind (postM a))) rw P Q := by
  refine MProgOk.bind hpreM ?_
  intro a rw1
  apply MProgOk.pure_left
  intro hPreA
  have hrefBind : MProgRefines callees ro ((innerSrc a).bind (postM a))
      ((innerBin a).bind (postM a)) :=
    MProgRefines.bind (href a) (fun b => MProgRefines.refl callees ro (postM a b))
  apply hrefBind
  exact funcStateStep_spec (hfunc a) hPreA (hspec a)
    (fun b rw2 hPostB => hpostM a b rw1 rw2 hPostB)

/-- Hybrid block transfer specialized to an owned `StructCodec` inner transformer `fStruct` inside
    an outer effectful `MProg` computation. -/
theorem hybrid_struct_block_transfer {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α S β γ : Type}
    {c : StructCodec S} {base : BitVec 64}
    {preM : MProg α}
    {innerSrc innerBin : α → MProg β}
    {fStruct : α → S → S × β}
    {postM : α → β → MProg γ}
    {rw : List RWRegion} {P : SepProp}
    {Mid : α → S → List RWRegion → SepProp}
    {PreS : α → S → Prop} {PostS : α → S × β → Prop}
    {Q : γ → List RWRegion → SepProp}
    (hpreM : MProgOk callees ro tailPost preM rw P
      (fun a rw1 => rwRegionsOwn rw1 ∗ regionsOwn ro ∗
        ∃ₛ s, ∃ₛ rest, ⌜rw1 = (base, c.encode s) :: rest ∧ PreS a s⌝ ∗ Mid a s rest))
    (hfunc : ∀ a, FunctionalizesStruct (sepRegionsToMem ro) c base (PreS a) (fStruct a)
      (innerSrc a))
    (hspec : ∀ a s, PreS a s → PostS a (fStruct a s))
    (href : ∀ a, MProgRefines callees ro (innerSrc a) (innerBin a))
    (hpostM : ∀ a s rest, PostS a (fStruct a s) →
      MProgOk callees ro tailPost (postM a (fStruct a s).2)
        ((base, c.encode (fStruct a s).1) :: rest) (Mid a s rest) Q) :
    MProgOk callees ro tailPost
      (preM.bind (fun a => (innerBin a).bind (postM a))) rw P Q := by
  refine MProgOk.bind hpreM ?_
  intro a rw1
  apply MProgOk.exists_left; intro s
  apply MProgOk.exists_left; intro rest
  apply MProgOk.pure_left; intro ⟨hrw1, hPreA⟩
  subst hrw1
  have hrefBind : MProgRefines callees ro ((innerSrc a).bind (postM a))
      ((innerBin a).bind (postM a)) :=
    MProgRefines.bind (href a) (fun b => MProgRefines.refl callees ro (postM a b))
  apply hrefBind
  exact funcStructUpdate (hfunc a) (hspec a) hPreA (hpostM a s rest)

/-- Hybrid block transfer specialized to a `ByteSlice` inner loop (e.g., an unrolled/SIMD inner
    loop `innerBin` refining scalar `innerSrc` functionalized by pure `fBytes`) inside an outer
    effectful `MProg` computation. -/
theorem hybrid_slice_block_transfer {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {α β γ : Type}
    {sl : VDec.High.ByteSlice}
    {preM : MProg α}
    {innerSrc innerBin : α → MProg β}
    {retOf : α → β}
    {fBytes : α → List (BitVec 8) → List (BitVec 8)}
    {postM : α → β → MProg γ}
    {rw : List RWRegion} {P : SepProp}
    {Mid : α → List (BitVec 8) → List RWRegion → SepProp}
    {PreB PostB : α → List (BitVec 8) → Prop}
    {Q : γ → List RWRegion → SepProp}
    (hpreM : MProgOk callees ro tailPost preM rw P
      (fun a rw1 => rwRegionsOwn rw1 ∗ regionsOwn ro ∗
        ∃ₛ bs, ∃ₛ rest,
          ⌜rw1 = RWRegion.init sl.base bs :: rest ∧ bs.length = sl.len ∧ PreB a bs⌝ ∗
            Mid a bs rest))
    (hflen : ∀ a bs, bs.length = sl.len → PreB a bs → (fBytes a bs).length = sl.len)
    (hmatch : ∀ a bs rest, bs.length = sl.len → PreB a bs →
      evalMProgPure (sepRegionsToMem ro) (innerSrc a) (RWRegion.init sl.base bs :: rest) =
        some (retOf a, RWRegion.init sl.base (fBytes a bs) :: rest))
    (hspec : ∀ a bs, bs.length = sl.len → PreB a bs → PostB a (fBytes a bs))
    (href : ∀ a, MProgRefines callees ro (innerSrc a) (innerBin a))
    (hpostM : ∀ a bs rest, PostB a (fBytes a bs) → (fBytes a bs).length = sl.len →
      MProgOk callees ro tailPost (postM a (retOf a))
        (RWRegion.init sl.base (fBytes a bs) :: rest) (Mid a bs rest) Q) :
    MProgOk callees ro tailPost
      (preM.bind (fun a => (innerBin a).bind (postM a))) rw P Q := by
  refine MProgOk.bind hpreM ?_
  intro a rw1
  apply MProgOk.exists_left; intro bs
  apply MProgOk.exists_left; intro rest
  apply MProgOk.pure_left; intro ⟨hrw1, hlen, hPreA⟩
  subst hrw1
  have hrefBind : MProgRefines callees ro ((innerSrc a).bind (postM a))
      ((innerBin a).bind (postM a)) :=
    MProgRefines.bind (href a) (fun b => MProgRefines.refl callees ro (postM a b))
  apply hrefBind
  exact funcSliceLoop hlen (hflen a) (fun bs0 hl hp => hmatch a bs0 rest hl hp)
    (hspec a) hPreA (hpostM a bs rest)

end VDec.Transfer
