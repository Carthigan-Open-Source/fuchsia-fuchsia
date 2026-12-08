/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.MonadicSound
import ProofLib.Sep.Tactics

/-!
# Call-Return-Typed `MProg` Refinement & Smart Call Constructors (`VDec.Extract.MonadicRefines`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Purpose**: Provides typed direct-call smart constructors (`doCall0`, `doCall1`, `doCall2`),
  the well-typed call-return predicate `WellTypedRetVals`, the structural refinement relation
  `MProgTypedRefines` (which drops dead ill-typed `match rv | _ => ...` fallback arms emitted by
  monadic decompilation), its soundness bridge `MProgOk.of_typedRefines`, and typed frame-only
  continuation rules (`MProgOk.doCall0_frame_bind`, `MProgOk.doCall1_frame_bind`).
-/

public section

set_option autoImplicit false

namespace VDec.Extract

open Arm64 Carbon VDec.IR

/-! ## Typed Direct-Call Smart Constructors -/

/-- Well-typed 0-return direct call smart constructor. -/
@[expose] def doCall0 (sym : SymId) (args : List Val) : MProg Unit :=
  .call sym args 0 (fun _ => .ret ())

/-- Well-typed 1-return (`i64`) direct call smart constructor. -/
@[expose] def doCall1 (sym : SymId) (args : List Val) : MProg (BitVec 64) :=
  .call sym args 1 (fun
    | [.i64 r0] => .ret r0
    | _ => .fail)

/-- Well-typed 2-return (`i64 × i64`) direct call smart constructor. -/
@[expose] def doCall2 (sym : SymId) (args : List Val) : MProg (BitVec 64 × BitVec 64) :=
  .call sym args 2 (fun
    | [.i64 r0, .i64 r1] => .ret (r0, r1)
    | _ => .fail)

/-! ## Call-Return-Typed Refinement (`MProgTypedRefines`) -/

/-- Well-typed call-return list predicate enforced by `MProgOk.call` and `MProgOk.callIndirect`. -/
@[expose] def WellTypedRetVals (rc : Nat) (rv : List Val) : Prop :=
  rv.length = rc ∧ ∀ v ∈ rv, ∃ x : BitVec 64, v = .i64 x

/-- Structural refinement between `MProg` trees up to `.fail` on the left and agreement on
    well-typed call-return lists (`WellTypedRetVals rc rv`).
    Allows replacing emitted `match rv with | [.i64 x] => ... | _ => evalMonadicOps ...`
    blocks with clean fuel-free `whileStepM` loops and typed intrinsics. -/
inductive MProgTypedRefines {α : Type} : MProg α → MProg α → Prop where
  | refl (p : MProg α) : MProgTypedRefines p p
  | fail_left (q : MProg α) : MProgTypedRefines .fail q
  | trans {p q r : MProg α} :
      MProgTypedRefines p q → MProgTypedRefines q r → MProgTypedRefines p r
  | undef64 {k1 k2 : BitVec 64 → MProg α} :
      (∀ v, MProgTypedRefines (k1 v) (k2 v)) →
      MProgTypedRefines (.undef64 k1) (.undef64 k2)
  | readMem {addr : BitVec 64} {w : MemWidth} {k1 k2 : List (BitVec 8) → MProg α} :
      (∀ bs, MProgTypedRefines (k1 bs) (k2 bs)) →
      MProgTypedRefines (.readMem addr w k1) (.readMem addr w k2)
  | readMem16 {addr : BitVec 64} {k1 k2 : List (BitVec 8) → MProg α} :
      (∀ bs, MProgTypedRefines (k1 bs) (k2 bs)) →
      MProgTypedRefines (.readMem16 addr k1) (.readMem16 addr k2)
  | readMem32 {addr : BitVec 64} {k1 k2 : List (BitVec 8) → MProg α} :
      (∀ bs, MProgTypedRefines (k1 bs) (k2 bs)) →
      MProgTypedRefines (.readMem32 addr k1) (.readMem32 addr k2)
  | readMemN {addr : BitVec 64} {len : Nat} {k1 k2 : List (BitVec 8) → MProg α} :
      (∀ bs, MProgTypedRefines (k1 bs) (k2 bs)) →
      MProgTypedRefines (.readMemN addr len k1) (.readMemN addr len k2)
  | writeMem {addr : BitVec 64} {patch : List (BitVec 8)} {k1 k2 : MProg α} :
      MProgTypedRefines k1 k2 →
      MProgTypedRefines (.writeMem addr patch k1) (.writeMem addr patch k2)
  | readAtomic {addr : BitVec 64} {w : MemWidth} {k1 k2 : List (BitVec 8) → MProg α} :
      (∀ bs, MProgTypedRefines (k1 bs) (k2 bs)) →
      MProgTypedRefines (.readAtomic addr w k1) (.readAtomic addr w k2)
  | writeAtomic {addr : BitVec 64} {w : MemWidth} {patch : List (BitVec 8)} {k1 k2 : MProg α} :
      MProgTypedRefines k1 k2 →
      MProgTypedRefines (.writeAtomic addr w patch k1) (.writeAtomic addr w patch k2)
  | atomicRmwOp {op : AtomicRmwOp} {w : MemWidth} {addr val : BitVec 64}
      {k1 k2 : List (BitVec 8) → MProg α} :
      (∀ bs, MProgTypedRefines (k1 bs) (k2 bs)) →
      MProgTypedRefines (.atomicRmwOp op w addr val k1) (.atomicRmwOp op w addr val k2)
  | casOp {w : MemWidth} {addr cmp newVal : BitVec 64}
      {k1 k2 : List (BitVec 8) → MProg α} :
      (∀ bs, MProgTypedRefines (k1 bs) (k2 bs)) →
      MProgTypedRefines (.casOp w addr cmp newVal k1) (.casOp w addr cmp newVal k2)
  | stxrOp {w : MemWidth} {addr : BitVec 64} {patch : List (BitVec 8)}
      {k1 k2 : BitVec 32 → MProg α} :
      (∀ st, MProgTypedRefines (k1 st) (k2 st)) →
      MProgTypedRefines (.stxrOp w addr patch k1) (.stxrOp w addr patch k2)
  | call {sym : SymId} {args : List Val} {rc : Nat} {k1 k2 : List Val → MProg α} :
      (∀ rv, WellTypedRetVals rc rv → MProgTypedRefines (k1 rv) (k2 rv)) →
      MProgTypedRefines (.call sym args rc k1) (.call sym args rc k2)
  | callIndirect {target : BitVec 64} {args : List Val} {rc : Nat} {k1 k2 : List Val → MProg α} :
      (∀ rv, WellTypedRetVals rc rv → MProgTypedRefines (k1 rv) (k2 rv)) →
      MProgTypedRefines (.callIndirect target args rc k1) (.callIndirect target args rc k2)

theorem MProgTypedRefines.bind_congr {α β : Type} {p1 p2 : MProg α}
    {f1 f2 : α → MProg β}
    (hp : MProgTypedRefines p1 p2)
    (hf : ∀ a, MProgTypedRefines (f1 a) (f2 a)) :
    MProgTypedRefines (p1.bind f1) (p2.bind f2) := by
  induction hp generalizing f1 f2 with
  | refl p =>
      induction p with
      | ret a => exact hf a
      | fail => exact .refl .fail
      | undef64 k ih => exact .undef64 fun v => ih v
      | readMem a w k ih => exact .readMem fun bs => ih bs
      | readMem16 a k ih => exact .readMem16 fun bs => ih bs
      | readMem32 a k ih => exact .readMem32 fun bs => ih bs
      | readMemN a len k ih => exact .readMemN fun bs => ih bs
      | writeMem a patch k ih => exact .writeMem ih
      | readAtomic a w k ih => exact .readAtomic fun bs => ih bs
      | writeAtomic a w patch k ih => exact .writeAtomic ih
      | atomicRmwOp op w a v k ih => exact .atomicRmwOp fun bs => ih bs
      | casOp w a c nv k ih => exact .casOp fun bs => ih bs
      | stxrOp w a patch k ih => exact .stxrOp fun st => ih st
      | call sym args rc k ih => exact .call fun rv _ => ih rv
      | callIndirect tgt args rc k ih => exact .callIndirect fun rv _ => ih rv
      | tailCall sym args => exact .refl _
      | tailCallIndirect tgt args => exact .refl _
      | callNoRet sym args => exact .refl _
  | fail_left q => exact .fail_left _
  | trans _ _ ih1 ih2 =>
      exact .trans (ih1 fun _ => .refl _) (ih2 hf)
  | undef64 _ ih => exact .undef64 fun v => ih v hf
  | readMem _ ih => exact .readMem fun bs => ih bs hf
  | readMem16 _ ih => exact .readMem16 fun bs => ih bs hf
  | readMem32 _ ih => exact .readMem32 fun bs => ih bs hf
  | readMemN _ ih => exact .readMemN fun bs => ih bs hf
  | writeMem _ ih => exact .writeMem (ih hf)
  | readAtomic _ ih => exact .readAtomic fun bs => ih bs hf
  | writeAtomic _ ih => exact .writeAtomic (ih hf)
  | atomicRmwOp _ ih => exact .atomicRmwOp fun bs => ih bs hf
  | casOp _ ih => exact .casOp fun bs => ih bs hf
  | stxrOp _ ih => exact .stxrOp fun st => ih st hf
  | call _ ih => exact .call fun rv hrv => ih rv hrv hf
  | callIndirect _ ih => exact .callIndirect fun rv hrv => ih rv hrv hf

theorem MProgTypedRefines.of_eq {α : Type} {p q : MProg α} (h : p = q) :
    MProgTypedRefines p q :=
  h ▸ .refl p

theorem MProgTypedRefines.ite_congr {α : Type} {c : Prop} [Decidable c]
    {t1 t2 e1 e2 : MProg α}
    (ht : c → MProgTypedRefines t1 t2)
    (he : ¬ c → MProgTypedRefines e1 e2) :
    MProgTypedRefines (if c then t1 else e1) (if c then t2 else e2) := by
  by_cases hc : c
  · simpa only [hc, ↓reduceIte] using ht hc
  · simpa only [hc, ↓reduceIte] using he hc

theorem MProgTypedRefines.ite_bool_congr {α : Type} {c : Bool}
    {t1 t2 e1 e2 : MProg α}
    (ht : c = true → MProgTypedRefines t1 t2)
    (he : c = false → MProgTypedRefines e1 e2) :
    MProgTypedRefines (if c then t1 else e1) (if c then t2 else e2) := by
  cases hc : c
  · simpa only [Bool.false_eq_true, ↓reduceIte] using he hc
  · simpa only [↓reduceIte] using ht hc

/-- Bridge `(doCall0 sym args).bind k1` to any 0-return `.call sym args 0 k2`, dropping any
    unreachable non-empty `rv` fallback arm in `k2`. -/
theorem MProgTypedRefines.call_doCall0 {α : Type} {sym : SymId} {args : List Val}
    {k1 : Unit → MProg α} {k2 : List Val → MProg α}
    (hk : MProgTypedRefines (k1 ()) (k2 [])) :
    MProgTypedRefines ((doCall0 sym args).bind k1) (.call sym args 0 k2) := by
  simp only [doCall0, MProg.call_bind, MProg.ret_bind]
  refine .call fun rv ⟨hlen, _⟩ => ?_
  cases rv with
  | nil => exact hk
  | cons _ _ => simp at hlen

/-- Bridge `(doCall1 sym args).bind k1` to any 1-return `.call sym args 1 k2`, dropping any
    unreachable ill-typed `rv` fallback arm in `k2`. -/
theorem MProgTypedRefines.call_doCall1 {α : Type} {sym : SymId} {args : List Val}
    {k1 : BitVec 64 → MProg α} {k2 : List Val → MProg α}
    (hk : ∀ r0 : BitVec 64, MProgTypedRefines (k1 r0) (k2 [.i64 r0])) :
    MProgTypedRefines ((doCall1 sym args).bind k1) (.call sym args 1 k2) := by
  simp only [doCall1, MProg.call_bind]
  refine .call fun rv ⟨hlen, hall⟩ => ?_
  rcases rv with _ | ⟨v0, rest⟩
  · simp at hlen
  · rcases rest with _ | ⟨_, _⟩
    · rcases hall v0 (by simp) with ⟨r0, rfl⟩
      simpa using hk r0
    · simp at hlen

/-- Bridge `(doCall2 sym args).bind k1` to any 2-return `.call sym args 2 k2`, dropping any
    unreachable ill-typed `rv` fallback arm in `k2`. -/
theorem MProgTypedRefines.call_doCall2 {α : Type} {sym : SymId} {args : List Val}
    {k1 : BitVec 64 × BitVec 64 → MProg α} {k2 : List Val → MProg α}
    (hk : ∀ r0 r1 : BitVec 64, MProgTypedRefines (k1 (r0, r1)) (k2 [.i64 r0, .i64 r1])) :
    MProgTypedRefines ((doCall2 sym args).bind k1) (.call sym args 2 k2) := by
  simp only [doCall2, MProg.call_bind]
  refine .call fun rv ⟨hlen, hall⟩ => ?_
  rcases rv with _ | ⟨v0, rest⟩
  · simp at hlen
  · rcases rest with _ | ⟨v1, rest2⟩
    · simp at hlen
    · rcases rest2 with _ | ⟨_, _⟩
      · rcases hall v0 (by simp) with ⟨r0, rfl⟩
        rcases hall v1 (by simp) with ⟨r1, rfl⟩
        simpa using hk r0 r1
      · simp at hlen

/-- Eliminate the unreachable non-empty `rv` fallback arm on a 0-return direct call. -/
theorem MProgTypedRefines.call0_match {α : Type} {sym : SymId} {args : List Val}
    {k1 : Unit → MProg α} {k2 : MProg α} {dead : List Val → MProg α}
    (hk : MProgTypedRefines (k1 ()) k2) :
    MProgTypedRefines ((doCall0 sym args).bind k1)
      (.call sym args 0 (fun rv => match rv with | [] => k2 | _ => dead rv)) := by
  simp only [doCall0, MProg.call_bind, MProg.ret_bind]
  refine .call fun rv ⟨hlen, _⟩ => ?_
  cases rv with
  | nil => exact hk
  | cons _ _ => simp at hlen

/-- Eliminate the unreachable ill-typed `rv` fallback arm on a 1-return (`i64`) direct call. -/
theorem MProgTypedRefines.call1_match {α : Type} {sym : SymId} {args : List Val}
    {k1 k2 : BitVec 64 → MProg α} {dead : List Val → MProg α}
    (hk : ∀ r0, MProgTypedRefines (k1 r0) (k2 r0)) :
    MProgTypedRefines ((doCall1 sym args).bind k1)
      (.call sym args 1 (fun rv => match rv with | [.i64 r0] => k2 r0 | _ => dead rv)) := by
  simp only [doCall1, MProg.call_bind]
  refine .call fun rv ⟨hlen, hall⟩ => ?_
  rcases rv with _ | ⟨v0, rest⟩
  · simp at hlen
  · rcases rest with _ | ⟨_, _⟩
    · rcases hall v0 (by simp) with ⟨r0, rfl⟩
      simpa using hk r0
    · simp at hlen

/-- Eliminate the unreachable ill-typed `rv` fallback arm on a 2-return (`i64 × i64`) direct call. -/
theorem MProgTypedRefines.call2_match {α : Type} {sym : SymId} {args : List Val}
    {k1 : BitVec 64 × BitVec 64 → MProg α} {k2 : BitVec 64 → BitVec 64 → MProg α}
    {dead : List Val → MProg α}
    (hk : ∀ r0 r1, MProgTypedRefines (k1 (r0, r1)) (k2 r0 r1)) :
    MProgTypedRefines ((doCall2 sym args).bind k1)
      (.call sym args 2 (fun rv => match rv with | [.i64 r0, .i64 r1] => k2 r0 r1 | _ => dead rv)) := by
  simp only [doCall2, MProg.call_bind]
  refine .call fun rv ⟨hlen, hall⟩ => ?_
  rcases rv with _ | ⟨v0, rest⟩
  · simp at hlen
  · rcases rest with _ | ⟨v1, rest2⟩
    · simp at hlen
    · rcases rest2 with _ | ⟨_, _⟩
      · rcases hall v0 (by simp) with ⟨r0, rfl⟩
        rcases hall v1 (by simp) with ⟨r1, rfl⟩
        simpa using hk r0 r1
      · simp at hlen

/-! ## Soundness into `MProgOk` & Typed Frame-Only Call Rules -/

private theorem mprogOk_fail_elim {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type} {q : MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (hok : MProgOk callees ro tailPost (.fail : MProg α) rw P Q tailReclaim) :
    MProgOk callees ro tailPost q rw P Q tailReclaim := by
  generalize hp : (.fail : MProg α) = p at hok
  induction hok with
  | bupd h _ ih => exact .bupd h (ih hp)
  | pure_left _ ih => exact .pure_left fun hφ => ih hφ hp
  | exists_left _ ih => exact .exists_left fun x => ih x hp
  | materialize_uninit addr len _ ih => exact .materialize_uninit addr len fun bs hbs => ih bs hbs hp
  | _ => cases hp

/-- Once-and-for-all soundness of `MProgTypedRefines` into `MProgOk`. -/
theorem MProgOk.of_typedRefines {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type} {p q : MProg α}
    {rw : List RWRegion} {P : SepProp} {Q : α → List RWRegion → SepProp}
    (href : MProgTypedRefines p q)
    (hok : MProgOk callees ro tailPost p rw P Q tailReclaim) :
    MProgOk callees ro tailPost q rw P Q tailReclaim := by
  induction href generalizing rw P Q with
  | refl _ => exact hok
  | fail_left _ => exact mprogOk_fail_elim hok
  | trans _ _ ih1 ih2 => exact ih2 (ih1 hok)
  | undef64 _ ih =>
      generalize hp : MProg.undef64 _ = p0 at hok
      induction hok with
      | undef64 hk _ => cases hp; exact .undef64 fun v => ih v (hk v)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readMem _ ih =>
      generalize hp : MProg.readMem _ _ _ = p0 at hok
      induction hok with
      | readMem hr hk _ => cases hp; exact .readMem hr (ih _ hk)
      | readMemPtsTo hlen hpre hk _ => cases hp; exact .readMemPtsTo hlen hpre (ih _ hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readMem16 _ ih =>
      generalize hp : MProg.readMem16 _ _ = p0 at hok
      induction hok with
      | readMem16 hr hk _ => cases hp; exact .readMem16 hr (ih _ hk)
      | readMem16PtsTo hlen hpre hk _ => cases hp; exact .readMem16PtsTo hlen hpre (ih _ hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readMem32 _ ih =>
      generalize hp : MProg.readMem32 _ _ = p0 at hok
      induction hok with
      | readMem32 hr hk _ => cases hp; exact .readMem32 hr (ih _ hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readMemN _ ih =>
      generalize hp : MProg.readMemN _ _ _ = p0 at hok
      induction hok with
      | readMemN hr hk _ => cases hp; exact .readMemN hr (ih _ hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | writeMem _ ih =>
      generalize hp : MProg.writeMem _ _ _ = p0 at hok
      induction hok with
      | writeMem hw hk _ => cases hp; exact .writeMem hw (ih hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | readAtomic _ ih =>
      generalize hp : MProg.readAtomic _ _ _ = p0 at hok
      induction hok with
      | readAtomic ha hr hk _ => cases hp; exact .readAtomic ha hr (ih _ hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | writeAtomic _ ih =>
      generalize hp : MProg.writeAtomic _ _ _ _ = p0 at hok
      induction hok with
      | writeAtomic ha hl hw hk _ => cases hp; exact .writeAtomic ha hl hw (ih hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | atomicRmwOp _ ih =>
      generalize hp : MProg.atomicRmwOp _ _ _ _ _ = p0 at hok
      induction hok with
      | atomicRmwOp ha hr hw hk _ => cases hp; exact .atomicRmwOp ha hr hw (ih _ hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | casOp _ ih =>
      generalize hp : MProg.casOp _ _ _ _ _ = p0 at hok
      induction hok with
      | casOp ha hr hw hk _ => cases hp; exact .casOp ha hr hw (ih _ hk)
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | stxrOp _ ih =>
      generalize hp : MProg.stxrOp _ _ _ _ = p0 at hok
      induction hok with
      | stxrOp ha hl hr hw hfuel h0 h1 _ _ =>
          cases hp
          exact .stxrOp ha hl hr hw hfuel (ih 0#32 h0) (fun hpos => ih 1#32 (h1 hpos))
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | call _ ih =>
      generalize hp : MProg.call _ _ _ _ = p0 at hok
      induction hok with
      | call hc hpre hpost hk _ =>
          cases hp
          exact .call hc hpre hpost (fun rv hlen hall => ih rv ⟨hlen, hall⟩ (hk rv hlen hall))
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp
  | callIndirect _ ih =>
      generalize hp : MProg.callIndirect _ _ _ _ = p0 at hok
      induction hok with
      | callIndirect hc hpre hpost hk _ =>
          cases hp
          exact .callIndirect hc hpre hpost
            (fun rv hlen hall => ih rv ⟨hlen, hall⟩ (hk rv hlen hall))
      | bupd h _ ihb => exact .bupd h (ihb hp)
      | pure_left _ ihp => exact .pure_left fun hφ => ihp hφ hp
      | exists_left _ ihe => exact .exists_left fun x => ihe x hp
      | materialize_uninit addr len _ ihm =>
          exact .materialize_uninit addr len fun bs hbs => ihm bs hbs hp
      | _ => cases hp

/-- Typed 0-return frame-only call rule for `doCall0`: eliminates `List Val` unpacking and
    preserves `(ro, rw)` unchanged. -/
theorem MProgOk.doCall0_frame_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {sym : SymId} {args : List Val} {k : Unit → MProg α}
    {rw : List RWRegion} {PSub PKeep POut : SepProp} {Q : α → List RWRegion → SepProp}
    {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : PSub ⊢ |==> spec.pre args)
    (hpost : spec.post args [] ⊢ |==> POut)
    (hk : MProgOk callees ro tailPost (k ()) rw (POut ∗ PKeep) Q tailReclaim) :
    MProgOk callees ro tailPost ((doCall0 sym args).bind k) rw (PSub ∗ PKeep) Q tailReclaim := by
  simp only [doCall0, MProg.call_bind, MProg.ret_bind]
  refine MProgOk.call hcall (R := rwRegionsOwn rw ∗ regionsOwn ro ∗ PKeep)
    (rwOf := fun _ => rw) (pOf := fun _ => POut ∗ PKeep) ?_ ?_ (fun _ _ _ => hk)
  · refine Entails.trans (by sep_perm : rwRegionsOwn rw ∗ regionsOwn ro ∗ (PSub ∗ PKeep) ⊢
        PSub ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ PKeep)) ?_
    exact Entails.trans (sepConj_mono_left _ hpre) (bupd_frame_r _ _)
  · intro rv hlen _
    cases rv with
    | nil =>
        exact Entails.trans (sepConj_mono_left _ hpost)
          (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
    | cons _ _ => simp at hlen

/-- Typed 1-return (`BitVec 64`) frame-only call rule for `doCall1`: passes the typed
    `r0 : BitVec 64` directly to both `hpost` and `hk` without `List Val` unpacking. -/
theorem MProgOk.doCall1_frame_bind {callees : CalleeEnv} {ro : List SepRegion}
    {tailPost : List Val → SepProp} {tailReclaim : Option SepProp} {α : Type}
    {sym : SymId} {args : List Val} {k : BitVec 64 → MProg α}
    {rw : List RWRegion} {PSub PKeep : SepProp} {POut : BitVec 64 → SepProp}
    {Q : α → List RWRegion → SepProp} {spec : IRCallSpec}
    (hcall : callees.hasCall sym spec)
    (hpre : PSub ⊢ |==> spec.pre args)
    (hpost : ∀ r0 : BitVec 64, spec.post args [.i64 r0] ⊢ |==> POut r0)
    (hk : ∀ r0 : BitVec 64, MProgOk callees ro tailPost (k r0) rw (POut r0 ∗ PKeep) Q tailReclaim) :
    MProgOk callees ro tailPost ((doCall1 sym args).bind k) rw (PSub ∗ PKeep) Q tailReclaim := by
  simp only [doCall1, MProg.call_bind]
  refine MProgOk.call hcall (R := rwRegionsOwn rw ∗ regionsOwn ro ∗ PKeep)
    (rwOf := fun _ => rw)
    (pOf := fun rv => (match rv with | [.i64 r0] => POut r0 | _ => ⌜False⌝) ∗ PKeep) ?_ ?_ ?_
  · refine Entails.trans (by sep_perm : rwRegionsOwn rw ∗ regionsOwn ro ∗ (PSub ∗ PKeep) ⊢
        PSub ∗ (rwRegionsOwn rw ∗ regionsOwn ro ∗ PKeep)) ?_
    exact Entails.trans (sepConj_mono_left _ hpre) (bupd_frame_r _ _)
  · intro rv hlen hall
    rcases rv with _ | ⟨v0, _ | _⟩ <;> simp at hlen
    rcases hall v0 (by simp) with ⟨r0, rfl⟩
    dsimp only
    exact Entails.trans (sepConj_mono_left _ (hpost r0))
      (Entails.trans (bupd_frame_r _ _) (bupd_mono (by sep_perm)))
  · intro rv hlen hall
    rcases rv with _ | ⟨v0, _ | _⟩ <;> simp at hlen
    rcases hall v0 (by simp) with ⟨r0, rfl⟩
    simp only [MProg.ret_bind]
    exact hk r0

end VDec.Extract
