/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Semantics
public import ProofLib.BV.Regs
public import ProofLib.BV.EvalPure

/-!
# Pluggable OS Resource Algebra & Machine Semantics Interface (`ProofLib.Core.MachineSemantics`)

- **Layer / Role**: Untrusted verification-engine core interface (`ProofLib:Proof`, zero `Iris`
  imports).
- **Purpose**: Decouples `AtomSep`'s AArch64 separation logic and execution judgments from Linux
  process state (`Arm64.State`, `Step Program.pureMem`) without modifying the TCB:
  1. `CpuView`: architectural AArch64 CPU projection (`pc`, `regs`, `tpidrEl0`, `mem`, `exclFails`).
  2. `DiscreteUCMRA`: Iris-free discrete unital camera for pluggable OS-specific resources, with
     ready-made combinators (`trivial`, `excl`, `agree`, `natAdd`, `prod`, `map`).
  3. `WorldModel`: pairs a concrete target `State` with `CpuView`, a pluggable `OsUR`, a global
     `stateInv : State → Prop` (e.g., 48-bit user VA / signal invariants on Linux, `True` on
     bare-metal or high-half EL1/EL2 targets), and an authoritative-fragment relation `osRel`.
  4. `MachineSemantics`: relational 1-step transition system `step : State → Option Event → State → Prop`
     preserving frozen code/read-only bytes and framing untouched CPU and OS resources across
     architectural AArch64 steps.
  5. `MachineModel`: single value-level bundle `(world, Event, Outcome, sem)` consumed by
     OS-portable `ReachesFor`, `ReachesOrRunsForever`, `SafeForever`, and `AbiCallOkFor`.
-/

public section

set_option autoImplicit false

namespace Carbon

open Arm64

/-! ## 1. Universal AArch64 Architectural CPU Projection (`CpuView`) -/

/-- Architectural AArch64 CPU state common to all targets (Linux user-space, bare-metal,
    EL1/EL2 kernels, and hypervisors), parameterized by optional per-byte VM metadata `V`
    (defaulting to pure architectural `Unit`). -/
@[ext]
structure CpuView (V : Type := Unit) where
  pc        : BitVec 64
  regs      : MachineRegs
  tpidrEl0  : BitVec 64
  mem       : Mem V
  exclFails : List Bool := []

/-! ## 2. Iris-Free Discrete Unital Camera (`DiscreteUCMRA`) -/

/-- Discrete unital camera (UCMRA) with a total core, expressed without importing `Iris` so
    downstream OS/bare-metal targets can define custom resource algebras inside `ProofLib.Logic`
    consumers without growing their `.olean` import cones.

    `ProofLib.Core.World` bridges any `DiscreteUCMRA` to `Iris.UCMRA` + `Iris.CMRA.Discrete`. -/
structure DiscreteUCMRA where
  Carrier : Type
  Valid   : Carrier → Prop
  op      : Carrier → Carrier → Carrier
  unit    : Carrier
  core    : Carrier → Carrier
  assoc       : ∀ a b c : Carrier, op (op a b) c = op a (op b c)
  comm        : ∀ a b : Carrier, op a b = op b a
  core_op     : ∀ a : Carrier, op (core a) a = a
  core_idemp  : ∀ a : Carrier, core (core a) = core a
  core_mono   : ∀ a b : Carrier, (∃ c, b = op a c) → ∃ c, core b = op (core a) c
  valid_op_l  : ∀ a b : Carrier, Valid (op a b) → Valid a
  unit_valid  : Valid unit
  unit_left_id : ∀ a : Carrier, op unit a = a
  core_unit   : core unit = unit

namespace DiscreteUCMRA

/-- Trivial OS resource algebra (`PUnit`) for bare-metal targets with no extra OS state. -/
@[expose] def trivial : DiscreteUCMRA where
  Carrier := PUnit
  Valid _ := True
  op _ _ := .unit
  unit := .unit
  core _ := .unit
  assoc _ _ _ := rfl
  comm _ _ := rfl
  core_op _ := rfl
  core_idemp _ := rfl
  core_mono _ _ _ := ⟨.unit, rfl⟩
  valid_op_l _ _ _ := True.intro
  unit_valid := True.intro
  unit_left_id _ := rfl
  core_unit := rfl

/-- Exclusive optional resource carrier: `none` = unit, `some (some a)` = exclusive `a`,
    `some none` = invalid conflict. -/
@[expose] def exclOp {α : Type} : Option (Option α) → Option (Option α) → Option (Option α)
  | none, y => y
  | x, none => x
  | some _, some _ => some none

/-- Exclusive discrete UCMRA (`Option (Option α)`): owns at most one value `a : α`. -/
@[expose] def excl (α : Type) : DiscreteUCMRA where
  Carrier := Option (Option α)
  Valid x := x ≠ some none
  op := exclOp
  unit := none
  core _ := none
  assoc a b c := by cases a <;> cases b <;> cases c <;> rfl
  comm a b := by cases a <;> cases b <;> rfl
  core_op a := by cases a <;> rfl
  core_idemp _ := rfl
  core_mono _ _ _ := ⟨none, rfl⟩
  valid_op_l a b hv := by
    cases a with
    | none => intro h; cases h
    | some oa =>
      cases oa with
      | none =>
        cases b <;> exact absurd rfl hv
      | some _ => intro h; cases h
  unit_valid := by intro h; cases h
  unit_left_id a := by cases a <;> rfl
  core_unit := rfl

/-- Carrier for `DiscreteUCMRA.agree`: unit, agreed value, or invalid conflict. -/
inductive AgreeCarrier (α : Type) where
  | unit
  | val (a : α)
  | invalid
  deriving DecidableEq, Repr

/-- Persistent agreement optional resource operation (`DecidableEq α`). -/
@[expose] def agreeOp {α : Type} [DecidableEq α] :
    AgreeCarrier α → AgreeCarrier α → AgreeCarrier α
  | .unit, y => y
  | x, .unit => x
  | .val a, .val b => if a = b then .val a else .invalid
  | _, _ => .invalid

/-- Persistent agreement discrete UCMRA (`AgreeCarrier α`): duplicable value agreement. -/
@[expose] def agree (α : Type) [DecidableEq α] : DiscreteUCMRA where
  Carrier := AgreeCarrier α
  Valid x := x ≠ .invalid
  op := agreeOp
  unit := .unit
  core x := x
  assoc a b c := by
    cases a <;> cases b <;> cases c <;> simp only [agreeOp]
    case val.val.unit x y =>
      by_cases hxy : x = y <;> simp [hxy]
    case val.val.val x y z =>
      by_cases hxy : x = y
      · subst hxy; by_cases hxz : x = z <;> simp [hxz]
      · by_cases hyz : y = z
        · subst hyz; simp [hxy]
        · simp [hxy, hyz]
    case val.val.invalid x y =>
      by_cases hxy : x = y <;> simp [hxy]
    case invalid.val.val y z =>
      by_cases hyz : y = z <;> simp [hyz]
  comm a b := by
    cases a <;> cases b <;> simp only [agreeOp]
    case val.val x y =>
      by_cases h : x = y
      · subst h; simp
      · have h' : y ≠ x := fun hyx => h hyx.symm
        simp [h, h']
  core_op a := by cases a <;> simp [agreeOp]
  core_idemp _ := rfl
  core_mono _ _ h := h
  valid_op_l a b hv := by
    cases a with
    | unit => intro h; cases h
    | val _ => intro h; cases h
    | invalid =>
      cases b <;> simp [agreeOp] at hv
  unit_valid := by intro h; cases h
  unit_left_id _ := rfl
  core_unit := rfl

/-- Additive natural-number credit discrete UCMRA (`Nat`, `+`, `0`). -/
@[expose] def natAdd : DiscreteUCMRA where
  Carrier := Nat
  Valid _ := True
  op := Nat.add
  unit := 0
  core _ := 0
  assoc := Nat.add_assoc
  comm := Nat.add_comm
  core_op := Nat.zero_add
  core_idemp _ := rfl
  core_mono _ _ _ := ⟨0, rfl⟩
  valid_op_l _ _ _ := True.intro
  unit_valid := True.intro
  unit_left_id := Nat.zero_add
  core_unit := rfl

/-- Product of two discrete UCMRAs. -/
@[expose] def prod (A B : DiscreteUCMRA) : DiscreteUCMRA where
  Carrier := A.Carrier × B.Carrier
  Valid p := A.Valid p.1 ∧ B.Valid p.2
  op p q := (A.op p.1 q.1, B.op p.2 q.2)
  unit := (A.unit, B.unit)
  core p := (A.core p.1, B.core p.2)
  assoc a b c := Prod.ext (A.assoc _ _ _) (B.assoc _ _ _)
  comm a b := Prod.ext (A.comm _ _) (B.comm _ _)
  core_op a := Prod.ext (A.core_op _) (B.core_op _)
  core_idemp a := Prod.ext (A.core_idemp _) (B.core_idemp _)
  core_mono a b h := by
    rcases h with ⟨c, hc⟩
    have hc1 : b.1 = A.op a.1 c.1 := congrArg Prod.fst hc
    have hc2 : b.2 = B.op a.2 c.2 := congrArg Prod.snd hc
    obtain ⟨c1, h1⟩ := A.core_mono a.1 b.1 ⟨c.1, hc1⟩
    obtain ⟨c2, h2⟩ := B.core_mono a.2 b.2 ⟨c.2, hc2⟩
    exact ⟨(c1, c2), Prod.ext h1 h2⟩
  valid_op_l a b hv := ⟨A.valid_op_l _ _ hv.1, B.valid_op_l _ _ hv.2⟩
  unit_valid := ⟨A.unit_valid, B.unit_valid⟩
  unit_left_id a := Prod.ext (A.unit_left_id _) (B.unit_left_id _)
  core_unit := Prod.ext A.core_unit B.core_unit

/-- Pointwise function-map discrete UCMRA (`K → V.Carrier`). -/
@[expose] def map (K : Type) (V : DiscreteUCMRA) : DiscreteUCMRA where
  Carrier := K → V.Carrier
  Valid f := ∀ k, V.Valid (f k)
  op f g k := V.op (f k) (g k)
  unit _ := V.unit
  core f k := V.core (f k)
  assoc a b c := funext fun k => V.assoc (a k) (b k) (c k)
  comm a b := funext fun k => V.comm (a k) (b k)
  core_op a := funext fun k => V.core_op (a k)
  core_idemp a := funext fun k => V.core_idemp (a k)
  core_mono a b h := by
    rcases h with ⟨c, hc⟩
    refine ⟨fun k => Classical.choose (V.core_mono (a k) (b k) ⟨c k, congrFun hc k⟩),
      funext fun k => Classical.choose_spec (V.core_mono (a k) (b k) ⟨c k, congrFun hc k⟩)⟩
  valid_op_l a b hv k := V.valid_op_l (a k) (b k) (hv k)
  unit_valid _ := V.unit_valid
  unit_left_id a := funext fun k => V.unit_left_id (a k)
  core_unit := funext fun _ => V.core_unit

end DiscreteUCMRA

/-! ## 3. Pluggable OS Resource Model (`WorldModel`) -/

/-- Resource-layer model pairing a target machine `State` with a universal `CpuView` projection
    (over optional per-byte VM metadata `VmExt`, defaulting to pure architectural `Unit`) and a
    pluggable OS resource algebra `OsUR`. -/
structure WorldModel where
  State    : Type
  VmExt    : Type := Unit
  vmMeta   : VmMeta VmExt := by infer_instance
  OsUR     : DiscreteUCMRA
  cpuOf    : State → CpuView VmExt
  stateInv : State → Prop
  osRel    : State → OsUR.Carrier → Prop
  osRel_mono  : ∀ s x y, osRel s (OsUR.op x y) → osRel s x
  osRel_valid : ∀ s x, osRel s x → OsUR.Valid x
  osRel_unit  : ∀ s, osRel s OsUR.unit
  stateInv_inhabited : ∃ s, stateInv s

instance (W : WorldModel) : VmMeta W.VmExt := W.vmMeta

/-! ## 4. Relational Machine Transition Semantics (`MachineSemantics` & `MachineModel`) -/

/-- Relational 1-step operational semantics over a `WorldModel`, emitting optional observable
    `Event`s and terminating with `Outcome`.

    Non-determinism (hardware interrupts, MMIO responses, peer agents, kernel schedulers) is
    modeled natively via relational `step : W.State → Option Event → W.State → Prop`.
    Architectural AArch64 CPU instructions (`step_pure`, `step_mrs_tpidr`, `step_msr_tpidr`) are
    silent (`ev = none`), preserve `W.stateInv` and frozen `codeMem`/`.ro` memory, and frame all
    untouched `CpuFrag` and `W.OsUR` resources. OS-specific transitions (syscalls, hypercalls,
    MMIO, IRQs) plug in directly via the generic event-step rules in `ProofLib.Core.GenericModel`. -/
class MachineSemantics (W : WorldModel) (Event Outcome : Type) where
  step         : W.State → Option Event → W.State → Prop
  isRunning    : W.State → Prop
  isTerminated : W.State → Outcome → Prop
  step_running : ∀ s ev s', step s ev s' → isRunning s
  running_not_terminated : ∀ s out, isRunning s → ¬ isTerminated s out
  /-- Pure architectural AArch64 instructions evaluated by `evalPureInstr?` step silently,
      update only `(pc, regs)` in `cpuOf`, preserve `W.stateInv` and `mem` (including all frozen
      `codeMem` / `.ro` bytes), and frame every `W.osRel` fragment. -/
  step_pure : ∀ s word inst nextPc rb',
    W.stateInv s →
    isRunning s →
    (W.cpuOf s).pc.toNat % 4 = 0 →
    (W.cpuOf s).mem.canExec (W.cpuOf s).pc 4 = true →
    (W.cpuOf s).mem.read32 (W.cpuOf s).pc = word →
    Arm64.decode word = some inst →
    evalPureInstr? (W.cpuOf s).pc inst (W.cpuOf s).regs = some (nextPc, rb') →
    (∃ s', step s none s') ∧
    ∀ ev s', step s ev s' →
      ev = none ∧
      isRunning s' ∧
      W.stateInv s' ∧
      W.cpuOf s' = { W.cpuOf s with pc := nextPc, regs := rb' } ∧
      (∀ os, W.osRel s os → W.osRel s' os)
  /-- `MRS Xt, TPIDR_EL0` reads `tpidrEl0` into `rt`, advances `pc` by 4, and frames `mem`/`osRel`. -/
  step_mrs_tpidr : ∀ s word rt,
    W.stateInv s →
    isRunning s →
    (W.cpuOf s).pc.toNat % 4 = 0 →
    (W.cpuOf s).mem.canExec (W.cpuOf s).pc 4 = true →
    (W.cpuOf s).mem.read32 (W.cpuOf s).pc = word →
    Arm64.decode word = some (.sysReg true 0x5e82#15 rt) →
    (∃ s', step s none s') ∧
    ∀ ev s', step s ev s' →
      ev = none ∧
      isRunning s' ∧
      W.stateInv s' ∧
      W.cpuOf s' = { W.cpuOf s with
        pc := (W.cpuOf s).pc + 4#64
        regs := (W.cpuOf s).regs.writeReg64 rt (W.cpuOf s).tpidrEl0 } ∧
      (∀ os, W.osRel s os → W.osRel s' os)
  /-- `MSR TPIDR_EL0, Xt` writes `rt` to `tpidrEl0`, advances `pc` by 4, and frames `mem`/`osRel`. -/
  step_msr_tpidr : ∀ s word rt,
    W.stateInv s →
    isRunning s →
    (W.cpuOf s).pc.toNat % 4 = 0 →
    (W.cpuOf s).mem.canExec (W.cpuOf s).pc 4 = true →
    (W.cpuOf s).mem.read32 (W.cpuOf s).pc = word →
    Arm64.decode word = some (.sysReg false 0x5e82#15 rt) →
    (∃ s', step s none s') ∧
    ∀ ev s', step s ev s' →
      ev = none ∧
      isRunning s' ∧
      W.stateInv s' ∧
      W.cpuOf s' = { W.cpuOf s with
        pc := (W.cpuOf s).pc + 4#64
        tpidrEl0 := (W.cpuOf s).regs.readReg64 rt } ∧
      (∀ os, W.osRel s os → W.osRel s' os)

/-- Bundled OS-portable machine model pairing a `WorldModel` with its `Event`/`Outcome` types
    and `MachineSemantics` instance. -/
structure MachineModel where
  world   : WorldModel
  Event   : Type
  Outcome : Type
  sem     : MachineSemantics world Event Outcome

/-! ## 5. Finite & Reactive Trace-Prefix Safety Over Relational `MachineSemantics` -/

/-- Inductive finite-prefix safety under relational 1-step `M.sem.step`: every execution path
    maintains `prefixOk` on the emitted event trace and either terminates satisfying `onExit`,
    hits an excused stop predicate `onStop`, or steps safely. -/
inductive SafeRunUntil (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (onStop : List M.Event → M.world.State → Prop) :
    List M.Event → M.world.State → Prop where
  | exited {tr s out}
      (hpref : prefixOk tr)
      (hterm : M.sem.isTerminated s out)
      (hout : onExit out) :
      SafeRunUntil M prefixOk onExit onStop tr s
  | stop {tr s}
      (hpref : prefixOk tr)
      (hrun : M.sem.isRunning s)
      (hstop : onStop tr s) :
      SafeRunUntil M prefixOk onExit onStop tr s
  | step {tr s}
      (hpref : prefixOk tr)
      (hrun : M.sem.isRunning s)
      (hprog : ∃ ev s', M.sem.step s ev s')
      (hnext : ∀ ev s', M.sem.step s ev s' →
        SafeRunUntil M prefixOk onExit onStop (tr ++ ev.toList) s') :
      SafeRunUntil M prefixOk onExit onStop tr s

/-- Step-indexed `k`-step reactive/partial safety: for every path of length `≤ k`, `prefixOk`
    holds on the trace and each state either terminates with `onExit` or can take a step. -/
@[expose] def SafeForN (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) : Nat → List M.Event → M.world.State → Prop
  | 0, tr, _ => prefixOk tr
  | k + 1, tr, s =>
      prefixOk tr ∧
      ((∃ out, M.sem.isTerminated s out ∧ onExit out) ∨
       (M.sem.isRunning s ∧
        (∃ ev s', M.sem.step s ev s') ∧
        ∀ ev s', M.sem.step s ev s' → SafeForN M prefixOk onExit k (tr ++ ev.toList) s'))

/-- Coinductive (all-horizons) reactive trace-prefix safety from `(tr, s)`. -/
@[expose] def SafeForeverState (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (tr : List M.Event) (s : M.world.State) : Prop :=
  ∀ k : Nat, SafeForN M prefixOk onExit k tr s

/-- Reflexive-transitive reachability accumulating emitted events. -/
inductive Reachable (M : MachineModel) :
    List M.Event → M.world.State → List M.Event → M.world.State → Prop where
  | refl (tr : List M.Event) (s : M.world.State) : Reachable M tr s tr s
  | step {tr s ev s' tr'' s''}
      (hstep : M.sem.step s ev s')
      (hrest : Reachable M (tr ++ ev.toList) s' tr'' s'') :
      Reachable M tr s tr'' s''

theorem SafeRunUntil.mono {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit1 onExit2 : M.Outcome → Prop}
    {onStop1 onStop2 : List M.Event → M.world.State → Prop}
    (hex : ∀ out, onExit1 out → onExit2 out)
    (hst : ∀ tr s, onStop1 tr s → onStop2 tr s)
    {tr : List M.Event} {s : M.world.State}
    (h : SafeRunUntil M prefixOk onExit1 onStop1 tr s) :
    SafeRunUntil M prefixOk onExit2 onStop2 tr s := by
  induction h with
  | exited hpref hterm hout => exact .exited hpref hterm (hex _ hout)
  | stop hpref hrun hstop => exact .stop hpref hrun (hst _ _ hstop)
  | step hpref hrun hprog _ ih => exact .step hpref hrun hprog ih

theorem SafeForN.anti_mono {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k1 k2 : Nat} (hle : k1 ≤ k2) :
    ∀ {tr s}, SafeForN M prefixOk onExit k2 tr s → SafeForN M prefixOk onExit k1 tr s := by
  induction k1 generalizing k2 with
  | zero =>
    intro tr s h
    cases k2 with
    | zero => exact h
    | succ _ => exact h.1
  | succ k1' ih =>
    intro tr s h
    cases k2 with
    | zero => omega
    | succ k2' =>
      refine ⟨h.1, ?_⟩
      rcases h.2 with hex | ⟨hrun, hprog, hnext⟩
      · exact Or.inl hex
      · exact Or.inr ⟨hrun, hprog, fun ev s' hs => ih (Nat.le_of_succ_le_succ hle) (hnext ev s' hs)⟩

theorem SafeRunUntil.to_safeForN {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {tr : List M.Event} {s : M.world.State}
    (h : SafeRunUntil M prefixOk onExit (SafeForN M prefixOk onExit k) tr s) :
    SafeForN M prefixOk onExit k tr s := by
  induction h with
  | exited hpref hterm hout =>
    cases k with
    | zero => exact hpref
    | succ _ => exact ⟨hpref, Or.inl ⟨_, hterm, hout⟩⟩
  | stop _ _ hstop => exact hstop
  | step hpref hrun hprog _ ih =>
    cases k with
    | zero => exact hpref
    | succ k' =>
      exact ⟨hpref, Or.inr ⟨hrun, hprog, fun ev s' hs =>
        SafeForN.anti_mono (Nat.le_succ k') (ih ev s' hs)⟩⟩

/-- Adequacy of `SafeForeverState`: every reachable state from `(tr0, s0)` satisfies `prefixOk`
    and either has terminated with `onExit` or is running with a valid next step. -/
theorem SafeForeverState.to_all_reachable {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {tr0 tr' : List M.Event} {s0 s' : M.world.State}
    (hsafe : SafeForeverState M prefixOk onExit tr0 s0)
    (hreach : Reachable M tr0 s0 tr' s') :
    prefixOk tr' ∧
      ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
       (M.sem.isRunning s' ∧ ∃ ev s'', M.sem.step s' ev s'')) := by
  induction hreach with
  | refl tr s =>
    have h1 := hsafe 1
    refine ⟨h1.1, ?_⟩
    rcases h1.2 with hex | ⟨hrun, hprog, _⟩
    · exact Or.inl hex
    · exact Or.inr ⟨hrun, hprog⟩
  | step hstep _ ih =>
    apply ih
    intro k
    have hk := hsafe (k + 1)
    rcases hk.2 with ⟨out, hterm, _⟩ | ⟨_, _, hnext⟩
    · exact False.elim (M.sem.running_not_terminated _ _ (M.sem.step_running _ _ _ hstep) hterm)
    · exact hnext _ _ hstep

end Carbon
