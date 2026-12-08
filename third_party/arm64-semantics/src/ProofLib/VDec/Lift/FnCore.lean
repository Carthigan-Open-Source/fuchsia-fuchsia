/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Lift.FnLift
public import ProofLib.VDec.Lift.LeafCore

/-!
# Function-Level Core Invariants, Frame Partition Separation, & Symbolic Runs (`VDec.Lift.FnCore`)

- **Layer / Role**: Untrusted verification infrastructure (`Role::Proof`, `0` TCB edits).
- **Contents**:
  - `allocaBaseOf`: maps `AllocaId` to its concrete frame address `(sp0 - frameSize) + off`.
  - `framePrivateOwn`, `framePartition_split`, `framePartition_remerge`: proves once and for all
    that a valid `FrameLayout` partitions `ptsToUninit (sp0 - frameSize) frameSize` into
    IR-visible `allocasUninit` and private `framePrivateOwn` (slots + pads), and remerges them
    via `|==>` at `RET`.
  - `FnStateRel`: connects `FnLiftState`, `env : List Val`, `rb : MachineRegs`, and `rb0`.
  - `FnPureRun`: composable execution relation for pure lifting helpers (including `.entrySp`
    materialization via `PureOp.allocaAddr` and `clobberForCall`).
  - `CalleeAbiEnv`: bridges `CalleeEnv.hasCall` to `Carbon.AbiCallOk` (`step_atom_call26_frameX30`).
-/

public section

set_option autoImplicit false

namespace VDec.Lift

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR

/-! ## 1. Callee-Saved Register Helpers -/

/-- Read the entry value of callee-saved register `c` from `rb0`. -/
@[expose] def CalleeReg.read (rb0 : MachineRegs) : CalleeReg → BitVec 64
  | .x18 => rb0.x18
  | .x19 => rb0.x19 | .x20 => rb0.x20 | .x21 => rb0.x21 | .x22 => rb0.x22
  | .x23 => rb0.x23 | .x24 => rb0.x24 | .x25 => rb0.x25 | .x26 => rb0.x26
  | .x27 => rb0.x27 | .x28 => rb0.x28 | .x29 => rb0.x29 | .x30 => rb0.x30

theorem CalleeReg.read_eq_readReg64 (rb : MachineRegs) (c : CalleeReg) :
    c.read rb = rb.readReg64 (.gpr c.toIdx) := by
  cases c <;> rfl

/-- Read the entry low-64-bit value of callee-saved SIMD register `c` from `rb0`. -/
@[expose] def SimdCalleeReg.read (rb0 : MachineRegs) : SimdCalleeReg → BitVec 64
  | .d8  => rb0.simd.v8.truncate 64
  | .d9  => rb0.simd.v9.truncate 64
  | .d10 => rb0.simd.v10.truncate 64
  | .d11 => rb0.simd.v11.truncate 64
  | .d12 => rb0.simd.v12.truncate 64
  | .d13 => rb0.simd.v13.truncate 64
  | .d14 => rb0.simd.v14.truncate 64
  | .d15 => rb0.simd.v15.truncate 64

theorem SimdCalleeReg.read_eq_readVReg128 (rb : MachineRegs) (c : SimdCalleeReg) :
    c.read rb = (rb.readVReg128 c.toIdx).truncate 64 := by
  cases c <;> rfl

theorem SimdCalleeReg.ofVReg?_toIdx (c : SimdCalleeReg) :
    SimdCalleeReg.ofVReg? c.toIdx = some c := by
  cases c <;> rfl

theorem SimdCalleeReg.ofVReg?_eq_some {v : VReg} {c : SimdCalleeReg}
    (h : SimdCalleeReg.ofVReg? v = some c) : v = c.toIdx := by
  cases v using fin32_elim <;> simp [SimdCalleeReg.ofVReg?] at h <;> subst h <;> rfl

/-- SIMD callee-saved register preservation (`d8`–`d15` low 64 bits). -/
structure SimdCalleePreserved (rb0 rb : MachineRegs) : Prop where
  d8  : rb.simd.v8.truncate 64  = rb0.simd.v8.truncate 64
  d9  : rb.simd.v9.truncate 64  = rb0.simd.v9.truncate 64
  d10 : rb.simd.v10.truncate 64 = rb0.simd.v10.truncate 64
  d11 : rb.simd.v11.truncate 64 = rb0.simd.v11.truncate 64
  d12 : rb.simd.v12.truncate 64 = rb0.simd.v12.truncate 64
  d13 : rb.simd.v13.truncate 64 = rb0.simd.v13.truncate 64
  d14 : rb.simd.v14.truncate 64 = rb0.simd.v14.truncate 64
  d15 : rb.simd.v15.truncate 64 = rb0.simd.v15.truncate 64

theorem SimdCalleePreserved.refl (rb : MachineRegs) : SimdCalleePreserved rb rb :=
  ⟨rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

theorem SimdCalleePreserved.trans {r1 r2 r3 : MachineRegs}
    (h1 : SimdCalleePreserved r1 r2) (h2 : SimdCalleePreserved r2 r3) :
    SimdCalleePreserved r1 r3 :=
  ⟨h2.d8.trans h1.d8, h2.d9.trans h1.d9, h2.d10.trans h1.d10, h2.d11.trans h1.d11,
   h2.d12.trans h1.d12, h2.d13.trans h1.d13, h2.d14.trans h1.d14, h2.d15.trans h1.d15⟩

theorem SimdCalleePreserved.ofCalleeSaved {r1 r2 : MachineRegs}
    (h : CalleeSavedPreserved r1 r2) : SimdCalleePreserved r1 r2 :=
  ⟨h.d8_eq, h.d9_eq, h.d10_eq, h.d11_eq, h.d12_eq, h.d13_eq, h.d14_eq, h.d15_eq⟩

/-- Masked SIMD callee-saved preservation (`d8`–`d15` low 64 bits): bit `k` set means `d(8+k)` equals entry. -/
@[expose] def SimdCalleePreservedMask (mask : BitVec 8) (rb0 rb : MachineRegs) : Prop :=
  ∀ c : SimdCalleeReg, mask.getLsbD c.bitIdx = true → c.read rb = c.read rb0

theorem SimdCalleePreservedMask.refl (mask : BitVec 8) (rb : MachineRegs) :
    SimdCalleePreservedMask mask rb rb :=
  fun _ _ => rfl

theorem SimdCalleePreservedMask.of_simd_eq {mask : BitVec 8} {rb0 rb rb' : MachineRegs}
    (h : SimdCalleePreservedMask mask rb0 rb) (hsimd : rb'.simd = rb.simd) :
    SimdCalleePreservedMask mask rb0 rb' := by
  intro c hc
  have hr : c.read rb' = c.read rb := by cases c <;> simp [SimdCalleeReg.read, hsimd]
  exact hr.trans (h c hc)

theorem SimdCalleePreservedMask.trans_preserved {mask : BitVec 8} {r1 r2 r3 : MachineRegs}
    (h1 : SimdCalleePreservedMask mask r1 r2) (h2 : SimdCalleePreserved r2 r3) :
    SimdCalleePreservedMask mask r1 r3 := by
  intro c hc
  have heq : c.read r3 = c.read r2 := by
    cases c
    · exact h2.d8
    · exact h2.d9
    · exact h2.d10
    · exact h2.d11
    · exact h2.d12
    · exact h2.d13
    · exact h2.d14
    · exact h2.d15
  exact heq.trans (h1 c hc)

theorem SimdCalleePreservedMask.toFull {rb0 rb : MachineRegs}
    (h : SimdCalleePreservedMask 0xff#8 rb0 rb) : SimdCalleePreserved rb0 rb :=
  ⟨h .d8 (by decide), h .d9 (by decide), h .d10 (by decide), h .d11 (by decide),
   h .d12 (by decide), h .d13 (by decide), h .d14 (by decide), h .d15 (by decide)⟩

theorem SimdCalleePreservedMask.mono {m1 m2 : BitVec 8} {rb0 rb : MachineRegs}
    (hsub : (m1 &&& m2) = m2) (h : SimdCalleePreservedMask m1 rb0 rb) :
    SimdCalleePreservedMask m2 rb0 rb := by
  intro c hc
  have hb := congrArg (fun x => x.getLsbD c.bitIdx) hsub
  simp only [BitVec.getLsbD_and, hc, Bool.and_true] at hb
  exact h c hb

theorem SimdCalleePreservedMask.clearDSaved_writeVReg {mask : BitVec 8} {rb0 rb : MachineRegs}
    {vd : VReg} {val : BitVec 128}
    (h : SimdCalleePreservedMask mask rb0 rb) :
    SimdCalleePreservedMask (clearDSaved mask vd) rb0 (rb.writeVReg128 vd val) := by
  intro c hc
  by_cases heq : vd = c.toIdx
  · subst heq
    rw [clearDSaved, SimdCalleeReg.ofVReg?_toIdx] at hc
    have hbit : (mask &&& ~~~(1#8 <<< c.bitIdx)).getLsbD c.bitIdx = false := by
      cases c <;> simp [SimdCalleeReg.bitIdx]
    rw [hbit] at hc; cases hc
  · have hmask : mask.getLsbD c.bitIdx = true := by
      unfold clearDSaved at hc
      cases hof : SimdCalleeReg.ofVReg? vd with
      | none => rw [hof] at hc; exact hc
      | some c0 =>
        rw [hof] at hc
        simp only [BitVec.getLsbD_and, Bool.and_eq_true] at hc
        exact hc.1
    rw [SimdCalleeReg.read_eq_readVReg128, MachineRegs.readVReg128, MachineRegs.writeVReg128,
        SimdRegs.read_write, ite_eq_right (Ne.symm heq)]
    rw [← MachineRegs.readVReg128, ← SimdCalleeReg.read_eq_readVReg128]
    exact h c hmask

theorem SimdCalleePreservedMask.setDSaved_writeVReg {mask : BitVec 8} {rb0 rb : MachineRegs}
    {c : SimdCalleeReg} {val : BitVec 128}
    (h : SimdCalleePreservedMask mask rb0 rb) (hval : val.truncate 64 = c.read rb0) :
    SimdCalleePreservedMask (setDSaved mask c) rb0 (rb.writeVReg128 c.toIdx val) := by
  intro c' hc'
  by_cases heq : c' = c
  · subst heq
    rw [SimdCalleeReg.read_eq_readVReg128, MachineRegs.readVReg128, MachineRegs.writeVReg128,
        SimdRegs.read_write, ite_eq_left rfl]
    exact hval
  · have hidx_ne : c'.toIdx ≠ c.toIdx := by
      cases c <;> cases c' <;> first | exact absurd rfl heq | decide
    have hmask : mask.getLsbD c'.bitIdx = true := by
      unfold setDSaved at hc'
      have hzero : (1#8 <<< c.bitIdx).getLsbD c'.bitIdx = false := by
        cases c <;> cases c' <;> first | exact absurd rfl heq | decide
      simp only [BitVec.getLsbD_or, hzero, Bool.or_false] at hc'
      exact hc'
    rw [SimdCalleeReg.read_eq_readVReg128, MachineRegs.readVReg128, MachineRegs.writeVReg128,
        SimdRegs.read_write, ite_eq_right hidx_ne]
    rw [← MachineRegs.readVReg128, ← SimdCalleeReg.read_eq_readVReg128]
    exact h c' hmask

/-! ## 2. Frame Partition & `allocaBaseOf` -/

/-- Concrete base address of escaped `alloca` `id` inside `[sp0 - frameSize, sp0)`. -/
@[expose] def allocaBaseOf (lay : FrameLayout) (sp0 : BitVec 64) (id : AllocaId) : BitVec 64 :=
  (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 ((FrameLayout.allocaOffAux id lay.regions).getD 0)

/-- Well-formedness of a `SymVal` relative to current `nextId`. -/
@[expose] def symValWf (nextId : Nat) : SymVal → Prop
  | .ssa id .i64 => id < nextId
  | .ssa id .i32 => id < nextId
  | .ssa _ _ => False
  | .entrySp _ => True
  | .savedCallee _ => True
  | .savedD _ => True
  | .symPage _ _ _ => True
  | .gotPage _ _ => True
  | .codeAnchor _ => True
  | .codeTarget _ offId _ => offId < nextId

/-- Concrete 64-bit value denoted by a `SymVal` given `pl`, `rb0`, `env`, `nextId`, and `atomBase`. -/
@[expose] def symValDenotes64 (pl : LinkPlacement) (rb0 : MachineRegs) (env : List Val) (nextId : Nat)
    (sv : SymVal) (v : BitVec 64) (atomBase : BitVec 64 := 0#64) : Prop :=
  match sv with
  | .ssa id .i64 => envGet env (toDeBruijn nextId id) = .i64 v
  | .ssa id .i32 => ∃ w : BitVec 32, envGet env (toDeBruijn nextId id) = .i32 w ∧ v = w.zeroExtend 64
  | .ssa _ _ => False
  | .entrySp off => v = rb0.sp + BitVec.ofInt 64 off
  | .savedCallee c => v = c.read rb0
  | .savedD c => v = c.read rb0
  | .symPage _ target addend => v = Arm64.Obj.pageOf (pl.resolveTarget target addend)
  | .gotPage _ target => v = Arm64.Obj.pageOf (pl.gotSlot target)
  | .codeAnchor anchorOff => v = atomBase + BitVec.ofNat 64 anchorOff
  | .codeTarget anchorOff offId shift =>
      ∃ w : BitVec 64, envGet env (toDeBruijn nextId offId) = .i64 w ∧
        v = (atomBase + BitVec.ofNat 64 anchorOff) + (w <<< shift)

theorem symValDenotes64_mono {pl : LinkPlacement} {rb0 : MachineRegs} {env env' : List Val} {n n' : Nat}
    {sv : SymVal} {v atomBase : BitVec 64}
    (hpres : ∀ id, id < n → envGet env' (toDeBruijn n' id) = envGet env (toDeBruijn n id))
    (hwf : symValWf n sv)
    (hd : symValDenotes64 pl rb0 env n sv v atomBase) :
    symValDenotes64 pl rb0 env' n' sv v atomBase := by
  cases sv with
  | entrySp off => exact hd
  | savedCallee c => exact hd
  | savedD c => exact hd
  | symPage _ _ _ => exact hd
  | gotPage _ _ => exact hd
  | codeAnchor _ => exact hd
  | codeTarget anchorOff offId shift =>
    rcases hd with ⟨w, hget, hv⟩
    exact ⟨w, by rw [hpres offId hwf]; exact hget, hv⟩
  | ssa id ty =>
    cases ty with
    | i64 => dsimp only [symValDenotes64] at hd ⊢; rw [hpres id hwf]; exact hd
    | i32 =>
      rcases hd with ⟨w, hget, hv⟩
      exact ⟨w, by rw [hpres id hwf]; exact hget, hv⟩
    | v128 | flags => exact hwf.elim

theorem symValWf_mono {n n' : Nat} {sv : SymVal} (hle : n ≤ n') (hwf : symValWf n sv) :
    symValWf n' sv := by
  cases sv with
  | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ => trivial
  | codeTarget _ offId _ => exact Nat.lt_of_lt_of_le hwf hle
  | ssa id ty =>
    cases ty with
    | i64 | i32 => exact Nat.lt_of_lt_of_le hwf hle
    | v128 | flags => exact hwf.elim

/-- Ownership of a single private stack slot at `addr` of byte width `w` holding `optSv`. -/
@[expose] def slotOwn (pl : LinkPlacement) (rb0 : MachineRegs) (env : List Val) (nextId : Nat)
    (addr : BitVec 64) (w : Nat) (optSv : Option SymVal) (atomBase : BitVec 64 := 0#64) : SepProp :=
  if w = 8 then
    match optSv with
    | some (.ssa id .i32) =>
        ∃ₛ v32 : BitVec 32, ⌜envGet env (toDeBruijn nextId id) = .i32 v32⌝ ∗
          ptsToU32 addr .full v32 ∗ ptsToUninit (addr + 4#64) 4
    | some sv => ∃ₛ v : BitVec 64, ⌜symValDenotes64 pl rb0 env nextId sv v atomBase⌝ ∗ ptsToU64 addr .full v
    | none => ptsToUninit addr 8
  else ptsToUninit addr w

theorem slotOwn_none (pl : LinkPlacement) (rb0 : MachineRegs) (env : List Val) (nextId : Nat)
    (addr : BitVec 64) (w : Nat) {atomBase : BitVec 64} :
    slotOwn pl rb0 env nextId addr w none atomBase = ptsToUninit addr w := by
  unfold slotOwn
  by_cases hw : w = 8
  · subst hw; simp
  · simp [hw]

theorem slotOwn8_some_i32_eq (pl : LinkPlacement) (rb0 : MachineRegs) (env : List Val) (nextId : Nat)
    (addr : BitVec 64) (id : Nat) {atomBase : BitVec 64} :
    slotOwn pl rb0 env nextId addr 8 (some (.ssa id .i32)) atomBase =
      (∃ₛ v32 : BitVec 32, ⌜envGet env (toDeBruijn nextId id) = .i32 v32⌝ ∗
        ptsToU32 addr .full v32 ∗ ptsToUninit (addr + 4#64) 4) := by
  simp [slotOwn]

theorem slotOwn8_some_non32_eq (pl : LinkPlacement) (rb0 : MachineRegs) (env : List Val) (nextId : Nat)
    (addr : BitVec 64) {sv : SymVal} (hnon32 : ∀ id, sv ≠ .ssa id .i32)
    {atomBase : BitVec 64} :
    slotOwn pl rb0 env nextId addr 8 (some sv) atomBase =
      (∃ₛ v : BitVec 64, ⌜symValDenotes64 pl rb0 env nextId sv v atomBase⌝ ∗ ptsToU64 addr .full v) := by
  cases sv with
  | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ => rfl
  | ssa id ty =>
    cases ty with
    | i32 => exact (hnon32 id rfl).elim
    | i64 | v128 | flags => rfl

theorem slotOwn_to_uninit (pl : LinkPlacement) (rb0 : MachineRegs) (env : List Val) (nextId : Nat)
    (addr : BitVec 64) (w : Nat) (optSv : Option SymVal) {atomBase : BitVec 64} :
    slotOwn pl rb0 env nextId addr w optSv atomBase ⊢ |==> ptsToUninit addr w := by
  unfold slotOwn
  by_cases hw : w = 8
  · subst hw; simp only [↓reduceIte]
    cases optSv with
    | none => exact bupd_intro _
    | some sv =>
      cases sv with
      | ssa id ty =>
        cases ty with
        | i32 =>
          refine sepExists_elim fun v32 => pure_sepConj_elim_left fun _ => ?_
          have h4 : ptsToU32 addr .full v32 ⊢ |==> ptsToUninit addr 4 := by
            simpa [ptsToU32, leBytes32] using ptsTo_uninit_of_full addr (leBytes32 v32)
          have h8 : ptsToUninit addr 4 ∗ ptsToUninit (addr + 4#64) 4 = ptsToUninit addr 8 :=
            (ptsToUninit_add (addr := addr) (m := 4) (n := 4) (by decide)).symm
          refine Entails.trans (Entails.of_eq (sepConj_comm _ _)) ?_
          refine Entails.trans (sepConj_mono_right _ h4) ?_
          refine Entails.trans (bupd_frame_l _ _) ?_
          exact bupd_mono (Entails.of_eq ((sepConj_comm _ _).trans h8))
        | i64 | v128 | flags =>
          refine sepExists_elim fun v => pure_sepConj_elim_left fun _ => ?_
          simpa [ptsToU64, leBytes64] using ptsTo_uninit_of_full addr (leBytes64 v)
      | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
        refine sepExists_elim fun v => pure_sepConj_elim_left fun _ => ?_
        simpa [ptsToU64, leBytes64] using ptsTo_uninit_of_full addr (leBytes64 v)
  · simp only [hw, ↓reduceIte]; exact bupd_intro _

theorem slotOwn_mono_env {pl : LinkPlacement} {rb0 : MachineRegs} {env env' : List Val} {n n' : Nat}
    {addr atomBase : BitVec 64} {w : Nat} {optSv : Option SymVal}
    (hpres : ∀ id, id < n → envGet env' (toDeBruijn n' id) = envGet env (toDeBruijn n id))
    (hwf : ∀ sv, optSv = some sv → symValWf n sv) :
    slotOwn pl rb0 env n addr w optSv atomBase ⊢ slotOwn pl rb0 env' n' addr w optSv atomBase := by
  unfold slotOwn
  by_cases hw : w = 8
  · subst hw; simp only [↓reduceIte]
    cases optSv with
    | none => exact Entails.rfl
    | some sv =>
      cases sv with
      | ssa id ty =>
        cases ty with
        | i32 =>
          refine sepExists_elim fun v32 => pure_sepConj_elim_left fun hget => ?_
          refine Entails.trans ?_ (sepExists_intro
            (fun x => ⌜envGet env' (toDeBruijn n' id) = .i32 x⌝ ∗
              ptsToU32 addr .full x ∗ ptsToUninit (addr + 4#64) 4) v32)
          have hlt : id < n := hwf (.ssa id .i32) rfl
          exact pure_sepConj_intro_left ((hpres id hlt).trans hget) Entails.rfl
        | i64 | v128 | flags =>
          refine sepExists_elim fun v => pure_sepConj_elim_left fun hd => ?_
          refine Entails.trans ?_ (sepExists_intro (fun x => ⌜symValDenotes64 pl rb0 env' n' _ x atomBase⌝ ∗ ptsToU64 addr .full x) v)
          exact pure_sepConj_intro_left (symValDenotes64_mono hpres (hwf _ rfl) hd) Entails.rfl
      | entrySp _ | savedCallee _ | savedD _ | symPage _ _ _ | gotPage _ _ | codeAnchor _ | codeTarget _ _ _ =>
        refine sepExists_elim fun v => pure_sepConj_elim_left fun hd => ?_
        refine Entails.trans ?_ (sepExists_intro (fun x => ⌜symValDenotes64 pl rb0 env' n' _ x atomBase⌝ ∗ ptsToU64 addr .full x) v)
        exact pure_sepConj_intro_left (symValDenotes64_mono hpres (hwf _ rfl) hd) Entails.rfl
  · simp only [hw, ↓reduceIte]; exact Entails.rfl

/-- Private frame ownership over a list of `FrameRegion`s (slots + pads; allocas excluded!). -/
@[expose] def framePrivateOwnAux (pl : LinkPlacement) (frameBase : BitVec 64) (rb0 : MachineRegs)
    (env : List Val) (nextId : Nat) (slots : List (Option SymVal)) :
    List FrameRegion → (atomBase : BitVec 64 := 0#64) → SepProp
  | [], _ => emp
  | .alloca _ _ _ :: rest, atomBase => framePrivateOwnAux pl frameBase rb0 env nextId slots rest atomBase
  | .slot id off w :: rest, atomBase =>
      slotOwn pl rb0 env nextId (frameBase + BitVec.ofNat 64 off) w ((slots[id]?).join) atomBase ∗
      framePrivateOwnAux pl frameBase rb0 env nextId slots rest atomBase
  | .pad off sz :: rest, atomBase =>
      ptsToUninit (frameBase + BitVec.ofNat 64 off) sz ∗
      framePrivateOwnAux pl frameBase rb0 env nextId slots rest atomBase

@[expose] def framePrivateOwn (pl : LinkPlacement) (lay : FrameLayout) (rb0 : MachineRegs)
    (env : List Val) (nextId : Nat) (slots : List (Option SymVal))
    (atomBase : BitVec 64 := 0#64) : SepProp :=
  framePrivateOwnAux pl (rb0.sp - BitVec.ofNat 64 lay.frameSize) rb0 env nextId slots lay.regions atomBase

theorem framePrivateOwnAux_mono_env {pl : LinkPlacement} {frameBase atomBase : BitVec 64} {rb0 : MachineRegs}
    {env env' : List Val} {n n' : Nat} {slots : List (Option SymVal)}
    (hpres : ∀ id, id < n → envGet env' (toDeBruijn n' id) = envGet env (toDeBruijn n id))
    (hwf : ∀ (id : Nat) sv, (slots[id]?).join = some sv → symValWf n sv)
    (regs : List FrameRegion) :
    framePrivateOwnAux pl frameBase rb0 env n slots regs atomBase ⊢
      framePrivateOwnAux pl frameBase rb0 env' n' slots regs atomBase := by
  induction regs with
  | nil => exact Entails.rfl
  | cons r rest ih =>
    cases r with
    | alloca _ _ _ => exact ih
    | pad _ _ => exact sepConj_mono_right _ ih
    | slot id off w =>
      exact sepConj_mono (slotOwn_mono_env hpres (fun sv hs => hwf id sv hs)) ih

theorem framePrivateOwn_mono_env {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {env env' : List Val} {n n' : Nat} {slots : List (Option SymVal)} {atomBase : BitVec 64}
    (hpres : ∀ id, id < n → envGet env' (toDeBruijn n' id) = envGet env (toDeBruijn n id))
    (hwf : ∀ (id : Nat) sv, (slots[id]?).join = some sv → symValWf n sv) :
    framePrivateOwn pl lay rb0 env n slots atomBase ⊢ framePrivateOwn pl lay rb0 env' n' slots atomBase :=
  framePrivateOwnAux_mono_env hpres hwf lay.regions

private theorem checkFramePartitionAux_le {frameSize : Nat} :
    ∀ {curOff nextA nextS : Nat} {regs : List FrameRegion},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      curOff ≤ frameSize
  | curOff, _, _, [], h => by
      unfold checkFramePartitionAux at h; exact Nat.le_of_eq (beq_iff_eq.mp h)
  | curOff, nextA, nextS, .alloca id off sz :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
      have := checkFramePartitionAux_le h.2; omega
  | curOff, nextA, nextS, .slot id off w :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true] at h
      have := checkFramePartitionAux_le h.2; omega
  | curOff, nextA, nextS, .pad off sz :: rest, h => by
      unfold checkFramePartitionAux at h
      simp only [Bool.and_eq_true] at h
      have := checkFramePartitionAux_le h.2; omega

theorem allocaBaseOf_eq_of_region {lay : FrameLayout} {sp0 : BitVec 64}
    {regsPre regsPost : List FrameRegion} {id off sz : Nat}
    (hregs : lay.regions = regsPre ++ .alloca id off sz :: regsPost)
    (hpart : checkFramePartitionAux lay.frameSize 0 0 0 lay.regions = true) :
    allocaBaseOf lay sp0 id = (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off := by
  have hlookup : ∀ (curOff nextA nextS : Nat) (pre : List FrameRegion),
      checkFramePartitionAux lay.frameSize curOff nextA nextS (pre ++ .alloca id off sz :: regsPost) = true →
      FrameLayout.allocaOffAux id (pre ++ .alloca id off sz :: regsPost) = some off := by
    intro curOff nextA nextS pre
    induction pre generalizing curOff nextA nextS with
    | nil =>
      intro hchk
      simp only [List.nil_append] at hchk ⊢
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq] at hchk
      unfold FrameLayout.allocaOffAux
      simp
    | cons r rest ih =>
      intro hchk
      cases r with
      | alloca id0 off0 sz0 =>
        simp only [List.cons_append] at hchk ⊢
        unfold checkFramePartitionAux at hchk
        simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
        obtain ⟨⟨⟨hid0, _⟩, _⟩, hrest⟩ := hchk
        have hlt : id0 < id := by
          have hge : ∀ c a s (p : List FrameRegion),
              checkFramePartitionAux lay.frameSize c a s (p ++ .alloca id off sz :: regsPost) = true →
              a ≤ id := by
            intro c a s p
            induction p generalizing c a s with
            | nil =>
              intro hc
              simp only [List.nil_append] at hc
              unfold checkFramePartitionAux at hc
              simp only [Bool.and_eq_true, beq_iff_eq] at hc; omega
            | cons r' p' ihp =>
              intro hc
              simp only [List.cons_append] at hc
              cases r' with
              | alloca _ _ _ =>
                unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true] at hc
                have := ihp _ _ _ hc.2; omega
              | slot _ _ _ =>
                unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true] at hc
                exact ihp _ _ _ hc.2
              | pad _ _ =>
                unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true] at hc
                exact ihp _ _ _ hc.2
          have := hge _ _ _ rest hrest; omega
        unfold FrameLayout.allocaOffAux
        have hne : (id0 == id) = false := beq_eq_false_iff_ne.mpr (by omega)
        simp only [hne, Bool.false_eq_true, ↓reduceIte]
        exact ih _ _ _ hrest
      | slot _ _ _ =>
        simp only [List.cons_append] at hchk ⊢
        unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
        exact ih _ _ _ hchk.2
      | pad _ _ =>
        simp only [List.cons_append] at hchk ⊢
        unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
        exact ih _ _ _ hchk.2
  unfold allocaBaseOf
  rw [hregs]
  rw [hlookup 0 0 0 regsPre (hregs ▸ hpart)]
  rfl

/-- Split a contiguous uninitialized frame suffix into IR `allocasUninit` + private `framePrivateOwnAux`. -/
private theorem framePartition_split_aux (pl : LinkPlacement) (lay : FrameLayout) (sp0 : BitVec 64)
    (rb0 : MachineRegs) (env : List Val) (nextId : Nat) (atomBase : BitVec 64)
    (hpartFull : checkFramePartitionAux lay.frameSize 0 0 0 lay.regions = true)
    (hsz264 : lay.frameSize ≤ 2 ^ 64) :
    ∀ (pre post : List FrameRegion) (curOff nextA nextS : Nat),
      lay.regions = pre ++ post →
      checkFramePartitionAux lay.frameSize curOff nextA nextS post = true →
      ptsToUninit ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 curOff) (lay.frameSize - curOff) ⊢
        allocasUninit (allocaBaseOf lay sp0) (FrameLayout.allocaSizesAux post) nextA ∗
        framePrivateOwnAux pl (sp0 - BitVec.ofNat 64 lay.frameSize) rb0 env nextId
          (List.replicate lay.numSlots none) post atomBase := by
  intro pre post
  induction post generalizing pre with
  | nil =>
    intro curOff nextA nextS _ hchk
    unfold checkFramePartitionAux at hchk
    have heq : curOff = lay.frameSize := beq_iff_eq.mp hchk
    subst heq
    simp only [Nat.sub_self, ptsToUninit_zero, FrameLayout.allocaSizesAux, allocasUninit,
      framePrivateOwnAux, sepConj_emp]
    exact Entails.rfl
  | cons r rest ih =>
    intro curOff nextA nextS hregs hchk
    have hle : curOff ≤ lay.frameSize := checkFramePartitionAux_le hchk
    cases r with
    | alloca id off sz =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨⟨hid, hoff⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      have hle' : off + sz ≤ lay.frameSize := checkFramePartitionAux_le hrest
      have hsub : lay.frameSize - off = sz + (lay.frameSize - (off + sz)) := by omega
      have hsum : sz + (lay.frameSize - (off + sz)) ≤ 2 ^ 64 := by omega
      have hbase := allocaBaseOf_eq_of_region (sp0 := sp0) hregs hpartFull
      have haddr : ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) + BitVec.ofNat 64 sz =
          (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 (off + sz) := by
        rw [BitVec.add_assoc, ← BitVec.ofNat_add]
      rw [hsub, ptsToUninit_add hsum, haddr]
      dsimp only [FrameLayout.allocaSizesAux, allocasUninit, framePrivateOwnAux]
      rw [hbase]
      refine Entails.trans (sepConj_mono_right _ (ih (pre ++ [.alloca id off sz])
        (off + sz) (id + 1) nextS (by simpa [List.append_assoc] using hregs) hrest)) ?_
      exact Entails.of_eq (by sep_perm)
    | slot id off w =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq] at hchk
      obtain ⟨⟨⟨⟨hid, hoff⟩, _⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      have hle' : off + w ≤ lay.frameSize := checkFramePartitionAux_le hrest
      have hsub : lay.frameSize - off = w + (lay.frameSize - (off + w)) := by omega
      have hsum : w + (lay.frameSize - (off + w)) ≤ 2 ^ 64 := by omega
      have haddr : ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) + BitVec.ofNat 64 w =
          (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 (off + w) := by
        rw [BitVec.add_assoc, ← BitVec.ofNat_add]
      rw [hsub, ptsToUninit_add hsum, haddr]
      dsimp only [FrameLayout.allocaSizesAux, framePrivateOwnAux]
      have hjoin_none : ((List.replicate lay.numSlots (none : Option SymVal))[id]?).join = none := by
        by_cases hlt : id < lay.numSlots
        · rw [List.getElem?_eq_getElem (by simpa using hlt)]; simp
        · rw [List.getElem?_eq_none (by simp; omega)]; rfl
      rw [hjoin_none, slotOwn_none]
      refine Entails.trans (sepConj_mono_right _ (ih (pre ++ [.slot id off w])
        (off + w) nextA (id + 1) (by simpa [List.append_assoc] using hregs) hrest)) ?_
      exact Entails.of_eq (by sep_perm)
    | pad off sz =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨hoff, _⟩, hrest⟩ := hchk
      subst hoff
      have hle' : off + sz ≤ lay.frameSize := checkFramePartitionAux_le hrest
      have hsub : lay.frameSize - off = sz + (lay.frameSize - (off + sz)) := by omega
      have hsum : sz + (lay.frameSize - (off + sz)) ≤ 2 ^ 64 := by omega
      have haddr : ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) + BitVec.ofNat 64 sz =
          (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 (off + sz) := by
        rw [BitVec.add_assoc, ← BitVec.ofNat_add]
      rw [hsub, ptsToUninit_add hsum, haddr]
      dsimp only [FrameLayout.allocaSizesAux, framePrivateOwnAux]
      refine Entails.trans (sepConj_mono_right _ (ih (pre ++ [.pad off sz])
        (off + sz) nextA nextS (by simpa [List.append_assoc] using hregs) hrest)) ?_
      exact Entails.of_eq (by sep_perm)

/-- **Total Frame Split Theorem**: splits `ptsToUninit (rb0.sp - frameSize) frameSize` into
    IR-visible `allocasUninit` and private `framePrivateOwn` (all slots uninit + pads). -/
theorem framePartition_split {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {env : List Val} {nextId : Nat} {atomBase : BitVec 64}
    (hvalid : lay.checkValid = true) :
    ptsToUninit (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.frameSize ⊢
      allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0 ∗
      framePrivateOwn pl lay rb0 env nextId (List.replicate lay.numSlots none) atomBase := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true, decide_eq_true_eq] at hvalid
  have hsz : lay.frameSize ≤ 2 ^ 64 := by omega
  have h := framePartition_split_aux pl lay rb0.sp rb0 env nextId atomBase hvalid.2 hsz [] lay.regions 0 0 0 rfl hvalid.2
  simpa [BitVec.add_zero, FrameLayout.allocaSizes, framePrivateOwn] using h

private theorem framePartition_remerge_aux (pl : LinkPlacement) (lay : FrameLayout) (sp0 : BitVec 64)
    (rb0 : MachineRegs) (env : List Val) (nextId : Nat) (slots : List (Option SymVal)) (atomBase : BitVec 64)
    (hpartFull : checkFramePartitionAux lay.frameSize 0 0 0 lay.regions = true)
    (hsz264 : lay.frameSize ≤ 2 ^ 64) :
    ∀ (pre post : List FrameRegion) (curOff nextA nextS : Nat),
      lay.regions = pre ++ post →
      checkFramePartitionAux lay.frameSize curOff nextA nextS post = true →
      (allocasUninit (allocaBaseOf lay sp0) (FrameLayout.allocaSizesAux post) nextA ∗
        framePrivateOwnAux pl (sp0 - BitVec.ofNat 64 lay.frameSize) rb0 env nextId slots post atomBase) ⊢
        |==> ptsToUninit ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 curOff) (lay.frameSize - curOff) := by
  intro pre post
  induction post generalizing pre with
  | nil =>
    intro curOff nextA nextS _ hchk
    unfold checkFramePartitionAux at hchk
    have heq : curOff = lay.frameSize := beq_iff_eq.mp hchk
    subst heq
    simp only [Nat.sub_self, ptsToUninit_zero, FrameLayout.allocaSizesAux, allocasUninit,
      framePrivateOwnAux, sepConj_emp]
    exact bupd_intro _
  | cons r rest ih =>
    intro curOff nextA nextS hregs hchk
    have hle : curOff ≤ lay.frameSize := checkFramePartitionAux_le hchk
    cases r with
    | alloca id off sz =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨⟨hid, hoff⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      have hle' : off + sz ≤ lay.frameSize := checkFramePartitionAux_le hrest
      have hsub : lay.frameSize - off = sz + (lay.frameSize - (off + sz)) := by omega
      have hsum : sz + (lay.frameSize - (off + sz)) ≤ 2 ^ 64 := by omega
      have hbase := allocaBaseOf_eq_of_region (sp0 := sp0) hregs hpartFull
      have haddr : ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) + BitVec.ofNat 64 sz =
          (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 (off + sz) := by
        rw [BitVec.add_assoc, ← BitVec.ofNat_add]
      rw [hsub, ptsToUninit_add hsum, haddr]
      dsimp only [FrameLayout.allocaSizesAux, allocasUninit, framePrivateOwnAux]
      rw [hbase]
      refine Entails.trans (Entails.of_eq (show
        (ptsToUninit ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) sz ∗
          allocasUninit (allocaBaseOf lay sp0) (FrameLayout.allocaSizesAux rest) (id + 1)) ∗
        framePrivateOwnAux pl (sp0 - BitVec.ofNat 64 lay.frameSize) rb0 env nextId slots rest atomBase =
        ptsToUninit ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) sz ∗
        (allocasUninit (allocaBaseOf lay sp0) (FrameLayout.allocaSizesAux rest) (id + 1) ∗
          framePrivateOwnAux pl (sp0 - BitVec.ofNat 64 lay.frameSize) rb0 env nextId slots rest atomBase)
        by sep_perm)) ?_
      refine Entails.trans (sepConj_mono_right _ (ih (pre ++ [.alloca id off sz])
        (off + sz) (id + 1) nextS (by simpa [List.append_assoc] using hregs) hrest)) ?_
      exact bupd_frame_l _ _
    | slot id off w =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq] at hchk
      obtain ⟨⟨⟨⟨hid, hoff⟩, _⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      have hle' : off + w ≤ lay.frameSize := checkFramePartitionAux_le hrest
      have hsub : lay.frameSize - off = w + (lay.frameSize - (off + w)) := by omega
      have hsum : w + (lay.frameSize - (off + w)) ≤ 2 ^ 64 := by omega
      have haddr : ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) + BitVec.ofNat 64 w =
          (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 (off + w) := by
        rw [BitVec.add_assoc, ← BitVec.ofNat_add]
      rw [hsub, ptsToUninit_add hsum, haddr]
      dsimp only [FrameLayout.allocaSizesAux, framePrivateOwnAux]
      refine Entails.trans (Entails.of_eq (show
        allocasUninit (allocaBaseOf lay sp0) (FrameLayout.allocaSizesAux rest) nextA ∗
        (slotOwn pl rb0 env nextId ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) w ((slots[id]?).join) atomBase ∗
          framePrivateOwnAux pl (sp0 - BitVec.ofNat 64 lay.frameSize) rb0 env nextId slots rest atomBase) =
        slotOwn pl rb0 env nextId ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) w ((slots[id]?).join) atomBase ∗
        (allocasUninit (allocaBaseOf lay sp0) (FrameLayout.allocaSizesAux rest) nextA ∗
          framePrivateOwnAux pl (sp0 - BitVec.ofNat 64 lay.frameSize) rb0 env nextId slots rest atomBase)
        by sep_perm)) ?_
      have h1 := slotOwn_to_uninit pl rb0 env nextId
        ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) w ((slots[id]?).join) (atomBase := atomBase)
      have h2 := ih (pre ++ [.slot id off w]) (off + w) nextA (id + 1)
        (by simpa [List.append_assoc] using hregs) hrest
      refine Entails.trans (sepConj_mono h1 h2) ?_
      exact bupd_sepConj _ _
    | pad off sz =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hchk
      obtain ⟨⟨hoff, _⟩, hrest⟩ := hchk
      subst hoff
      have hle' : off + sz ≤ lay.frameSize := checkFramePartitionAux_le hrest
      have hsub : lay.frameSize - off = sz + (lay.frameSize - (off + sz)) := by omega
      have hsum : sz + (lay.frameSize - (off + sz)) ≤ 2 ^ 64 := by omega
      have haddr : ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) + BitVec.ofNat 64 sz =
          (sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 (off + sz) := by
        rw [BitVec.add_assoc, ← BitVec.ofNat_add]
      rw [hsub, ptsToUninit_add hsum, haddr]
      dsimp only [FrameLayout.allocaSizesAux, framePrivateOwnAux]
      refine Entails.trans (Entails.of_eq (show
        allocasUninit (allocaBaseOf lay sp0) (FrameLayout.allocaSizesAux rest) nextA ∗
        (ptsToUninit ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) sz ∗
          framePrivateOwnAux pl (sp0 - BitVec.ofNat 64 lay.frameSize) rb0 env nextId slots rest atomBase) =
        ptsToUninit ((sp0 - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 off) sz ∗
        (allocasUninit (allocaBaseOf lay sp0) (FrameLayout.allocaSizesAux rest) nextA ∗
          framePrivateOwnAux pl (sp0 - BitVec.ofNat 64 lay.frameSize) rb0 env nextId slots rest atomBase)
        by sep_perm)) ?_
      refine Entails.trans (sepConj_mono_right _ (ih (pre ++ [.pad off sz])
        (off + sz) nextA nextS (by simpa [List.append_assoc] using hregs) hrest)) ?_
      exact bupd_frame_l _ _

/-- **Total Frame Remerge Theorem**: forgets private slot contents via `|==>` and reunites
    `allocasUninit ∗ framePrivateOwn` into `ptsToUninit (rb0.sp - frameSize) frameSize`. -/
theorem framePartition_remerge {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {env : List Val} {nextId : Nat} {slots : List (Option SymVal)} {atomBase : BitVec 64}
    (hvalid : lay.checkValid = true) :
    (allocasUninit (allocaBaseOf lay rb0.sp) lay.allocaSizes 0 ∗
      framePrivateOwn pl lay rb0 env nextId slots atomBase) ⊢
      |==> ptsToUninit (rb0.sp - BitVec.ofNat 64 lay.frameSize) lay.frameSize := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true, decide_eq_true_eq] at hvalid
  have hsz : lay.frameSize ≤ 2 ^ 64 := by omega
  have h := framePartition_remerge_aux pl lay rb0.sp rb0 env nextId slots atomBase hvalid.2 hsz [] lay.regions 0 0 0 rfl hvalid.2
  simpa [BitVec.add_zero, FrameLayout.allocaSizes, framePrivateOwn] using h

private theorem allocaSizesAux_getElem?_region {frameSize : Nat} :
    ∀ {curOff nextA nextS k sz : Nat} {regs : List FrameRegion},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      (FrameLayout.allocaSizesAux regs)[k]? = some sz →
      ∃ (pre post : List FrameRegion) (off : Nat),
        regs = pre ++ .alloca (nextA + k) off sz :: post ∧
        0 < sz ∧ off + sz ≤ frameSize
  | _, _, _, _, _, [], _, hget => by simp [FrameLayout.allocaSizesAux] at hget
  | curOff, nextA, nextS, k, sz, .alloca id off sz0 :: rest, hpart, hget => by
      unfold checkFramePartitionAux at hpart
      simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hpart
      obtain ⟨⟨⟨hid, hoff⟩, hpos0⟩, hrest⟩ := hpart
      cases k with
      | zero =>
        simp only [FrameLayout.allocaSizesAux, List.getElem?_cons_zero, Option.some.injEq] at hget
        subst hget; subst hid; subst hoff
        exact ⟨[], rest, off, by simp, hpos0, checkFramePartitionAux_le hrest⟩
      | succ k' =>
        simp only [FrameLayout.allocaSizesAux, List.getElem?_cons_succ] at hget
        obtain ⟨pre, post, off', hregs, hpos', hle'⟩ := allocaSizesAux_getElem?_region hrest hget
        have hidx : nextA + 1 + k' = nextA + (k' + 1) := by omega
        rw [hidx] at hregs
        exact ⟨.alloca id off sz0 :: pre, post, off', by simp [hregs], hpos', hle'⟩
  | curOff, nextA, nextS, k, sz, .slot id off w :: rest, hpart, hget => by
      unfold checkFramePartitionAux at hpart
      simp only [Bool.and_eq_true] at hpart
      simp only [FrameLayout.allocaSizesAux] at hget
      obtain ⟨pre, post, off', hregs, hpos', hle'⟩ := allocaSizesAux_getElem?_region hpart.2 hget
      exact ⟨.slot id off w :: pre, post, off', by simp [hregs], hpos', hle'⟩
  | curOff, nextA, nextS, k, sz, .pad off sz0 :: rest, hpart, hget => by
      unfold checkFramePartitionAux at hpart
      simp only [Bool.and_eq_true] at hpart
      simp only [FrameLayout.allocaSizesAux] at hget
      obtain ⟨pre, post, off', hregs, hpos', hle'⟩ := allocaSizesAux_getElem?_region hpart.2 hget
      exact ⟨.pad off sz0 :: pre, post, off', by simp [hregs], hpos', hle'⟩

theorem frameLayout_alloca_pos {lay : FrameLayout} {i sz : Nat}
    (hvalid : lay.checkValid = true) (hi : lay.allocaSizes[i]? = some sz) :
    0 < sz := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hvalid
  obtain ⟨_, _, _, _, hpos, _⟩ := allocaSizesAux_getElem?_region hvalid.2 hi
  exact hpos

theorem allocaBaseOf_nonNull {lay : FrameLayout} {sp0 : BitVec 64} {i sz : Nat}
    (hvalid : lay.checkValid = true)
    (hnonnull : lay.allAllocasNonNull = true)
    (hcap : lay.frameSize + lay.maxCalleeStack ≤ sp0.toNat)
    (hi : lay.allocaSizes[i]? = some sz) :
    0 < sz ∧ allocaBaseOf lay sp0 i ≠ 0#64 := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hvalid
  obtain ⟨⟨_, _⟩, hpart⟩ := hvalid
  obtain ⟨pre, post, off, hregs, hpos, hle⟩ := allocaSizesAux_getElem?_region hpart hi
  simp only [Nat.zero_add] at hregs
  have hbase := allocaBaseOf_eq_of_region (sp0 := sp0) hregs hpart
  have hmem : FrameRegion.alloca i off sz ∈ lay.regions := by rw [hregs]; simp
  have hnn_or : 0 < lay.maxCalleeStack ∨ 0 < off := by
    unfold FrameLayout.allAllocasNonNull at hnonnull
    rcases Bool.or_eq_true _ _ |>.mp hnonnull with hmcs | hall
    · exact Or.inl (of_decide_eq_true hmcs)
    · exact Or.inr (of_decide_eq_true (List.all_eq_true.mp hall (.alloca i off sz) hmem))
  have hsp_lt : sp0.toNat < 2 ^ 64 := sp0.isLt
  have hfs_lt : lay.frameSize < 2 ^ 64 := by omega
  have hoff_lt : off < 2 ^ 64 := by omega
  have hsub_toNat : (sp0 - BitVec.ofNat 64 lay.frameSize).toNat = sp0.toNat - lay.frameSize := by
    rw [BitVec.toNat_sub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hfs_lt]
    have heq : 2 ^ 64 - lay.frameSize + sp0.toNat = (sp0.toNat - lay.frameSize) + 1 * 2 ^ 64 := by omega
    rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]
  have hbase_toNat : (allocaBaseOf lay sp0 i).toNat = sp0.toNat - lay.frameSize + off := by
    rw [hbase, BitVec.toNat_add, hsub_toNat, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff_lt,
        Nat.mod_eq_of_lt (by omega)]
  refine ⟨hpos, ?_⟩
  intro heq
  have hz : (allocaBaseOf lay sp0 i).toNat = 0 := by rw [heq]; rfl
  omega

theorem allocaBaseOf_nonNull_and_align8 {lay : FrameLayout} {sp0 : BitVec 64} {i sz : Nat}
    (hvalid : lay.checkValid = true)
    (halign : lay.allAllocasAligned8 = true)
    (hnonnull : lay.allAllocasNonNull = true)
    (hcap : lay.frameSize + lay.maxCalleeStack ≤ sp0.toNat)
    (hsp_align : sp0.toNat % 16 = 0)
    (hi : lay.allocaSizes[i]? = some sz) :
    0 < sz ∧ allocaBaseOf lay sp0 i ≠ 0#64 ∧ (allocaBaseOf lay sp0 i).toNat % 8 = 0 := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at hvalid
  obtain ⟨⟨hfs_align, _⟩, hpart⟩ := hvalid
  obtain ⟨pre, post, off, hregs, hpos, hle⟩ := allocaSizesAux_getElem?_region hpart hi
  simp only [Nat.zero_add] at hregs
  have hbase := allocaBaseOf_eq_of_region (sp0 := sp0) hregs hpart
  have hmem : FrameRegion.alloca i off sz ∈ lay.regions := by rw [hregs]; simp
  have hoff_al : off % 8 = 0 := by
    unfold FrameLayout.allAllocasAligned8 at halign
    have hm := List.all_eq_true.mp halign (.alloca i off sz) hmem
    simpa using hm
  have hnn_or : 0 < lay.maxCalleeStack ∨ 0 < off := by
    unfold FrameLayout.allAllocasNonNull at hnonnull
    rcases Bool.or_eq_true _ _ |>.mp hnonnull with hmcs | hall
    · exact Or.inl (of_decide_eq_true hmcs)
    · exact Or.inr (of_decide_eq_true (List.all_eq_true.mp hall (.alloca i off sz) hmem))
  have hsp_lt : sp0.toNat < 2 ^ 64 := sp0.isLt
  have hfs_lt : lay.frameSize < 2 ^ 64 := by omega
  have hoff_lt : off < 2 ^ 64 := by omega
  have hsub_toNat : (sp0 - BitVec.ofNat 64 lay.frameSize).toNat = sp0.toNat - lay.frameSize := by
    rw [BitVec.toNat_sub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hfs_lt]
    have heq : 2 ^ 64 - lay.frameSize + sp0.toNat = (sp0.toNat - lay.frameSize) + 1 * 2 ^ 64 := by omega
    rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]
  have hbase_toNat : (allocaBaseOf lay sp0 i).toNat = sp0.toNat - lay.frameSize + off := by
    rw [hbase, BitVec.toNat_add, hsub_toNat, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hoff_lt,
        Nat.mod_eq_of_lt (by omega)]
  refine ⟨hpos, ?_, ?_⟩
  · intro heq
    have hz : (allocaBaseOf lay sp0 i).toNat = 0 := by rw [heq]; rfl
    omega
  · rw [hbase_toNat]; omega

private theorem allocasUninit_va_bounds_all_from {ab : AllocaId → BitVec 64} :
    ∀ (allocas : List Nat) (idx : Nat),
      (∀ (i sz : Nat), allocas[i]? = some sz → 0 < sz) →
      allocasUninit ab allocas idx ⊢
        ⌜∀ (i sz : Nat), allocas[i]? = some sz → (ab (idx + i)).toNat + sz ≤ USER_VA_LIMIT⌝
  | [], _, _ => pure_intro (fun _ _ h => by simp at h)
  | sz0 :: rest, idx, hpos => by
      have h0 : 0 < sz0 := hpos 0 sz0 rfl
      have hrest : ∀ (i sz : Nat), rest[i]? = some sz → 0 < sz := fun i sz hi => hpos (i + 1) sz hi
      have ih := allocasUninit_va_bounds_all_from (ab := ab) rest (idx + 1) hrest
      have h1 := Carbon.ptsToUninit_va_bound (addr := ab idx) h0
      refine Entails.trans (sepConj_mono h1 ih) ?_
      refine pure_sepConj_elim_left fun hb0 => pure_elim fun hbrest => pure_intro ?_
      intro i sz hi
      cases i with
      | zero =>
        simp only [List.getElem?_cons_zero, Option.some.injEq] at hi
        subst hi; simpa using hb0
      | succ i' =>
        have h := hbrest i' sz hi
        have hidx : idx + 1 + i' = idx + (i' + 1) := by omega
        rwa [hidx] at h

/-- Extract upper user-VA non-wraparound bounds for every alloca buffer in `allocasUninit`. -/
theorem allocasUninit_va_bounds_all {ab : AllocaId → BitVec 64} {allocas : List Nat}
    (hpos : ∀ (i sz : Nat), allocas[i]? = some sz → 0 < sz) :
    allocasUninit ab allocas 0 ⊢
      ⌜∀ (i sz : Nat), allocas[i]? = some sz → (ab i).toNat + sz ≤ USER_VA_LIMIT⌝ := by
  simpa only [Nat.zero_add] using allocasUninit_va_bounds_all_from (ab := ab) allocas 0 hpos

/-! ## 3. Private Slot Focus / Update Lemmas -/

/-- Focus a private 64-bit slot inside `framePrivateOwnAux`, returning a hole that accepts any
    updated value `optSv'` for that slot ID. -/
private theorem framePrivateOwnAux_slot_update {pl : LinkPlacement} {frameBase atomBase : BitVec 64} {rb0 : MachineRegs}
    {env : List Val} {nextId : Nat}
    {slotId slotOff : Nat} :
    ∀ {curOff nextA nextS frameSize : Nat} {regs : List FrameRegion}
      {slots : List (Option SymVal)},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      nextS + (FrameLayout.slotMetaAux regs).length ≤ slots.length →
      FrameLayout.findSlotExactAux slotOff 8 regs = some slotId →
      ∃ Hole : SepProp,
        (framePrivateOwnAux pl frameBase rb0 env nextId slots regs atomBase =
          (slotOwn pl rb0 env nextId (frameBase + BitVec.ofNat 64 slotOff) 8 ((slots[slotId]?).join) atomBase ∗ Hole)) ∧
        ∀ (optSv' : Option SymVal),
          (slotOwn pl rb0 env nextId (frameBase + BitVec.ofNat 64 slotOff) 8 optSv' atomBase ∗ Hole) =
          framePrivateOwnAux pl frameBase rb0 env nextId (slots.set slotId optSv') regs atomBase := by
  intro curOff nextA nextS frameSize regs
  induction regs generalizing curOff nextA nextS with
  | nil => intro _ _ _ hfind; simp [FrameLayout.findSlotExactAux] at hfind
  | cons r rest ih =>
    intro slots hchk hlen hfind
    cases r with
    | alloca _ _ _ =>
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      exact ih hchk.2 hlen hfind
    | pad off sz =>
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      obtain ⟨Hole, hf, hu⟩ := ih hchk.2 hlen hfind
      refine ⟨ptsToUninit (frameBase + BitVec.ofNat 64 off) sz ∗ Hole, ?_, ?_⟩
      · dsimp only [framePrivateOwnAux]; rw [hf]; sep_perm
      · intro optSv'; dsimp only [framePrivateOwnAux]; rw [← hu optSv']; sep_perm
    | slot id off w =>
      unfold checkFramePartitionAux at hchk
      simp only [Bool.and_eq_true, beq_iff_eq] at hchk
      obtain ⟨⟨⟨⟨hid, hoff⟩, _⟩, _⟩, hrest⟩ := hchk
      subst hid; subst hoff
      dsimp only [FrameLayout.slotMetaAux, List.length_cons] at hlen
      unfold FrameLayout.findSlotExactAux at hfind
      by_cases hhit : (off == slotOff && w == 8) = true
      · simp only [hhit, ↓reduceIte, Option.some.injEq] at hfind
        subst hfind
        simp only [Bool.and_eq_true, beq_iff_eq] at hhit
        obtain ⟨rfl, rfl⟩ := hhit
        have hrest_eq : ∀ (optSv' : Option SymVal) c a s (rs : List FrameRegion),
            id < s →
            checkFramePartitionAux frameSize c a s rs = true →
            framePrivateOwnAux pl frameBase rb0 env nextId (slots.set id optSv') rs atomBase =
            framePrivateOwnAux pl frameBase rb0 env nextId slots rs atomBase := by
          intro optSv' c a s rs
          induction rs generalizing c a s with
          | nil => intro _ _; rfl
          | cons r' rs' ihr =>
            intro hlt hc; cases r' with
            | alloca _ _ _ =>
              unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true] at hc
              exact ihr _ _ _ hlt hc.2
            | pad _ _ =>
              unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true] at hc
              dsimp only [framePrivateOwnAux]; rw [ihr _ _ _ hlt hc.2]
            | slot id' off' w' =>
              unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true, beq_iff_eq] at hc
              obtain ⟨⟨⟨⟨hid', _⟩, _⟩, _⟩, hc'⟩ := hc
              dsimp only [framePrivateOwnAux]
              rw [List.getElem?_set_ne (by omega), ihr _ _ _ (by omega) hc']
        refine ⟨framePrivateOwnAux pl frameBase rb0 env nextId slots rest atomBase, rfl, fun optSv' => ?_⟩
        dsimp only [framePrivateOwnAux]
        rw [hrest_eq optSv' _ _ _ rest (by omega) hrest]
        have hlt : id < slots.length := by omega
        simp [hlt]
      · have hf : (off == slotOff && w == 8) = false := Bool.eq_false_iff.mpr hhit
        simp only [hf, Bool.false_eq_true, ↓reduceIte] at hfind
        obtain ⟨Hole, hfo, hup⟩ := ih (slots := slots) hrest (by omega) hfind
        have hgt : id < slotId := by
          have hge : ∀ c a s (rs : List FrameRegion),
              checkFramePartitionAux frameSize c a s rs = true →
              FrameLayout.findSlotExactAux slotOff 8 rs = some slotId →
              s ≤ slotId := by
            intro c a s rs
            induction rs generalizing c a s with
            | nil => intro _ hf; simp [FrameLayout.findSlotExactAux] at hf
            | cons r' rs' ihr =>
              intro hc hf; cases r' with
              | alloca _ _ _ =>
                unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true] at hc
                exact ihr _ _ _ hc.2 hf
              | pad _ _ =>
                unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true] at hc
                exact ihr _ _ _ hc.2 hf
              | slot id' off' w' =>
                unfold checkFramePartitionAux at hc; simp only [Bool.and_eq_true, beq_iff_eq] at hc
                obtain ⟨⟨⟨⟨hid', _⟩, _⟩, _⟩, hc'⟩ := hc
                unfold FrameLayout.findSlotExactAux at hf
                split at hf
                · simp only [Option.some.injEq] at hf; omega
                · have := ihr _ _ _ hc' hf; omega
          have := hge _ _ _ rest hrest hfind; omega
        refine ⟨slotOwn pl rb0 env nextId (frameBase + BitVec.ofNat 64 off) w ((slots[id]?).join) atomBase ∗ Hole, ?_, ?_⟩
        · dsimp only [framePrivateOwnAux]; rw [hfo]; sep_perm
        · intro optSv'
          dsimp only [framePrivateOwnAux]
          rw [List.getElem?_set_ne (by omega), ← hup optSv']
          sep_perm

theorem findSlotExactAux_lt_numSlots {frameSize : Nat} :
    ∀ {curOff nextA nextS slotOff w slotId : Nat} {regs : List FrameRegion},
      checkFramePartitionAux frameSize curOff nextA nextS regs = true →
      FrameLayout.findSlotExactAux slotOff w regs = some slotId →
      slotId < nextS + (FrameLayout.slotMetaAux regs).length
  | _, _, _, _, _, _, [], _, hfind => by simp [FrameLayout.findSlotExactAux] at hfind
  | curOff, nextA, nextS, slotOff, w, slotId, .alloca _ _ _ :: rest, hchk, hfind => by
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      unfold FrameLayout.findSlotExactAux at hfind
      exact findSlotExactAux_lt_numSlots (regs := rest) hchk.2 hfind
  | curOff, nextA, nextS, slotOff, w, slotId, .pad _ _ :: rest, hchk, hfind => by
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true] at hchk
      unfold FrameLayout.findSlotExactAux at hfind
      exact findSlotExactAux_lt_numSlots (regs := rest) hchk.2 hfind
  | curOff, nextA, nextS, slotOff, w, slotId, .slot id off sw :: rest, hchk, hfind => by
      unfold checkFramePartitionAux at hchk; simp only [Bool.and_eq_true, beq_iff_eq] at hchk
      obtain ⟨⟨⟨⟨hid, _⟩, _⟩, _⟩, hrest⟩ := hchk
      unfold FrameLayout.findSlotExactAux at hfind
      dsimp only [FrameLayout.slotMetaAux, List.length_cons]
      split at hfind
      · simp only [Option.some.injEq] at hfind; omega
      · have := findSlotExactAux_lt_numSlots hrest hfind; omega

/-- Focus and update a 64-bit private slot in `framePrivateOwn` (`slots.length = lay.numSlots`). -/
theorem framePrivateOwn_slot_update {pl : LinkPlacement} {lay : FrameLayout} {rb0 : MachineRegs}
    {env : List Val} {nextId slotId slotOff : Nat} {slots : List (Option SymVal)} {atomBase : BitVec 64}
    (hvalid : lay.checkValid = true)
    (hlen : slots.length = lay.numSlots)
    (hfind : lay.findSlotExact slotOff 8 = some slotId) :
    slotId < lay.numSlots ∧
    ∃ Hole : SepProp,
      (framePrivateOwn pl lay rb0 env nextId slots atomBase =
        (slotOwn pl rb0 env nextId
          ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff)
          8 ((slots[slotId]?).join) atomBase ∗ Hole)) ∧
      ∀ (optSv' : Option SymVal),
        (slotOwn pl rb0 env nextId
          ((rb0.sp - BitVec.ofNat 64 lay.frameSize) + BitVec.ofNat 64 slotOff)
          8 optSv' atomBase ∗ Hole) =
        framePrivateOwn pl lay rb0 env nextId (slots.set slotId optSv') atomBase := by
  unfold FrameLayout.checkValid at hvalid
  simp only [Bool.and_eq_true] at hvalid
  have hlt : slotId < lay.numSlots := by
    have := findSlotExactAux_lt_numSlots hvalid.2 hfind
    simpa [FrameLayout.numSlots, FrameLayout.slotMeta] using this
  have hlen' : 0 + (FrameLayout.slotMetaAux lay.regions).length ≤ slots.length := by
    simpa [FrameLayout.numSlots, FrameLayout.slotMeta] using Nat.le_of_eq hlen.symm
  exact ⟨hlt, framePrivateOwnAux_slot_update hvalid.2 hlen' hfind⟩

/-! ## 4. Function-Level Lifter State Relation (`FnStateRel`) & `CalleeAbiEnv` -/

/-- State relation connecting `FnLiftState`, De Bruijn `env`, and live `MachineRegs` `rb`. -/
structure FnStateRel (pl : LinkPlacement) (lay : FrameLayout) (rb0 : MachineRegs)
    (st : FnLiftState) (env : List Val) (rb : MachineRegs) (atomBase : BitVec 64 := 0#64) : Prop where
  depth : st.gpr.HasDepth 5
  vdepth : st.vreg.HasDepth 5
  slots_len : st.slots.length = lay.numSlots
  len_eq : env.length = st.nextId
  sp_bound : lay.frameSize ≤ rb0.sp.toNat
  sp_align : rb0.sp.toNat % 16 = 0
  sp_eq : rb.sp = rb0.sp + BitVec.ofInt 64 st.spOff
  sp_range : -(Int.ofNat lay.frameSize) ≤ st.spOff ∧ st.spOff ≤ 0
  sp_off_align : st.spOff % 16 = 0
  d_saved : SimdCalleePreservedMask st.dSaved rb0 rb
  gpr_ok : ∀ (idx : BitVec 5) (sv : SymVal), idx.toNat < 31 →
    st.gpr.get idx.toNat = some sv →
    symValWf st.nextId sv ∧ symValDenotes64 pl rb0 env st.nextId sv (rb.readReg64 (.gpr idx)) atomBase
  vreg_ok : ∀ (idx : BitVec 5) (id : Nat),
    st.vreg.get idx.toNat = some id →
    id < st.nextId ∧ envGet env (toDeBruijn st.nextId id) = .v128 (rb.readVReg128 idx)
  slots_wf : ∀ (id : Nat) (sv : SymVal),
    (st.slots[id]?).join = some sv → symValWf st.nextId sv
  flags_ok : ∀ (id : Nat), st.flags = some id →
    id < st.nextId ∧ envGet env (toDeBruijn st.nextId id) = .flags rb.pstate

/-- Agreement between `x0 .. x(n-1)` and a list of `.i64` `Val`s at a call site. -/
@[expose] def valsMatchCallArgs (rb : MachineRegs) : Nat → Nat → List Val → Prop
  | _, 0, [] => True
  | i, n + 1, .i64 v :: rest =>
      rb.readReg64 (.gpr (BitVec.ofNat 5 i)) = v ∧ valsMatchCallArgs rb (i + 1) n rest
  | _, _, _ => False

/-- Agreement between `x8` followed by `x0 .. x(argCount-1)` and a list of `.i64` `Val`s
    at an indirect-result (`sret`) call site. -/
@[expose] def valsMatchCallArgsSret (rb : MachineRegs) (argCount : Nat) (argVals : List Val) : Prop :=
  ∃ rest, argVals = .i64 rb.x8 :: rest ∧ valsMatchCallArgs rb 0 argCount rest

/-- Dispatch call-argument agreement between standard (`x0..x(n-1)`) and `sret` (`x8 :: x0..x(n-1)`). -/
@[expose] def valsMatchCallArgsBy (isSret : Bool) (rb : MachineRegs) (argCount : Nat)
    (argVals : List Val) : Prop :=
  if isSret then valsMatchCallArgsSret rb argCount argVals
  else valsMatchCallArgs rb 0 argCount argVals

/-- Read `retCount` (0, 1, or 2) `.i64` return values from `rb'`. -/
@[expose] def readCallRetVals (rb' : MachineRegs) : Nat → List Val
  | 0 => []
  | 1 => [.i64 rb'.x0]
  | 2 => [.i64 rb'.x0, .i64 rb'.x1]
  | _ => []

theorem valsMatchCallArgs_0 {rb : MachineRegs} {args : List Val}
    (h : valsMatchCallArgs rb 0 0 args) : args = [] := by
  cases args with
  | nil => rfl
  | cons _ _ => cases h

theorem valsMatchCallArgs_1 {rb : MachineRegs} {args : List Val}
    (h : valsMatchCallArgs rb 0 1 args) : args = [.i64 rb.x0] := by
  rcases args with _ | ⟨a0, r1⟩
  · cases h
  · cases a0 with
    | i32 _ | v128 _ | flags _ => cases h
    | i64 v0 =>
      rcases h with ⟨h0, h1⟩
      rcases r1 with _ | _
      · have e0 : rb.x0 = v0 := h0; subst e0; rfl
      · cases h1

theorem valsMatchCallArgs_2 {rb : MachineRegs} {args : List Val}
    (h : valsMatchCallArgs rb 0 2 args) : args = [.i64 rb.x0, .i64 rb.x1] := by
  rcases args with _ | ⟨a0, r1⟩
  · cases h
  · cases a0 with
    | i32 _ | v128 _ | flags _ => cases h
    | i64 v0 =>
      rcases h with ⟨h0, h1⟩
      rcases r1 with _ | ⟨a1, r2⟩
      · cases h1
      · cases a1 with
        | i32 _ | v128 _ | flags _ => cases h1
        | i64 v1 =>
          rcases h1 with ⟨h1, h2⟩
          rcases r2 with _ | _
          · have e0 : rb.x0 = v0 := h0; have e1 : rb.x1 = v1 := h1; subst e0; subst e1; rfl
          · cases h2

theorem valsMatchCallArgs_3 {rb : MachineRegs} {args : List Val}
    (h : valsMatchCallArgs rb 0 3 args) : args = [.i64 rb.x0, .i64 rb.x1, .i64 rb.x2] := by
  rcases args with _ | ⟨a0, r1⟩
  · cases h
  · cases a0 with
    | i32 _ | v128 _ | flags _ => cases h
    | i64 v0 =>
      rcases h with ⟨h0, h1⟩
      rcases r1 with _ | ⟨a1, r2⟩
      · cases h1
      · cases a1 with
        | i32 _ | v128 _ | flags _ => cases h1
        | i64 v1 =>
          rcases h1 with ⟨h1, h2⟩
          rcases r2 with _ | ⟨a2, r3⟩
          · cases h2
          · cases a2 with
            | i32 _ | v128 _ | flags _ => cases h2
            | i64 v2 =>
              rcases h2 with ⟨h2, h3⟩
              rcases r3 with _ | _
              · have e0 : rb.x0 = v0 := h0; have e1 : rb.x1 = v1 := h1; have e2 : rb.x2 = v2 := h2
                subst e0; subst e1; subst e2; rfl
              · cases h3

theorem valsMatchCallArgs_4 {rb : MachineRegs} {args : List Val}
    (h : valsMatchCallArgs rb 0 4 args) :
    args = [.i64 rb.x0, .i64 rb.x1, .i64 rb.x2, .i64 rb.x3] := by
  rcases args with _ | ⟨a0, r1⟩
  · cases h
  · cases a0 with
    | i32 _ | v128 _ | flags _ => cases h
    | i64 v0 =>
      rcases h with ⟨h0, h1⟩
      rcases r1 with _ | ⟨a1, r2⟩
      · cases h1
      · cases a1 with
        | i32 _ | v128 _ | flags _ => cases h1
        | i64 v1 =>
          rcases h1 with ⟨h1, h2⟩
          rcases r2 with _ | ⟨a2, r3⟩
          · cases h2
          · cases a2 with
            | i32 _ | v128 _ | flags _ => cases h2
            | i64 v2 =>
              rcases h2 with ⟨h2, h3⟩
              rcases r3 with _ | ⟨a3, r4⟩
              · cases h3
              · cases a3 with
                | i32 _ | v128 _ | flags _ => cases h3
                | i64 v3 =>
                  rcases h3 with ⟨h3, h4⟩
                  rcases r4 with _ | _
                  · have e0 : rb.x0 = v0 := h0; have e1 : rb.x1 = v1 := h1
                    have e2 : rb.x2 = v2 := h2; have e3 : rb.x3 = v3 := h3
                    subst e0; subst e1; subst e2; subst e3; rfl
                  · cases h4

/-- Callee and symbol-address bridge tying `LowIR` `CalleeEnv.hasCall` / `CalleeEnv.symAddr`
    to `Carbon.AbiCallOk` and `LinkPlacement.targetBase` for every relocated site in `atom`. -/
structure CalleeAbiEnv (onExit : ProcessOutcome → Prop) (atom : CodeAtom) (pl : LinkPlacement)
    (ctx : SepProp) (maxCalleeStack : Nat) (symSigs : List (TargetRef × Nat × Nat))
    (callees : CalleeEnv) (sretSyms : List SymId := []) (flavor : AbiFlavor := .sysv) : Prop where
  call26_ok : ∀ (off : Nat) (symId : SymId) (sigTarget target : TargetRef) (addend : Int)
      (argCount retCount : Nat) (irSpec : IRCallSpec),
      callees.hasCall symId irSpec →
      symSigs[symId]? = some (sigTarget, argCount, retCount) →
      effectiveCallTarget target addend = sigTarget →
      validCallAddend target addend = true →
      (∃ r, relocSiteAt atom.relocs off = some r ∧
        (r.kind = .call26 ∨ r.kind = .jump26) ∧ r.addend = addend ∧ r.target = target) →
      argCount ≤ 8 → retCount ≤ 2 →
      pl.isUndefWeakTarget target = false ∧
      ∃ abiSpec : AbiSpec,
        abiSpec.FrameX30 ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧
        AbiCallOk onExit (pl.callTargetAddend atom.id off target addend) ctx abiSpec flavor ∧
        (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
        (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          CalleeSavedPreservedFor flavor rb rb' →
          abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))
  symAddr_ok : ∀ (symId : SymId) (target : TargetRef) (argCount retCount : Nat),
      symSigs[symId]? = some (target, argCount, retCount) →
      callees.symAddr symId = pl.targetBase target
  selfCall_ok : ∀ (off : Nat) (symId : SymId) (argCount retCount : Nat)
      (irSpec : IRCallSpec),
      callees.hasCall symId irSpec →
      symSigs[symId]? = some (.atom atom.id 0, argCount, retCount) →
      relocSiteAt atom.relocs off = none →
      argCount ≤ 8 → retCount ≤ 2 →
      ∃ abiSpec : AbiSpec,
        abiSpec.FrameX30 ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧
        AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor ∧
        (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
        (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          CalleeSavedPreservedFor flavor rb rb' →
          abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))

/-- Tail-call-aware variant of `CalleeAbiEnv`: non-tail `.call26` / `.selfCall` sites require
    `abiSpec.stackNeed ≤ maxCalleeStack` (caller's frame is still allocated), while `.jump26` tail
    calls execute after freeing `frameSize` and only require `abiSpec.stackNeed ≤ tailMaxCalleeStack`
    (instantiated at `frameSize + maxCalleeStack` in `liftFnAtom_sound_tail`). -/
structure CalleeAbiEnvTail (onExit : ProcessOutcome → Prop) (atom : CodeAtom) (pl : LinkPlacement)
    (ctx : SepProp) (maxCalleeStack tailMaxCalleeStack : Nat)
    (symSigs : List (TargetRef × Nat × Nat))
    (callees : CalleeEnv) (sretSyms : List SymId := []) (flavor : AbiFlavor := .sysv) : Prop where
  call26_ok : ∀ (off : Nat) (symId : SymId) (sigTarget target : TargetRef) (addend : Int)
      (argCount retCount : Nat) (irSpec : IRCallSpec),
      callees.hasCall symId irSpec →
      symSigs[symId]? = some (sigTarget, argCount, retCount) →
      effectiveCallTarget target addend = sigTarget →
      validCallAddend target addend = true →
      (∃ r, relocSiteAt atom.relocs off = some r ∧
        r.kind = .call26 ∧ r.addend = addend ∧ r.target = target) →
      argCount ≤ 8 → retCount ≤ 2 →
      pl.isUndefWeakTarget target = false ∧
      ∃ abiSpec : AbiSpec,
        abiSpec.FrameX30 ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧
        AbiCallOk onExit (pl.callTargetAddend atom.id off target addend) ctx abiSpec flavor ∧
        (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
        (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          CalleeSavedPreservedFor flavor rb rb' →
          abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))
  jump26_ok : ∀ (off : Nat) (symId : SymId) (sigTarget target : TargetRef) (addend : Int)
      (argCount retCount : Nat) (irSpec : IRCallSpec),
      callees.hasCall symId irSpec →
      symSigs[symId]? = some (sigTarget, argCount, retCount) →
      effectiveCallTarget target addend = sigTarget →
      validCallAddend target addend = true →
      (∃ r, relocSiteAt atom.relocs off = some r ∧
        r.kind = .jump26 ∧ r.addend = addend ∧ r.target = target) →
      argCount ≤ 8 → retCount ≤ 2 →
      pl.isUndefWeakTarget target = false ∧
      ∃ abiSpec : AbiSpec,
        abiSpec.FrameX30 ∧
        abiSpec.stackNeed ≤ tailMaxCalleeStack ∧
        AbiCallOk onExit (pl.callTargetAddend atom.id off target addend) ctx abiSpec flavor ∧
        (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
        (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          CalleeSavedPreservedFor flavor rb rb' →
          abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))
  symAddr_ok : ∀ (symId : SymId) (target : TargetRef) (argCount retCount : Nat),
      symSigs[symId]? = some (target, argCount, retCount) →
      callees.symAddr symId = pl.targetBase target
  selfCall_ok : ∀ (off : Nat) (symId : SymId) (argCount retCount : Nat)
      (irSpec : IRCallSpec),
      callees.hasCall symId irSpec →
      symSigs[symId]? = some (.atom atom.id 0, argCount, retCount) →
      relocSiteAt atom.relocs off = none →
      off % 4 = 0 → off + 4 ≤ atom.bytes.length →
      (∃ imm, Arm64.decode (word32OfBytesLE atom.bytes off) = some (.bl imm)) →
      argCount ≤ 8 → retCount ≤ 2 →
      ∃ abiSpec : AbiSpec,
        abiSpec.FrameX30 ∧
        abiSpec.stackNeed ≤ maxCalleeStack ∧
        AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor ∧
        (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
        (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          CalleeSavedPreservedFor flavor rb rb' →
          abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))
  selfTailCall_ok : ∀ (off : Nat) (symId : SymId) (argCount retCount : Nat)
      (irSpec : IRCallSpec),
      callees.hasCall symId irSpec →
      symSigs[symId]? = some (.atom atom.id 0, argCount, retCount) →
      relocSiteAt atom.relocs off = none →
      argCount ≤ 8 → retCount ≤ 2 →
      ∃ abiSpec : AbiSpec,
        abiSpec.FrameX30 ∧
        abiSpec.stackNeed ≤ tailMaxCalleeStack ∧
        AbiCallOk onExit (pl.atomAddr atom.id) ctx abiSpec flavor ∧
        (∀ rb argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
        (∀ rb rb' argVals, valsMatchCallArgsBy (sretSyms.contains symId) rb argCount argVals →
          CalleeSavedPreservedFor flavor rb rb' →
          abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))

/-- Lift a uniform `CalleeAbiEnv` into `CalleeAbiEnvTail` whenever `maxCalleeStack ≤ tailMaxCalleeStack`. -/
theorem CalleeAbiEnv.toTail {onExit : ProcessOutcome → Prop} {atom : CodeAtom}
    {pl : LinkPlacement} {ctx : SepProp} {maxCalleeStack tailMaxCalleeStack : Nat}
    {symSigs : List (TargetRef × Nat × Nat)} {callees : CalleeEnv}
    {sretSyms : List SymId} {flavor : AbiFlavor}
    (hle : maxCalleeStack ≤ tailMaxCalleeStack)
    (h : CalleeAbiEnv onExit atom pl ctx maxCalleeStack symSigs callees sretSyms flavor) :
    CalleeAbiEnvTail onExit atom pl ctx maxCalleeStack tailMaxCalleeStack symSigs callees sretSyms flavor :=
  { call26_ok := fun off symId sigTarget target addend argCount retCount irSpec hcall hsig heff hv hrel harg hret => by
      rcases hrel with ⟨r, hr, hk, ha, ht⟩
      exact h.call26_ok off symId sigTarget target addend argCount retCount irSpec hcall hsig heff hv ⟨r, hr, Or.inl hk, ha, ht⟩ harg hret
    jump26_ok := fun off symId sigTarget target addend argCount retCount irSpec hcall hsig heff hv hrel harg hret => by
      rcases hrel with ⟨r, hr, hk, ha, ht⟩
      obtain ⟨hndef, abiSpec, hx30, hneed, hok, hpre, hpost⟩ :=
        h.call26_ok off symId sigTarget target addend argCount retCount irSpec hcall hsig heff hv ⟨r, hr, Or.inr hk, ha, ht⟩ harg hret
      exact ⟨hndef, abiSpec, hx30, Nat.le_trans hneed hle, hok, hpre, hpost⟩
    symAddr_ok := h.symAddr_ok
    selfCall_ok := fun off symId argCount retCount irSpec hcall hsig hnone _ _ _ harg hret =>
      h.selfCall_ok off symId argCount retCount irSpec hcall hsig hnone harg hret
    selfTailCall_ok := fun off symId argCount retCount irSpec hcall hsig hnone harg hret => by
      obtain ⟨abiSpec, hx30, hneed, hok, hpre, hpost⟩ :=
        h.selfCall_ok off symId argCount retCount irSpec hcall hsig hnone harg hret
      exact ⟨abiSpec, hx30, Nat.le_trans hneed hle, hok, hpre, hpost⟩ }

/-- Indirect-callee bridge tying `CalleeEnv.hasCallAddr` to `Carbon.AbiCallOk`
    for `BLR` (`Op.callIndirect`) and indirect tail `BR` (`Term.tailCallIndirect`) sites. -/
@[expose] def CalleeAddrOk (onExit : ProcessOutcome → Prop) (ctx : SepProp)
    (maxCalleeStack : Nat) (hasCallAddr : BitVec 64 → IRCallSpec → Prop)
    (flavor : AbiFlavor := .sysv) : Prop :=
  ∀ (target : BitVec 64) (argCount retCount : Nat) (irSpec : IRCallSpec),
    hasCallAddr target irSpec →
    argCount ≤ 8 → retCount ≤ 2 →
    ∃ abiSpec : AbiSpec,
      abiSpec.FrameX30 ∧
      abiSpec.stackNeed ≤ maxCalleeStack ∧
      AbiCallOk onExit target ctx abiSpec flavor ∧
      (∀ rb argVals, valsMatchCallArgs rb 0 argCount argVals →
        irSpec.pre argVals ⊢ abiSpec.pre rb) ∧
      (∀ rb rb' argVals, valsMatchCallArgs rb 0 argCount argVals →
        CalleeSavedPreservedFor flavor rb rb' →
        abiSpec.post rb rb' ⊢ irSpec.post argVals (readCallRetVals rb' retCount))

/-- Frozen-GOT precondition for functions using GOT-slot relocations: `ctx` entails
    `GotSlotFrozen pl t` for every GOT target referenced in `m`. -/
@[expose] def GotSlotsOk (m : FnMachCFG) (pl : LinkPlacement) (ctx : SepProp) : Prop :=
  ∀ t ∈ m.gotTargets, ctx ⊢ GotSlotFrozen pl t

theorem gotSlotsOk_of_noGot {m : FnMachCFG} {pl : LinkPlacement} {ctx : SepProp}
    (h : m.hasGotRelocs = false) : GotSlotsOk m pl ctx := by
  intro t ht
  unfold FnMachCFG.hasGotRelocs at h
  cases hts : m.gotTargets with
  | nil => rw [hts] at ht; cases ht
  | cons _ _ => rw [hts] at h; simp at h

private theorem mem_fnMachInstsGotTargets_of_mem {insts : List FnMachInst} {mi : FnMachInst}
    {t : TargetRef} (hmem : mi ∈ insts) (hgot : mi.reloc.gotTarget? = some t) :
    t ∈ fnMachInstsGotTargets insts := by
  induction insts with
  | nil => cases hmem
  | cons hd tl ih =>
    unfold fnMachInstsGotTargets
    rcases List.mem_cons.mp hmem with rfl | htl
    · rw [hgot]; exact List.mem_cons_self ..
    · cases hd.reloc.gotTarget? with
      | none => exact ih htl
      | some _ => exact List.mem_cons_of_mem _ (ih htl)

theorem gotSlotsOk_of_mem_block_inst {m : FnMachCFG} {pl : LinkPlacement} {ctx : SepProp}
    {mb : FnMachBlock} {mi : FnMachInst} {t : TargetRef}
    (hgot : GotSlotsOk m pl ctx)
    (hmb : mb ∈ m.blocks)
    (hmi : mi ∈ mb.insts)
    (ht : mi.reloc.gotTarget? = some t) :
    ctx ⊢ GotSlotFrozen pl t := by
  apply hgot t
  unfold FnMachCFG.gotTargets
  refine List.mem_flatMap.mpr ⟨mb, hmb, ?_⟩
  unfold FnMachBlock.gotTargets
  exact List.mem_append_left _ (mem_fnMachInstsGotTargets_of_mem hmi ht)

end VDec.Lift
