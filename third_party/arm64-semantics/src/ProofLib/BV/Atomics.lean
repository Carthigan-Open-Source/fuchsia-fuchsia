/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.MemEval
public import ProofLib.Logic.Syscalls

/-!
# Pure Atomic RMW & Exclusive-Store Evaluators & Slice Steppers (`ProofLib.BV.Atomics`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` / `Model` imports).
- **Purpose**: Reflection-friendly total pure evaluators (`checkAtomicAligned`, `evalMemRmwAddr?`,
  `evalMemRmwFinish?`, `evalStxrBytes`) for LSE atomic read-modify-write instructions (`CAS*`,
  `SWP*`, `LDADD*`, `LDCLR*`, `LDEOR*`, `LDSET*`, `LDSMAX*`, `LDSMIN*`, `LDUMAX*`, `LDUMIN*`) and
  load-exclusive / store-exclusive (`STXR*`, `STLXR*`) loops with `exclFuel`, paired with exact and
  in-place byte-subslice `Reaches` steppers in persistent code contexts.
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64
open Arm64.Process

/-! ## Pure Alignment Check & Two-Phase Atomic RMW Evaluator -/

/-- Architectural SP-alignment and natural-alignment guard required by atomic memory instructions
    (`CAS*`, `SWP*`/`LD<op>*`, and `STXR*`/`STLXR*`) on `rb : MachineRegs`. -/
def checkAtomicAligned (inst : Instr) (rb : MachineRegs) : Bool :=
  match inst with
  | .cas sz _ _ _ rn _          => checkRegSPAlignedPure rb rn && sz.isAligned (rb.readReg64 rn)
  | .atomicRmw _ sz _ _ _ rn _  => checkRegSPAlignedPure rb rn && sz.isAligned (rb.readReg64 rn)
  | .stxr sz _ _ rn _           => checkRegSPAlignedPure rb rn && sz.isAligned (rb.readReg64 rn)
  | _                           => true

/-- Phase 1 of pure deterministic atomic RMW evaluation: returns `some (effAddr, width)` when
    `inst` is `CAS*` or `atomicRmw` (`SWP*`, `LD<op>*`, `ST<op>*`), or `none` otherwise. -/
def evalMemRmwAddr? (inst : Instr) (rb : MachineRegs) : Option (BitVec 64 × Nat) :=
  match inst with
  | .cas sz _acq _rel _rs rn _rt          => some (rb.readReg64 rn, sz.bytes)
  | .atomicRmw _op sz _acq _rel _rs rn _rt => some (rb.readReg64 rn, sz.bytes)
  | _                                      => none

/-- Expected comparison value in `CAS*` truncated/zero-extended to `sz`. -/
def casExpectedPure (sz : MemWidth) (rsv : BitVec 64) : BitVec 64 :=
  match sz with
  | .B8  => (rsv.truncate 8).zeroExtend 64
  | .H16 => (rsv.truncate 16).zeroExtend 64
  | .W32 => (rsv.truncate 32).zeroExtend 64
  | .X64 => rsv

/-- Phase 2 of pure deterministic atomic RMW evaluation: given the `width`-byte slice `oldBs`
    currently stored at `effAddr`, computes `some (newBs, nextPc, rb')`. -/
def evalMemRmwFinish? (pc : BitVec 64) (inst : Instr) (rb : MachineRegs)
    (oldBs : List (BitVec 8)) : Option (List (BitVec 8) × BitVec 64 × MachineRegs) :=
  match inst with
  | .cas sz _acq _rel rs _rn rt =>
    let w : Width := match sz with | .X64 => .W64 | _ => .W32
    let old := decodeMemSizedPure sz false oldBs 0
    let expected := casExpectedPure sz (rb.readReg64 rs)
    let newBs := if old == expected then encodeMemSizedPure sz (rb.readReg64 rt) else oldBs
    some (newBs, pc + 4#64, rb.writeReg w rs old)
  | .atomicRmw op sz _acq _rel rs _rn rt =>
    let w : Width := match sz with | .X64 => .W64 | _ => .W32
    let old := decodeMemSizedPure sz false oldBs 0
    let newVal := evalAtomicOp op sz old (rb.readReg64 rs)
    let newBs := encodeMemSizedPure sz newVal
    some (newBs, pc + 4#64, rb.writeReg w rt old)
  | _ => none

/-- Little-endian byte payload written by `STXR*` / `STLXR*` on success (`Ws = 0`). -/
def evalStxrBytes (sz : MemWidth) (rt : Reg) (rb : MachineRegs) : List (BitVec 8) :=
  encodeMemSizedPure sz (rb.readReg64 rt)

@[simp]
theorem length_evalStxrBytes (sz : MemWidth) (rt : Reg) (rb : MachineRegs) :
    (evalStxrBytes sz rt rb).length = sz.bytes :=
  length_encodeMemSizedPure sz (rb.readReg64 rt)

/-! ## Soundness of `evalMemRmwAddr?` + `evalMemRmwFinish?` -/

private theorem state_writeReg_status_atom (s : State) (w : Width) (r : Reg) (v : BitVec 64) :
    (s.writeReg w r v).status = s.status := by
  cases w <;> cases r <;> rfl
private theorem state_writeReg_mem_atom (s : State) (w : Width) (r : Reg) (v : BitVec 64) :
    (s.writeReg w r v).mem = s.mem := by
  cases w <;> cases r <;> rfl
private theorem state_writeReg_pc_atom (s : State) (w : Width) (r : Reg) (v : BitVec 64) :
    (s.writeReg w r v).pc = s.pc := by
  cases w <;> cases r <;> rfl
private theorem state_writeReg_tpidr_atom (s : State) (w : Width) (r : Reg) (v : BitVec 64) :
    (s.writeReg w r v).tpidrEl0 = s.tpidrEl0 := by
  cases w <;> cases r <;> rfl
private theorem state_writeReg_excl_atom (s : State) (w : Width) (r : Reg) (v : BitVec 64) :
    (s.writeReg w r v).exclFails = s.exclFails := by
  cases w <;> cases r <;> rfl
private theorem ofState_advancePC_atom (s : State) :
    MachineRegs.ofState s.advancePC = MachineRegs.ofState s := rfl
private theorem ofState_setMem_atom (s : State) (m : Memory) :
    MachineRegs.ofState (s.setMem m) = MachineRegs.ofState s := rfl

/-- `evalMemRmwFinish?` preserves slice byte-length (`newBs.length = oldBs.length`) and advances
    `pc` to `pc + 4#64`. -/
theorem evalMemRmw_length_and_pc {pc nextPc addr : BitVec 64} {inst : Instr}
    {rb rb' : MachineRegs} {oldBs newBs : List (BitVec 8)} {width : Nat}
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (hlen : oldBs.length = width)
    (hfin : evalMemRmwFinish? pc inst rb oldBs = some (newBs, nextPc, rb')) :
    oldBs.length = newBs.length ∧ nextPc = pc + 4#64 := by
  cases inst with
  | cas sz _acq _rel rs rn rt =>
    injection had with hp; rcases hp with ⟨_, rfl⟩
    injection hfin with hq; rcases hq with ⟨rfl, rfl, _⟩
    refine ⟨?_, rfl⟩
    split
    · rw [length_encodeMemSizedPure, hlen]
    · rfl
  | atomicRmw op sz _acq _rel rs rn rt =>
    injection had with hp; rcases hp with ⟨_, rfl⟩
    injection hfin with hq; rcases hq with ⟨rfl, rfl, _⟩
    exact ⟨by rw [length_encodeMemSizedPure, hlen], rfl⟩
  | _ => cases had

/-- Master soundness theorem for `evalMemRmwAddr?` + `evalMemRmwFinish?`, matching the `heval`
    premise of `Reaches.step_mem_rmw_ptsTo`. -/
theorem evalMemRmw_sound {pc addr : BitVec 64} {inst : Instr}
    {rb rb' : MachineRegs} {oldBs newBs : List (BitVec 8)} {width : Nat}
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (hlen : oldBs.length = width)
    (hfin : evalMemRmwFinish? pc inst rb oldBs = some (newBs, pc + 4#64, rb')) :
    ∀ s : State,
      s.status = .Running →
      s.pc = pc →
      MachineRegs.ofState s = rb →
      s.mem.canRead addr oldBs.length = true →
      s.mem.canWrite addr oldBs.length = true →
      (∀ (i : Nat) (hi : i < oldBs.length), s.mem.read8 (addr + BitVec.ofNat 64 i) = oldBs[i]'hi) →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = pc + 4#64 ∧
      MachineRegs.ofState s' = rb' ∧
      ((s'.mem = s.mem ∧ newBs = oldBs) ∨ s'.mem = s.mem.writeBytes addr newBs) ∧
      s'.tpidrEl0 = s.tpidrEl0 ∧
      s'.brkStart = s.brkStart ∧
      s'.brk = s.brk ∧
      s'.physMemAvail = s.physMemAvail ∧
      s'.fs = s.fs ∧
      s'.trace = s.trace ∧
      s'.sigActions = s.sigActions ∧
      s'.sigAltStack = s.sigAltStack ∧
      s'.sigMask = s.sigMask ∧
      s'.sigPending = s.sigPending ∧
      s'.exclFails = s.exclFails := by
  intro s hrun hpc hrb hcanR hcanW hread8
  subst hrb
  cases inst with
  | cas sz _acq _rel rs rn rt =>
    injection had with hp
    have had1 := congrArg Prod.fst hp
    have had2 := congrArg Prod.snd hp
    dsimp only at had1 had2
    subst had1; subst had2
    injection hfin with hq
    have hnewBs := congrArg Prod.fst hq
    have hrb' := congrArg (fun p => p.2.2) hq
    dsimp only at hnewBs hrb'
    subst hrb'
    have hal_pair : checkRegSPAligned s rn = true ∧ sz.isAligned (s.readReg64 rn) = true := by
      simpa [checkAtomicAligned, Bool.and_eq_true] using hal
    have hcanR' : s.mem.canRead (s.readReg64 rn) sz.bytes = true := by
      simpa [hlen] using hcanR
    have hcanW' : s.mem.canWrite (s.readReg64 rn) sz.bytes = true := by
      simpa [hlen] using hcanW
    have hread8' : ∀ (i : Nat) (hi : i < oldBs.length),
        s.mem.read8 (s.readReg64 rn + BitVec.ofNat 64 i) = oldBs[i]'hi := fun i hi => by
      simpa [MachineRegs.readReg64_ofState] using hread8 i hi
    have hread : s.mem.readSized sz false (s.readReg64 rn) = decodeMemSizedPure sz false oldBs 0 :=
      mem_readSized_zero s.mem (s.readReg64 rn) oldBs hread8' sz false (by omega)
    cases sz <;> (
      dsimp only [CpuProgram.evalInst, execInstWithSvc, casExpectedPure] at hnewBs ⊢
      rw [hal_pair.1, hal_pair.2, hcanR', hcanW']
      simp only [Bool.not_true, Bool.and_self, Bool.false_eq_true, ↓reduceIte]
      rw [hread]
      simp only [mem_writeSized_eq_writeBytes, MachineRegs.readReg64_ofState] at hnewBs ⊢
      split at hnewBs
      · rename_i hcmp
        subst hnewBs
        simp only [hcmp, ↓reduceIte]
        refine ⟨?_, ?_, ?_, Or.inr ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
        · dsimp only [CpuState.advancePC, CpuState.setPC]; rw [state_writeReg_status_atom]; exact hrun
        · dsimp only [CpuState.advancePC, CpuState.setPC]; rw [state_writeReg_pc_atom]; exact congrArg (· + 4#64) hpc
        · rw [ofState_advancePC_atom, MachineRegs.ofState_writeReg, ofState_setMem_atom]
        · dsimp only [CpuState.advancePC, CpuState.setPC]; rw [state_writeReg_mem_atom]; rfl
        · dsimp only [CpuState.advancePC, CpuState.setPC]; exact state_writeReg_tpidr_atom _ _ _ _
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · dsimp only [CpuState.advancePC, CpuState.setPC]; exact state_writeReg_excl_atom _ _ _ _
      · rename_i hcmp
        subst hnewBs
        have hcmpF : _ = false := Bool.eq_false_iff.mpr hcmp
        simp only [hcmpF, Bool.false_eq_true, ↓reduceIte]
        refine ⟨?_, ?_, ?_, Or.inl ⟨?_, trivial⟩, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
        · dsimp only [CpuState.advancePC, CpuState.setPC]; rw [state_writeReg_status_atom]; exact hrun
        · dsimp only [CpuState.advancePC, CpuState.setPC]; rw [state_writeReg_pc_atom]; exact congrArg (· + 4#64) hpc
        · rw [ofState_advancePC_atom, MachineRegs.ofState_writeReg]
        · dsimp only [CpuState.advancePC, CpuState.setPC]; exact state_writeReg_mem_atom _ _ _ _
        · dsimp only [CpuState.advancePC, CpuState.setPC]; exact state_writeReg_tpidr_atom _ _ _ _
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · rfl
        · dsimp only [CpuState.advancePC, CpuState.setPC]; exact state_writeReg_excl_atom _ _ _ _)
  | atomicRmw op sz _acq _rel rs rn rt =>
    injection had with hp
    have had1 := congrArg Prod.fst hp
    have had2 := congrArg Prod.snd hp
    dsimp only at had1 had2
    subst had1; subst had2
    injection hfin with hq
    have hnewBs := congrArg Prod.fst hq
    have hrb' := congrArg (fun p => p.2.2) hq
    dsimp only at hnewBs hrb'
    subst hnewBs; subst hrb'
    have hal_pair : checkRegSPAligned s rn = true ∧ sz.isAligned (s.readReg64 rn) = true := by
      simpa [checkAtomicAligned, Bool.and_eq_true] using hal
    have hcanR' : s.mem.canRead (s.readReg64 rn) sz.bytes = true := by
      simpa [hlen] using hcanR
    have hcanW' : s.mem.canWrite (s.readReg64 rn) sz.bytes = true := by
      simpa [hlen] using hcanW
    have hread8' : ∀ (i : Nat) (hi : i < oldBs.length),
        s.mem.read8 (s.readReg64 rn + BitVec.ofNat 64 i) = oldBs[i]'hi := fun i hi => by
      simpa [MachineRegs.readReg64_ofState] using hread8 i hi
    have hread : s.mem.readSized sz false (s.readReg64 rn) = decodeMemSizedPure sz false oldBs 0 :=
      mem_readSized_zero s.mem (s.readReg64 rn) oldBs hread8' sz false (by omega)
    cases sz <;> (
      dsimp only [CpuProgram.evalInst, execInstWithSvc]
      rw [hal_pair.1, hal_pair.2, hcanR', hcanW']
      simp only [Bool.not_true, Bool.and_self, Bool.false_eq_true, ↓reduceIte]
      rw [hread]
      simp only [mem_writeSized_eq_writeBytes, MachineRegs.readReg64_ofState]
      refine ⟨?_, ?_, ?_, Or.inr ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
      · dsimp only [CpuState.advancePC, CpuState.setPC]; rw [state_writeReg_status_atom]; exact hrun
      · dsimp only [CpuState.advancePC, CpuState.setPC]; rw [state_writeReg_pc_atom]; exact congrArg (· + 4#64) hpc
      · rw [ofState_advancePC_atom, MachineRegs.ofState_writeReg, ofState_setMem_atom]
      · dsimp only [CpuState.advancePC, CpuState.setPC]; rw [state_writeReg_mem_atom]; rfl
      · dsimp only [CpuState.advancePC, CpuState.setPC]; exact state_writeReg_tpidr_atom _ _ _ _
      · rfl
      · rfl
      · rfl
      · rfl
      · rfl
      · rfl
      · rfl
      · rfl
      · rfl
      · dsimp only [CpuState.advancePC, CpuState.setPC]; exact state_writeReg_excl_atom _ _ _ _)
  | _ => cases had

/-! ## Direct & Subslice `Reaches` Steppers for Atomic RMW & `STXR*`/`STLXR*` -/

namespace Reaches

private theorem extract_ptsTo_length_le_atom {ctx R : SepProp} {rb : MachineRegs}
    {base : BitVec 64} {dq : Dfrac} {bs : List (BitVec 8)} :
    (ctx ∗ regsOwn rb ∗ ptsTo base dq bs ∗ R) ⊢ ⌜bs.length ≤ 2 ^ 64⌝ :=
  Entails.trans (sepConj_elim_right _ _)
    (Entails.trans (sepConj_elim_right _ _)
      (Entails.trans (sepConj_elim_left _ _) (ptsTo_length_le base dq bs)))

private theorem extract_ptsToUninit_length_le_atom {ctx R : SepProp} {rb : MachineRegs}
    {base : BitVec 64} {len : Nat} :
    (ctx ∗ regsOwn rb ∗ ptsToUninit base len ∗ R) ⊢ ⌜len ≤ 2 ^ 64⌝ :=
  Entails.trans (sepConj_elim_right _ _)
    (Entails.trans (sepConj_elim_right _ _)
      (Entails.trans (sepConj_elim_left _ _) (ptsToUninit_length_le base len)))

/-- Primitive `Reaches` step for a deterministic atomic RMW instruction (`CAS*` or `atomicRmw`). -/
theorem step_evalMemRmw_ptsTo {onExit : ProcessOutcome → Prop} {pc nextPc addr : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {oldBs newBs : List (BitVec 8)} {width : Nat}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (hlen : oldBs.length = width)
    (hfin : evalMemRmwFinish? pc inst rb oldBs = some (newBs, nextPc, rb')) :
    Reaches onExit pc
      (codeAt pc (leBytes32 word) ∗ (regsOwn rb ∗ ptsTo addr .full oldBs))
      (fun pc' => ⌜pc' = nextPc⌝ ∗ (regsOwn rb' ∗ ptsTo addr .full newBs)) := by
  obtain ⟨hlen_eq, rfl⟩ := evalMemRmw_length_and_pc had hlen hfin
  exact step_mem_rmw_ptsTo halign hdec hlen_eq (evalMemRmw_sound hal had hlen hfin)

/-- Exact-match atomic RMW step over `ptsTo addr .full oldBs` in persistent code context `ctx`. -/
theorem step_evalMemRmw_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {oldBs newBs : List (BitVec 8)} {width : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (hlen : oldBs.length = width)
    (hfin : evalMemRmwFinish? pc inst rb oldBs = some (newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) post := by
  have hpre : (ctx ∗ regsOwn rb ∗ ptsTo addr .full oldBs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo addr .full oldBs) ∗ R) := by ac_rfl
  have hpost : (ctx ∗ (regsOwn rb' ∗ ptsTo addr .full newBs) ∗ R) =
      (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) := by ac_rfl
  rw [hpre]
  refine step_code_in_ctx hcode (step_evalMemRmw_ptsTo halign hdec hal had hlen hfin) ?_
  rw [hpost]
  exact hcont

/-- Subslice-at-offset atomic RMW step: atomically reads `Carbon.Pure.readSlice fullBs off width`
    at `addr = base + BitVec.ofNat 64 off` (`off + width ≤ fullBs.length`) inside
    `ptsTo base .full fullBs` and updates the buffer in-place to
    `ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs)`. -/
theorem step_evalMemRmw_slice_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {base addr : BitVec 64} {fullBs newBs : List (BitVec 8)}
    {off width : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (hal : checkAtomicAligned inst rb = true)
    (had : evalMemRmwAddr? inst rb = some (addr, width))
    (haddr : addr = base + BitVec.ofNat 64 off)
    (hbnd : off + width ≤ fullBs.length)
    (hfin : evalMemRmwFinish? pc inst rb (Carbon.Pure.readSlice fullBs off width) =
      some (newBs, nextPc, rb'))
    (hcont : Reaches onExit nextPc
      (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs) ∗ R)
      post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) post := by
  refine assert_pure extract_ptsTo_length_le_atom fun hlen64 => ?_
  subst haddr
  let midBs := Carbon.Pure.readSlice fullBs off width
  have hmid_len : midBs.length = width := Carbon.Pure.readSlice_length hbnd
  obtain ⟨hlen_eq, _⟩ := evalMemRmw_length_and_pc had hmid_len hfin
  have hnew_len : newBs.length = width := by omega
  have hbnd_new : off + newBs.length ≤ fullBs.length := by omega
  let preBs := fullBs.take off
  let sufBs := fullBs.drop (off + width)
  have hsplit := ptsTo_split_slice (base := base) (dq := .full) hbnd hlen64
  have hrecomb := ptsTo_writeSlice_recombine (base := base) (dq := .full) (newBs := newBs)
    hbnd_new hlen64
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ R) =
        (ctx ∗ regsOwn rb ∗ ptsTo (base + BitVec.ofNat 64 off) .full midBs ∗
          (ptsTo base .full preBs ∗
            ptsTo (base + BitVec.ofNat 64 (off + width)) .full sufBs ∗ R)) := by
    rw [hsplit]; dsimp only [preBs, midBs, sufBs]; ac_rfl
  have hpost_eq :
      (ctx ∗ regsOwn rb' ∗ ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗
        (ptsTo base .full preBs ∗
          ptsTo (base + BitVec.ofNat 64 (off + width)) .full sufBs ∗ R)) =
        (ctx ∗ regsOwn rb' ∗ ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs) ∗ R) := by
    have hrecomb' :
        (ptsTo base .full preBs ∗
         ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗
         ptsTo (base + BitVec.ofNat 64 (off + width)) .full sufBs) =
          ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs) := by
      dsimp only [preBs, sufBs]
      rw [← hnew_len]
      exact hrecomb
    rw [← hrecomb']; ac_rfl
  rw [hpre_eq]
  refine step_evalMemRmw_in_ctx hcode halign hdec hal had hmid_len hfin ?_
  rw [hpost_eq]
  exact hcont

/-- Named `CAS*` exact-match `Reaches` step in persistent code context `ctx`. -/
abbrev step_cas_in_ctx := @step_evalMemRmw_in_ctx

/-- Named `CAS*` sub-slice `Reaches` step in persistent code context `ctx`. -/
abbrev step_cas_slice_in_ctx := @step_evalMemRmw_slice_in_ctx

/-- Named `atomicRmw` (`SWP*`, `LD<op>*`) exact-match `Reaches` step in persistent code context `ctx`. -/
abbrev step_atomicRmw_in_ctx := @step_evalMemRmw_in_ctx

/-- Named `atomicRmw` (`SWP*`, `LD<op>*`) sub-slice `Reaches` step in persistent code context `ctx`. -/
abbrev step_atomicRmw_slice_in_ctx := @step_evalMemRmw_slice_in_ctx

/-! ### `STXR*` / `STLXR*` Steppers with `exclFuel` -/

/-- Exact-match `STXR*` / `STLXR*` step over `ptsTo ea .full oldBs` and `exclFuel k` in persistent
    code context `ctx`, splitting into `Ws = 0` (success, updating memory to `newBs` and keeping
    `exclFuel k`) vs `Ws = 1` (spurious failure with `0 < k`, preserving `oldBs` and stepping
    `exclFuel k` down to `exclFuel (k - 1)`). -/
theorem step_stxr_in_ctx {onExit : ProcessOutcome → Prop} {pc ea : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {oldBs newBs : List (BitVec 8)} {k : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (hlen_old : oldBs.length = sz.bytes)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo ea .full newBs ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsTo ea .full oldBs ∗ exclFuel (k - 1) ∗ R)
      post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo ea .full oldBs ∗ exclFuel k ∗ R) post := by
  subst hea
  have hal_pair : checkRegSPAlignedPure rb rn = true ∧ sz.isAligned (rb.readReg64 rn) = true :=
    (Bool.and_eq_true _ _).mp hal
  have hlen_new : newBs.length = sz.bytes := by
    rw [← hnew, length_evalStxrBytes]
  have hwrite : ∀ m : Memory,
      m.writeSized sz (rb.readReg64 rn) (rb.readReg64 rt) = m.writeBytes (rb.readReg64 rn) newBs := by
    intro m
    rw [← hnew, evalStxrBytes, mem_writeSized_eq_writeBytes]
  have hpre :
      (ctx ∗ regsOwn rb ∗ ptsTo (rb.readReg64 rn) .full oldBs ∗ exclFuel k ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsTo (rb.readReg64 rn) .full oldBs ∗ exclFuel k) ∗ R) := by ac_rfl
  rw [hpre]
  refine step_code_in_ctx hcode
    (step_stxr_ptsTo halign hdec rfl (by cases rn <;> exact hal_pair.1) hal_pair.2
      hlen_old hlen_new hwrite) ?_
  refine or_in_ctx ?_ ?_
  · rw [show (ctx ∗ (regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo (rb.readReg64 rn) .full newBs ∗ exclFuel k) ∗ R) =
        (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo (rb.readReg64 rn) .full newBs ∗ exclFuel k ∗ R)
        by ac_rfl]
    exact hcont_ok
  · refine pure_in_ctx fun hk => ?_
    rw [show (ctx ∗ (regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsTo (rb.readReg64 rn) .full oldBs ∗ exclFuel (k - 1)) ∗ R) =
        (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsTo (rb.readReg64 rn) .full oldBs ∗ exclFuel (k - 1) ∗ R)
        by ac_rfl]
    exact hcont_fail hk

/-- Subslice-at-offset `STXR*` / `STLXR*` step over `ptsTo base .full fullBs` (`ea = base + off`,
    `off + sz.bytes ≤ fullBs.length`) and `exclFuel k` in persistent code context `ctx`. -/
theorem step_stxr_slice_in_ctx {onExit : ProcessOutcome → Prop} {pc base ea : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {fullBs newBs : List (BitVec 8)} {off k : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (haddr : ea = base + BitVec.ofNat 64 off)
    (hbnd : off + sz.bytes ≤ fullBs.length)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
        ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs) ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
        ptsTo base .full fullBs ∗ exclFuel (k - 1) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ exclFuel k ∗ R) post := by
  refine assert_pure (extract_ptsTo_length_le_atom (R := exclFuel k ∗ R)) fun hlen64 => ?_
  subst haddr
  have hnew_len : newBs.length = sz.bytes := by rw [← hnew, length_evalStxrBytes]
  have hbnd_new : off + newBs.length ≤ fullBs.length := by omega
  let preBs := fullBs.take off
  let midBs := Carbon.Pure.readSlice fullBs off sz.bytes
  let sufBs := fullBs.drop (off + sz.bytes)
  have hsplit := ptsTo_split_slice (base := base) (dq := .full) hbnd hlen64
  have hrecomb := ptsTo_writeSlice_recombine (base := base) (dq := .full) (newBs := newBs)
    hbnd_new hlen64
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ ptsTo base .full fullBs ∗ exclFuel k ∗ R) =
        (ctx ∗ regsOwn rb ∗ ptsTo (base + BitVec.ofNat 64 off) .full midBs ∗ exclFuel k ∗
          (ptsTo base .full preBs ∗
            ptsTo (base + BitVec.ofNat 64 (off + sz.bytes)) .full sufBs ∗ R)) := by
    rw [hsplit]; dsimp only [preBs, midBs, sufBs]; ac_rfl
  rw [hpre_eq]
  refine step_stxr_in_ctx hcode halign hdec hal hea (Carbon.Pure.readSlice_length hbnd) hnew ?_ ?_
  · have hok_eq :
        (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
          ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗ exclFuel k ∗
          (ptsTo base .full preBs ∗
            ptsTo (base + BitVec.ofNat 64 (off + sz.bytes)) .full sufBs ∗ R)) =
          (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
            ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs) ∗ exclFuel k ∗ R) := by
      have hrecomb' :
          (ptsTo base .full preBs ∗
           ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗
           ptsTo (base + BitVec.ofNat 64 (off + sz.bytes)) .full sufBs) =
            ptsTo base .full (Carbon.Pure.writeSlice fullBs off newBs) := by
        dsimp only [preBs, sufBs]
        rw [← hnew_len]
        exact hrecomb
      rw [← hrecomb']; ac_rfl
    rw [hok_eq]
    exact hcont_ok
  · intro hk
    have hfail_eq :
        (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
          ptsTo (base + BitVec.ofNat 64 off) .full midBs ∗ exclFuel (k - 1) ∗
          (ptsTo base .full preBs ∗
            ptsTo (base + BitVec.ofNat 64 (off + sz.bytes)) .full sufBs ∗ R)) =
          (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
            ptsTo base .full fullBs ∗ exclFuel (k - 1) ∗ R) := by
      rw [hsplit]; dsimp only [preBs, midBs, sufBs]; ac_rfl
    rw [hfail_eq]
    exact hcont_fail hk

/-- Exact-match `STXR*` / `STLXR*` step over uninitialized `ptsToUninit ea sz.bytes` and
    `exclFuel k` in persistent code context `ctx`. -/
theorem step_stxr_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc ea : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {newBs : List (BitVec 8)} {k : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo ea .full newBs ∗ exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsToUninit ea sz.bytes ∗ exclFuel (k - 1) ∗ R)
      post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit ea sz.bytes ∗ exclFuel k ∗ R) post := by
  subst hea
  have hal_pair : checkRegSPAlignedPure rb rn = true ∧ sz.isAligned (rb.readReg64 rn) = true :=
    (Bool.and_eq_true _ _).mp hal
  have hlen_new : newBs.length = sz.bytes := by
    rw [← hnew, length_evalStxrBytes]
  have hwrite : ∀ m : Memory,
      m.writeSized sz (rb.readReg64 rn) (rb.readReg64 rt) = m.writeBytes (rb.readReg64 rn) newBs := by
    intro m
    rw [← hnew, evalStxrBytes, mem_writeSized_eq_writeBytes]
  have hpre :
      (ctx ∗ regsOwn rb ∗ ptsToUninit (rb.readReg64 rn) sz.bytes ∗ exclFuel k ∗ R) =
        (ctx ∗ (regsOwn rb ∗ ptsToUninit (rb.readReg64 rn) sz.bytes ∗ exclFuel k) ∗ R) := by ac_rfl
  rw [hpre]
  refine step_code_in_ctx hcode
    (step_stxr_uninit halign hdec rfl (by cases rn <;> exact hal_pair.1) hal_pair.2
      hlen_new hwrite) ?_
  refine or_in_ctx ?_ ?_
  · rw [show (ctx ∗ (regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo (rb.readReg64 rn) .full newBs ∗ exclFuel k) ∗ R) =
        (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗ ptsTo (rb.readReg64 rn) .full newBs ∗ exclFuel k ∗ R)
        by ac_rfl]
    exact hcont_ok
  · refine pure_in_ctx fun hk => ?_
    rw [show (ctx ∗ (regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsToUninit (rb.readReg64 rn) sz.bytes ∗ exclFuel (k - 1)) ∗ R) =
        (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗ ptsToUninit (rb.readReg64 rn) sz.bytes ∗ exclFuel (k - 1) ∗ R)
        by ac_rfl]
    exact hcont_fail hk

/-- Subslice-at-offset `STXR*` / `STLXR*` step over `ptsToUninit base totalLen` (`ea = base + off`,
    `off + sz.bytes ≤ totalLen`) and `exclFuel k` in persistent code context `ctx`. -/
theorem step_stxr_uninit_slice_in_ctx {onExit : ProcessOutcome → Prop} {pc base ea : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {sz : MemWidth} {rel : Bool} {rs rn rt : Reg}
    {rb : MachineRegs} {newBs : List (BitVec 8)} {totalLen off k : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.stxr sz rel rs rn rt))
    (hal : checkAtomicAligned (.stxr sz rel rs rn rt) rb = true)
    (hea : rb.readReg64 rn = ea)
    (haddr : ea = base + BitVec.ofNat 64 off)
    (hbnd : off + sz.bytes ≤ totalLen)
    (hnew : evalStxrBytes sz rt rb = newBs)
    (hcont_ok : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
        ptsToUninit base off ∗
        ptsTo ea .full newBs ∗
        ptsToUninit (base + BitVec.ofNat 64 (off + sz.bytes)) (totalLen - (off + sz.bytes)) ∗
        exclFuel k ∗ R) post)
    (hcont_fail : 0 < k → Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
        ptsToUninit base totalLen ∗ exclFuel (k - 1) ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ exclFuel k ∗ R) post := by
  refine assert_pure (extract_ptsToUninit_length_le_atom (R := exclFuel k ∗ R)) fun hlen64 => ?_
  subst haddr
  have hsplit := ptsToUninit_split_three (base := base) hbnd hlen64
  have hpre_eq :
      (ctx ∗ regsOwn rb ∗ ptsToUninit base totalLen ∗ exclFuel k ∗ R) =
        (ctx ∗ regsOwn rb ∗ ptsToUninit (base + BitVec.ofNat 64 off) sz.bytes ∗ exclFuel k ∗
          (ptsToUninit base off ∗
            ptsToUninit (base + BitVec.ofNat 64 (off + sz.bytes)) (totalLen - (off + sz.bytes)) ∗ R)) := by
    rw [hsplit]; ac_rfl
  rw [hpre_eq]
  refine step_stxr_uninit_in_ctx hcode halign hdec hal hea hnew ?_ ?_
  · have hok_eq :
        (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
          ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗ exclFuel k ∗
          (ptsToUninit base off ∗
            ptsToUninit (base + BitVec.ofNat 64 (off + sz.bytes)) (totalLen - (off + sz.bytes)) ∗ R)) =
          (ctx ∗ regsOwn (rb.writeReg .W32 rs 0#64) ∗
            ptsToUninit base off ∗
            ptsTo (base + BitVec.ofNat 64 off) .full newBs ∗
            ptsToUninit (base + BitVec.ofNat 64 (off + sz.bytes)) (totalLen - (off + sz.bytes)) ∗
            exclFuel k ∗ R) := by ac_rfl
    rw [hok_eq]
    exact hcont_ok
  · intro hk
    have hfail_eq :
        (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
          ptsToUninit (base + BitVec.ofNat 64 off) sz.bytes ∗ exclFuel (k - 1) ∗
          (ptsToUninit base off ∗
            ptsToUninit (base + BitVec.ofNat 64 (off + sz.bytes)) (totalLen - (off + sz.bytes)) ∗ R)) =
          (ctx ∗ regsOwn (rb.writeReg .W32 rs 1#64) ∗
            ptsToUninit base totalLen ∗ exclFuel (k - 1) ∗ R) := by
      rw [hsplit]; ac_rfl
    rw [hfail_eq]
    exact hcont_fail hk

end Reaches

end Carbon
