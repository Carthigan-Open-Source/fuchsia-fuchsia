/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.MachineSemantics
public import ProofLib.Logic.Core
import ProofLib.Core.World
import ProofLib.Core.GenericModel

/-!
# Sealed OS-Portable Separation Logic & Reactive Safety (`ProofLib.Logic.Generic`)

- **Layer / Role**: Sealed public logic boundary (`ProofLib:Proof`, zero `Iris` public exports).
- **Purpose**: Wraps `AtomSep`'s OS-parameterized camera (`WorldURFor W`) and relational execution
  judgments (`ProofLib.Core.GenericModel`, imported privately) behind an opaque proposition type
  `SepPropFor W` (`private mk ::`), providing:
  1. Universal BI connectives, basic updates, and persistence for any `W : WorldModel`.
  2. Universal AArch64 CPU assertions (`regsOwnFor`, `tpidrOwnFor`, `ptsToFor`, `ptsToUninitFor`,
     `codeAtFor`, `StackBelowFor`) alongside pluggable OS ownership (`osOwnFor`).
  3. Sealed finite (`ReachesFor`), partial (`ReachesOrRunsForever`), step-indexed
     (`SafeForHorizon`), and reactive/non-terminating (`SafeForever`) judgments with unconditional
     lifting, coinductive loop safety (`SafeForever.coind_loop`), and OS-portable `AbiSpecFor` /
     `AbiCallOkFor` (composing terminating callees directly inside `SafeForever` loops!).
  4. End-to-end adequacy (`ReachesFor.adequate`, `SafeForever.adequate_reachable`) and bridges
     back to Linux `ProcessRunsTo` / `ProcessPartialRunsTo`.
-/

public section

set_option autoImplicit false

namespace Carbon

open Arm64 Arm64.Process

private def dfracToIris : Dfrac → Iris.DFrac
  | .own q => .own ⟨q.val, q.pos⟩
  | .discarded => .discard

/-! ## 1. Sealed `SepPropFor W` & BI Connectives -/

/-- Sealed separation-logic assertion over any pluggable `W : WorldModel` (zero `Iris` exposed). -/
structure SepPropFor (W : WorldModel) where
  private mk ::
  private raw : Iris.UPred (WorldURFor W)

/-- Entailment between `SepPropFor W` assertions. -/
def EntailsFor {W : WorldModel} (P Q : SepPropFor W) : Prop :=
  Iris.BI.BIBase.Entails P.raw Q.raw

/-- Propositional equality from mutual entailment. -/
theorem EntailsFor.antisymm {W : WorldModel} {P Q : SepPropFor W}
    (h1 : EntailsFor P Q) (h2 : EntailsFor Q P) : P = Q := by
  cases P; cases Q
  exact congrArg SepPropFor.mk (Iris.BI.BIBase.BiEntails.mk h1 h2).to_eq

theorem EntailsFor.rfl {W : WorldModel} {P : SepPropFor W} : EntailsFor P P :=
  Iris.BI.BIBase.Entails.refl P.raw

theorem EntailsFor.trans {W : WorldModel} {P Q R : SepPropFor W}
    (h1 : EntailsFor P Q) (h2 : EntailsFor Q R) : EntailsFor P R :=
  Iris.BI.BIBase.Entails.trans h1 h2

theorem EntailsFor.of_eq {W : WorldModel} {P Q : SepPropFor W} (h : P = Q) :
    EntailsFor P Q :=
  h ▸ EntailsFor.rfl

/-- Empty spatial assertion `emp`. -/
def empFor (W : WorldModel) : SepPropFor W := ⟨Iris.BI.BIBase.emp⟩

/-- Pure assertion `⌜φ⌝`. -/
def pureFor (W : WorldModel) (φ : Prop) : SepPropFor W := ⟨Iris.BI.BIBase.pure φ⟩

/-- Separating conjunction `P ∗ Q`. -/
def sepConjFor {W : WorldModel} (P Q : SepPropFor W) : SepPropFor W :=
  ⟨Iris.BI.BIBase.sep P.raw Q.raw⟩

/-- Magic wand `P -∗ Q`. -/
def sepImpFor {W : WorldModel} (P Q : SepPropFor W) : SepPropFor W :=
  ⟨Iris.BI.BIBase.wand P.raw Q.raw⟩

/-- Intuitionistic conjunction `P ∧ Q`. -/
def sepAndFor {W : WorldModel} (P Q : SepPropFor W) : SepPropFor W :=
  ⟨Iris.BI.BIBase.and P.raw Q.raw⟩

/-- Intuitionistic disjunction `P ∨ Q`. -/
def sepOrFor {W : WorldModel} (P Q : SepPropFor W) : SepPropFor W :=
  ⟨Iris.BI.BIBase.or P.raw Q.raw⟩

/-- Existential quantification `∃ x, Φ x`. -/
def sepExistsFor {W : WorldModel} {α : Sort _} (Φ : α → SepPropFor W) : SepPropFor W :=
  ⟨Iris.BI.BIBase.exists (fun x => (Φ x).raw)⟩

/-- Universal quantification `∀ x, Φ x`. -/
def sepForallFor {W : WorldModel} {α : Sort _} (Φ : α → SepPropFor W) : SepPropFor W :=
  ⟨Iris.BI.BIBase.forall (fun x => (Φ x).raw)⟩

/-- Basic update modality `|==> P`. -/
def bupdFor {W : WorldModel} (P : SepPropFor W) : SepPropFor W :=
  ⟨Iris.BUpd.bupd P.raw⟩

/-- Persistence witness for a sealed `SepPropFor W` assertion. -/
class SepPersistentFor {W : WorldModel} (P : SepPropFor W) : Prop where
  private raw_pers : Iris.BI.Persistent P.raw

theorem sepConjFor_comm {W : WorldModel} (P Q : SepPropFor W) :
    sepConjFor P Q = sepConjFor Q P :=
  EntailsFor.antisymm Iris.BI.sep_symm Iris.BI.sep_symm

theorem sepConjFor_assoc {W : WorldModel} (P Q R : SepPropFor W) :
    sepConjFor (sepConjFor P Q) R = sepConjFor P (sepConjFor Q R) :=
  EntailsFor.antisymm Iris.BI.sep_assoc.mp Iris.BI.sep_assoc.mpr

theorem empFor_sepConj {W : WorldModel} (P : SepPropFor W) :
    sepConjFor (empFor W) P = P :=
  EntailsFor.antisymm Iris.BI.emp_sep.mp Iris.BI.emp_sep.mpr

theorem sepConj_empFor {W : WorldModel} (P : SepPropFor W) :
    sepConjFor P (empFor W) = P :=
  EntailsFor.antisymm Iris.BI.sep_emp.mp Iris.BI.sep_emp.mpr

theorem sepConjFor_mono {W : WorldModel} {P1 P2 Q1 Q2 : SepPropFor W}
    (h1 : EntailsFor P1 P2) (h2 : EntailsFor Q1 Q2) :
    EntailsFor (sepConjFor P1 Q1) (sepConjFor P2 Q2) :=
  Iris.BI.sep_mono h1 h2

theorem sepConjFor_elim_left {W : WorldModel} (P Q : SepPropFor W) :
    EntailsFor (sepConjFor P Q) P :=
  Iris.BI.sep_elim_left

theorem sepConjFor_elim_right {W : WorldModel} (P Q : SepPropFor W) :
    EntailsFor (sepConjFor P Q) Q :=
  Iris.BI.sep_elim_right

theorem pureFor_sepConj_intro_left {W : WorldModel} {φ : Prop} {P Q : SepPropFor W}
    (hφ : φ) (h : EntailsFor P Q) :
    EntailsFor P (sepConjFor (pureFor W φ) Q) :=
  pure_sep_intro_l_for hφ h

theorem pureFor_sepConj_elim_left {W : WorldModel} {φ : Prop} {P Q : SepPropFor W}
    (h : φ → EntailsFor P Q) :
    EntailsFor (sepConjFor (pureFor W φ) P) Q :=
  pure_sep_elim_l_for h

theorem sepExistsFor_intro {W : WorldModel} {α : Sort _} (Φ : α → SepPropFor W) (x : α) :
    EntailsFor (Φ x) (sepExistsFor Φ) :=
  Iris.BI.exists_intro (Ψ := fun a => (Φ a).raw) x

theorem sepExistsFor_elim {W : WorldModel} {α : Sort _} {Φ : α → SepPropFor W} {Q : SepPropFor W}
    (h : ∀ x, EntailsFor (Φ x) Q) :
    EntailsFor (sepExistsFor Φ) Q :=
  Iris.BI.exists_elim h

theorem sepImpFor_intro {W : WorldModel} {P Q R : SepPropFor W}
    (h : EntailsFor (sepConjFor P Q) R) :
    EntailsFor P (sepImpFor Q R) :=
  Iris.BI.wand_intro h

theorem sepImpFor_elim {W : WorldModel} {P Q R : SepPropFor W}
    (h : EntailsFor P (sepImpFor Q R)) :
    EntailsFor (sepConjFor P Q) R :=
  Iris.BI.wand_elim h

theorem bupdFor_intro {W : WorldModel} (P : SepPropFor W) :
    EntailsFor P (bupdFor P) :=
  Iris.BIUpdate.intro

theorem bupdFor_mono {W : WorldModel} {P Q : SepPropFor W} (h : EntailsFor P Q) :
    EntailsFor (bupdFor P) (bupdFor Q) :=
  Iris.BIUpdate.mono h

theorem bupdFor_trans {W : WorldModel} (P : SepPropFor W) :
    EntailsFor (bupdFor (bupdFor P)) (bupdFor P) :=
  Iris.BIUpdate.trans

theorem bupdFor_frame_right {W : WorldModel} (P Q : SepPropFor W) :
    EntailsFor (sepConjFor (bupdFor P) Q) (bupdFor (sepConjFor P Q)) :=
  Iris.BIUpdate.frame_right

theorem persFor_dup {W : WorldModel} (P : SepPropFor W) [hP : SepPersistentFor P] :
    P = sepConjFor P P :=
  letI := hP.raw_pers
  EntailsFor.antisymm
    ((Iris.BI.and_intro (Iris.BI.persistent (P := P.raw)) .rfl).trans
      (Iris.BI.persistently_and_imp_sep.trans (Iris.BI.sep_mono_left Iris.BI.persistently_elim)))
    (Iris.BI.sep_elim_left)

instance instSepPersistentForPure {W : WorldModel} {φ : Prop} :
    SepPersistentFor (pureFor W φ) := by
  refine ⟨?_⟩
  dsimp only [pureFor]
  exact inferInstance

instance instSepPersistentForEmp {W : WorldModel} :
    SepPersistentFor (empFor W) := by
  refine ⟨?_⟩
  dsimp only [empFor]
  exact inferInstance

instance instSepPersistentForSepConj {W : WorldModel} {P Q : SepPropFor W}
    [hP : SepPersistentFor P] [hQ : SepPersistentFor Q] :
    SepPersistentFor (sepConjFor P Q) := by
  letI := hP.raw_pers
  letI := hQ.raw_pers
  refine ⟨?_⟩
  dsimp only [sepConjFor]
  exact inferInstance

/-! ## 2. Universal CPU & Pluggable OS Resource Assertions -/

/-- Exclusive ownership of the architectural AArch64 register bank (`x0`–`x30`, `sp`, NZCV, SIMD). -/
def regsOwnFor (W : WorldModel) (rb : MachineRegs) : SepPropFor W :=
  ⟨ownCpuFragFor W (cpuFragRegs rb)⟩

/-- Fractional/persistent ownership of `TPIDR_EL0`. -/
def tpidrOwnFor (W : WorldModel) (dq : Dfrac) (tp : BitVec 64) : SepPropFor W :=
  ⟨ownCpuFragFor W (cpuFragTpidr (dfracToIris dq) tp)⟩

/-- Fractional/persistent ownership of initialized data bytes `[addr, addr + bs.length)`. -/
def ptsToFor (W : WorldModel) (addr : BitVec 64) (dq : Dfrac) (bs : List (BitVec 8)) :
    SepPropFor W :=
  ⟨ownCpuFragFor W (cpuFragPtsTo addr (dfracToIris dq) bs)⟩

/-- Exclusive ownership of uninitialized writable bytes `[addr, addr + len)`. -/
def ptsToUninitFor (W : WorldModel) (addr : BitVec 64) (len : Nat) : SepPropFor W :=
  ⟨ownCpuFragFor W (cpuFragPtsToUninit addr len)⟩

/-- Persistent ownership of frozen read-execute instruction bytes `[addr, addr + bs.length)`. -/
def codeAtFor (W : WorldModel) (addr : BitVec 64) (bs : List (BitVec 8)) : SepPropFor W :=
  ⟨ownCpuFragFor W (cpuFragCodeAt addr bs)⟩

/-- Pluggable OS resource ownership for any `os : W.OsUR.Carrier`. -/
def osOwnFor (W : WorldModel) (os : W.OsUR.Carrier) : SepPropFor W :=
  ⟨ownOsFor W os⟩

/-- Exclusive stack space of `n` uninitialized bytes immediately below `sp`. -/
def StackBelowFor (W : WorldModel) (sp : BitVec 64) (n : Nat) : SepPropFor W :=
  sepConjFor (pureFor W (n ≤ sp.toNat)) (ptsToUninitFor W (sp - BitVec.ofNat 64 n) n)

instance instSepPersistentForCodeAt {W : WorldModel} {addr : BitVec 64} {bs : List (BitVec 8)} :
    SepPersistentFor (codeAtFor W addr bs) := by
  refine ⟨?_⟩
  haveI : Iris.CMRA.CoreId
      (machineFragWorldFor W (MachineFragFor.ofCpuOs (cpuFragCodeAt addr bs) Iris.UCMRA.unit)) :=
    coreId_cpuFragCodeAtFor W addr bs
  dsimp only [codeAtFor, ownCpuFragFor, ownFragFor]
  exact inferInstance

instance instSepPersistentForPtsToDiscarded {W : WorldModel} {addr : BitVec 64}
    {bs : List (BitVec 8)} :
    SepPersistentFor (ptsToFor W addr .discarded bs) := by
  refine ⟨?_⟩
  haveI : Iris.CMRA.CoreId
      (machineFragWorldFor W (MachineFragFor.ofCpuOs (cpuFragPtsTo addr .discard bs) Iris.UCMRA.unit)) :=
    coreId_cpuFragPtsTo_discardFor W addr bs
  dsimp only [ptsToFor, dfracToIris, ownCpuFragFor, ownFragFor]
  exact inferInstance

instance instSepPersistentForTpidrDiscarded {W : WorldModel} {tp : BitVec 64} :
    SepPersistentFor (tpidrOwnFor W .discarded tp) := by
  refine ⟨?_⟩
  haveI : Iris.CMRA.CoreId
      (machineFragWorldFor W (MachineFragFor.ofCpuOs (cpuFragTpidr .discard tp) Iris.UCMRA.unit)) :=
    coreId_cpuFragTpidr_discardFor W tp
  dsimp only [tpidrOwnFor, dfracToIris, ownCpuFragFor, ownFragFor]
  exact inferInstance

theorem osOwnFor_op (W : WorldModel) (o1 o2 : W.OsUR.Carrier) :
    osOwnFor W (W.OsUR.op o1 o2) = sepConjFor (osOwnFor W o1) (osOwnFor W o2) := by
  unfold osOwnFor sepConjFor
  exact congrArg SepPropFor.mk (ownOsFor_op W o1 o2)

theorem osOwnFor_unit (W : WorldModel) :
    osOwnFor W W.OsUR.unit = empFor W := by
  unfold osOwnFor empFor ownOsFor
  have h : (MachineFragFor.ofCpuOs {} ⟨W.OsUR.unit⟩ : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) =
      Iris.UCMRA.unit := rfl
  rw [h]
  exact congrArg SepPropFor.mk (ownFragFor_unit W)

theorem codeAtFor_append (W : WorldModel) (addr : BitVec 64) (bs1 bs2 : List (BitVec 8))
    (h : bs1.length + bs2.length ≤ 2 ^ 64) :
    codeAtFor W addr (bs1 ++ bs2) =
      sepConjFor (codeAtFor W addr bs1) (codeAtFor W (addr + BitVec.ofNat 64 bs1.length) bs2) := by
  have hcpu : cpuFragCodeAt addr (bs1 ++ bs2) =
      cpuFragCodeAt addr bs1 • cpuFragCodeAt (addr + BitVec.ofNat 64 bs1.length) bs2 :=
    congrArg MachineFragFor.cpu (fragCodeAt_append h)
  unfold codeAtFor sepConjFor
  rw [hcpu]
  exact congrArg SepPropFor.mk (ownCpuFragFor_op W _ _)

theorem ptsToUninitFor_zero (W : WorldModel) (addr : BitVec 64) :
    ptsToUninitFor W addr 0 = empFor W := by
  have hcpu : cpuFragPtsToUninit addr 0 = {} :=
    CpuFrag.ext rfl rfl (funext fun a => by simp [cpuFragPtsToUninit]) rfl rfl
  unfold ptsToUninitFor empFor ownCpuFragFor
  rw [hcpu]
  exact congrArg SepPropFor.mk (ownFragFor_unit W)

theorem stackBelowFor_zero (W : WorldModel) (sp : BitVec 64) :
    StackBelowFor W sp 0 = empFor W := by
  unfold StackBelowFor
  rw [ptsToUninitFor_zero]
  exact EntailsFor.antisymm
    (sepConjFor_elim_right _ _)
    (pureFor_sepConj_intro_left (Nat.zero_le _) EntailsFor.rfl)

/-! ## 3. Sealed Execution Judgments (`ReachesFor`, `ReachesOrRunsForever`, `SafeForHorizon`, `SafeForever`) -/

/-- Sealed stopping reachability over any `MachineModel`. -/
def ReachesFor (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (pc : BitVec 64)
    (P : SepPropFor M.world) (Q : BitVec 64 → SepPropFor M.world) : Prop :=
  ReachesRawFor M prefixOk onExit pc P.raw (fun pc' => (Q pc').raw)

/-- Sealed reactive/partial reachability over any `MachineModel`: either reaches `Q pc'` safely
    or runs forever maintaining `prefixOk` (and `onExit` on any terminating branch). -/
def ReachesOrRunsForever (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (pc : BitVec 64)
    (P : SepPropFor M.world) (Q : BitVec 64 → SepPropFor M.world) : Prop :=
  ReachesOrRunsForeverRaw M prefixOk onExit pc P.raw (fun pc' => (Q pc').raw)

/-- Sealed step-indexed reactive safety for horizon `k : Nat`. -/
def SafeForHorizon (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (k : Nat) (pc : BitVec 64) (P : SepPropFor M.world) : Prop :=
  P.raw ⊢ ExecAtInfRawFor M prefixOk onExit k pc

/-- Sealed reactive/non-terminating all-horizons safety (`∀ k, SafeForHorizon ... k pc P`). -/
def SafeForever (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (pc : BitVec 64) (P : SepPropFor M.world) : Prop :=
  SafeForeverRaw M prefixOk onExit pc P.raw

theorem ReachesFor.refl {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : SepPropFor M.world} {Q : BitVec 64 → SepPropFor M.world}
    (h : EntailsFor P (Q pc)) :
    ReachesFor M prefixOk onExit pc P Q :=
  ReachesRawFor.refl h

theorem ReachesFor.conseq {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P P' : SepPropFor M.world} {Q Q' : BitVec 64 → SepPropFor M.world}
    (hpre : EntailsFor P' P) (hpost : ∀ pc', EntailsFor (Q pc') (Q' pc'))
    (h : ReachesFor M prefixOk onExit pc P Q) :
    ReachesFor M prefixOk onExit pc P' Q' :=
  ReachesRawFor.conseq hpre hpost h

theorem ReachesFor.frame {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : SepPropFor M.world} {Q : BitVec 64 → SepPropFor M.world}
    (R : SepPropFor M.world)
    (h : ReachesFor M prefixOk onExit pc P Q) :
    ReachesFor M prefixOk onExit pc (sepConjFor P R) (fun pc' => sepConjFor (Q pc') R) :=
  ReachesRawFor.frame R.raw h

theorem ReachesFor.bind {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : SepPropFor M.world} {Q R : BitVec 64 → SepPropFor M.world}
    (h1 : ReachesFor M prefixOk onExit pc P Q)
    (h2 : ∀ pc', ReachesFor M prefixOk onExit pc' (Q pc') R) :
    ReachesFor M prefixOk onExit pc P R :=
  ReachesRawFor.bind h1 h2

theorem ReachesFor.exists_pre {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64} {α : Type}
    {P : α → SepPropFor M.world} {Q : BitVec 64 → SepPropFor M.world}
    (h : ∀ a, ReachesFor M prefixOk onExit pc (P a) Q) :
    ReachesFor M prefixOk onExit pc (sepExistsFor P) Q :=
  ReachesRawFor.exists_pre h

theorem ReachesFor.pure_pre {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64} {φ : Prop}
    {P : SepPropFor M.world} {Q : BitVec 64 → SepPropFor M.world}
    (h : φ → ReachesFor M prefixOk onExit pc P Q) :
    ReachesFor M prefixOk onExit pc (sepConjFor (pureFor M.world φ) P) Q :=
  ReachesRawFor.pure_pre h

/-- Unconditional lifting of stopping `ReachesFor` into `ReachesOrRunsForever`. -/
theorem ReachesFor.to_reachesOrRunsForever {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : SepPropFor M.world} {Q : BitVec 64 → SepPropFor M.world}
    (h : ReachesFor M prefixOk onExit pc P Q) :
    ReachesOrRunsForever M prefixOk onExit pc P Q :=
  ReachesRawFor.to_reachesOrRunsForever h

theorem ReachesOrRunsForever.bind_reaches {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : SepPropFor M.world} {Q R : BitVec 64 → SepPropFor M.world}
    (h1 : ReachesFor M prefixOk onExit pc P Q)
    (h2 : ∀ pc', ReachesOrRunsForever M prefixOk onExit pc' (Q pc') R) :
    ReachesOrRunsForever M prefixOk onExit pc P R :=
  ReachesOrRunsForeverRaw.bind_reaches h1 h2

theorem SafeForHorizon.zero {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64} {P : SepPropFor M.world} :
    SafeForHorizon M prefixOk onExit 0 pc P :=
  ExecAtInfRawFor.zero

theorem SafeForHorizon.anti_mono {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k1 k2 : Nat} {pc : BitVec 64} {P : SepPropFor M.world}
    (hle : k1 ≤ k2) (h : SafeForHorizon M prefixOk onExit k2 pc P) :
    SafeForHorizon M prefixOk onExit k1 pc P :=
  Iris.BI.BIBase.Entails.trans h (ExecAtInfRawFor.anti_mono hle)

theorem SafeForHorizon.conseq {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {pc : BitVec 64} {P P' : SepPropFor M.world}
    (hpre : EntailsFor P' P) (h : SafeForHorizon M prefixOk onExit k pc P) :
    SafeForHorizon M prefixOk onExit k pc P' :=
  Iris.BI.BIBase.Entails.trans hpre h

theorem SafeForHorizon.exists_pre {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {pc : BitVec 64} {α : Type}
    {P : α → SepPropFor M.world}
    (h : ∀ a, SafeForHorizon M prefixOk onExit k pc (P a)) :
    SafeForHorizon M prefixOk onExit k pc (sepExistsFor P) :=
  Iris.BI.exists_elim h

theorem SafeForHorizon.pure_pre {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {pc : BitVec 64} {φ : Prop}
    {P : SepPropFor M.world}
    (h : φ → SafeForHorizon M prefixOk onExit k pc P) :
    SafeForHorizon M prefixOk onExit k pc (sepConjFor (pureFor M.world φ) P) :=
  pure_sep_elim_l_for h

/-- Prepend any terminating `ReachesFor` segment before a horizon-`k` continuation. -/
theorem SafeForHorizon.prepend_reaches {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {pc : BitVec 64}
    {P : SepPropFor M.world} {Q : BitVec 64 → SepPropFor M.world}
    (h1 : ReachesFor M prefixOk onExit pc P Q)
    (h2 : ∀ pc', SafeForHorizon M prefixOk onExit k pc' (Q pc')) :
    SafeForHorizon M prefixOk onExit k pc P := by
  have hcont : Iris.BI.BIBase.Entails (Iris.BI.BIBase.emp : Iris.UPred (WorldURFor M.world))
      (Iris.BI.BIBase.forall fun pc' =>
        Iris.BI.BIBase.wand (Q pc').raw (ExecAtInfRawFor M prefixOk onExit k pc')) :=
    Iris.BI.forall_intro fun pc' =>
      Iris.BI.wand_intro (Iris.BI.emp_sep.mp.trans (h2 pc'))
  exact Iris.BI.sep_emp.mpr.trans ((Iris.BI.sep_mono .rfl hcont).trans (h1.to_reachesOrRunsForever k))

theorem SafeForever.prepend_reaches {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc : BitVec 64}
    {P : SepPropFor M.world} {Q : BitVec 64 → SepPropFor M.world}
    (h1 : ReachesFor M prefixOk onExit pc P Q)
    (h2 : ∀ pc', SafeForever M prefixOk onExit pc' (Q pc')) :
    SafeForever M prefixOk onExit pc P :=
  SafeForeverRaw.prepend_reaches h1 h2

/-- **Sealed Coinductive Loop Rule**: if each iteration of `Inv a pc` takes at least one
    productive step (`k → k + 1`, using `SafeForHorizon.step_pure_succ` or
    `SafeForHorizon.step_os_event_succ`, with any number of terminating `ReachesFor` /
    `AbiCallOkFor` callees prepended via `SafeForHorizon.prepend_reaches`), then `SafeForever`
    holds for all horizons. -/
theorem SafeForever.coind_loop {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {α : Type}
    (Inv : α → BitVec 64 → SepPropFor M.world)
    (hstep : ∀ k a pc,
      (∀ a' pc', SafeForHorizon M prefixOk onExit k pc' (Inv a' pc')) →
      SafeForHorizon M prefixOk onExit (k + 1) pc (Inv a pc)) :
    ∀ a pc, SafeForever M prefixOk onExit pc (Inv a pc) := by
  have hall : ∀ k a pc, SafeForHorizon M prefixOk onExit k pc (Inv a pc) := by
    intro k
    induction k with
    | zero => intro a pc; exact SafeForHorizon.zero
    | succ k ih => intro a pc; exact hstep k a pc ih
  intro a pc k
  exact hall k a pc

/-! ## 4. Universal CPU & Pluggable OS Event Step Rules -/

/-- Universal OS-independent architectural AArch64 pure instruction step for `ReachesFor`. -/
theorem ReachesFor.step_pure {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {pc nextPc : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {P : SepPropFor M.world} {Q : BitVec 64 → SepPropFor M.world}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb'))
    (hcont : ReachesFor M prefixOk onExit nextPc
      (sepConjFor (codeAtFor M.world pc (leBytes32 word))
        (sepConjFor (regsOwnFor M.world rb') P)) Q) :
    ReachesFor M prefixOk onExit pc
      (sepConjFor (codeAtFor M.world pc (leBytes32 word))
        (sepConjFor (regsOwnFor M.world rb) P)) Q :=
  ReachesRawFor.step_pure halign hdec heval hcont

/-- Universal OS-independent step-productive (`k → k + 1`) pure AArch64 instruction step for
    `SafeForHorizon`. -/
theorem SafeForHorizon.step_pure_succ {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {pc nextPc : BitVec 64}
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {P : SepPropFor M.world}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : evalPureInstr? pc inst rb = some (nextPc, rb'))
    (hcont : SafeForHorizon M prefixOk onExit k nextPc
      (sepConjFor (codeAtFor M.world pc (leBytes32 word))
        (sepConjFor (regsOwnFor M.world rb') P))) :
    SafeForHorizon M prefixOk onExit (k + 1) pc
      (sepConjFor (codeAtFor M.world pc (leBytes32 word))
        (sepConjFor (regsOwnFor M.world rb) P)) := by
  let C := (codeAtFor M.world pc (leBytes32 word)).raw
  have hdup : Iris.BI.BIBase.Entails C (Iris.BI.BIBase.sep C C) := by
    haveI : Iris.CMRA.CoreId
        (machineFragWorldFor M.world (MachineFragFor.ofCpuOs (cpuFragCodeAt pc (leBytes32 word)) Iris.UCMRA.unit)) :=
      coreId_cpuFragCodeAtFor M.world pc (leBytes32 word)
    dsimp only [C, codeAtFor, ownCpuFragFor, ownFragFor]
    exact (Iris.BI.and_intro (Iris.BI.persistent (P := UPred.ownM _)) .rfl).trans
      (Iris.BI.persistently_and_imp_sep.trans (Iris.BI.sep_mono_left Iris.BI.persistently_elim))
  have h1 :
      Iris.BI.BIBase.Entails
        (Iris.BI.BIBase.sep C (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb)) P.raw))
        (Iris.BI.BIBase.sep C (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb))
          (Iris.BI.BIBase.wand (ownCpuFragFor M.world (cpuFragRegs rb'))
            (ExecAtInfRawFor M prefixOk onExit k nextPc)))) := by
    refine (Iris.BI.sep_mono hdup .rfl).trans ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    refine Iris.BI.sep_mono .rfl ?_
    refine Iris.BI.sep_assoc.mpr.trans ?_
    refine (Iris.BI.sep_mono Iris.BI.sep_symm .rfl).trans ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    refine Iris.BI.sep_mono .rfl ?_
    refine Iris.BI.wand_intro ?_
    refine Iris.BI.sep_assoc.mp.trans ?_
    refine (Iris.BI.sep_mono .rfl Iris.BI.sep_symm).trans ?_
    exact hcont
  exact h1.trans (ExecAtInfRawFor.step_pure_succ halign hdec heval)

/-- Pluggable OS / MMIO / hypercall / interrupt 1-step transition rule for `SafeForHorizon`
    (`k → k + 1`), updating `(rb, os) ↦ (rb', os')` while framing all untouched `CpuFrag`
    and `M.world.OsUR` resources and checking `prefixOk (tr ++ ev.toList)` across all
    non-deterministic successors `M.sem.step s ev s'`. -/
theorem SafeForHorizon.step_os_event_succ {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {pc : BitVec 64}
    {rb : MachineRegs} {os : M.world.OsUR.Carrier}
    {P : SepPropFor M.world}
    {Q : BitVec 64 → MachineRegs → M.world.OsUR.Carrier → Prop}
    (hstep : ∀ (tr : List M.Event) (s : M.world.State),
      M.world.stateInv s →
      M.sem.isRunning s →
      (M.world.cpuOf s).pc = pc →
      (M.world.cpuOf s).regs = rb →
      M.world.osRel s os →
      prefixOk tr →
      (∃ ev s', M.sem.step s ev s') ∧
      ∀ ev s', M.sem.step s ev s' →
        prefixOk (tr ++ ev.toList) ∧
        ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
         (M.sem.isRunning s' ∧
          M.world.stateInv s' ∧
          (M.world.cpuOf s').mem = (M.world.cpuOf s).mem ∧
          (M.world.cpuOf s').tpidrEl0 = (M.world.cpuOf s).tpidrEl0 ∧
          (M.world.cpuOf s').exclFails = (M.world.cpuOf s).exclFails ∧
          ∃ os', Q (M.world.cpuOf s').pc (M.world.cpuOf s').regs os' ∧
            ∀ bos, M.world.osRel s (M.world.OsUR.op os bos) →
                   M.world.osRel s' (M.world.OsUR.op os' bos))))
    (hcont : ∀ pc' rb' os', Q pc' rb' os' →
      SafeForHorizon M prefixOk onExit k pc'
        (sepConjFor (regsOwnFor M.world rb') (sepConjFor (osOwnFor M.world os') P))) :
    SafeForHorizon M prefixOk onExit (k + 1) pc
      (sepConjFor (regsOwnFor M.world rb) (sepConjFor (osOwnFor M.world os) P)) := by
  let Qraw : BitVec 64 → Iris.UPred (WorldURFor M.world) := fun pc' =>
    Iris.BI.BIBase.exists fun rb' => Iris.BI.BIBase.exists fun os' =>
      Iris.BI.BIBase.sep (Iris.BI.BIBase.pure (Q pc' rb' os'))
        (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb')) (ownOsFor M.world os'))
  have hraw_step : ∀ (tr : List M.Event) (s : M.world.State),
      M.sem.isRunning s → (M.world.cpuOf s).pc = pc → prefixOk tr →
      Iris.BI.BIBase.Entails
        (Iris.BI.BIBase.sep (StateInterpFor M.world s)
          (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb)) (ownOsFor M.world os)))
        (Iris.BUpd.bupd (Iris.BI.BIBase.sep
          (Iris.BI.BIBase.pure
            ((∃ ev s', M.sem.step s ev s') ∧
              ∀ ev s', M.sem.step s ev s' →
                prefixOk (tr ++ ev.toList) ∧
                ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
                 (M.sem.isRunning s' ∧ ∃ nextPc, (M.world.cpuOf s').pc = nextPc))))
          (Iris.BI.BIBase.forall fun ev => Iris.BI.BIBase.forall fun s' =>
            Iris.BI.BIBase.wand (Iris.BI.BIBase.pure (M.sem.step s ev s' ∧ M.sem.isRunning s'))
              (Iris.BUpd.bupd (Iris.BI.BIBase.sep (StateInterpFor M.world s')
                (Qraw (M.world.cpuOf s').pc)))))) := by
    intro tr s hrun hpc hpref
    have hcomb :
        Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb)) (ownOsFor M.world os) =
        ownFragFor M.world (MachineFragFor.ofCpuOs (cpuFragRegs rb) ⟨os⟩) := by
      unfold ownCpuFragFor ownOsFor
      rw [← ownFragFor_op]
      congr 1
      exact MachineFragFor.ext_cpu_os
        (by change cpuFragRegs rb • ({} : CpuFrag) = cpuFragRegs rb
            exact Iris.CMRA.comm.trans Iris.UCMRA.unit_left_id)
        (by change (Iris.UCMRA.unit : DiscreteUCMRA.Wrap M.world.OsUR) • DiscreteUCMRA.Wrap.mk os =
              DiscreteUCMRA.Wrap.mk os
            exact Iris.UCMRA.unit_left_id)
    rw [hcomb]
    refine (assert_pure_l_for (stateInterpFor_ownFragFor_rel M.world s _)).trans ?_
    refine pure_sep_elim_l_for fun ⟨hinv, hcpu, hos⟩ => ?_
    have hrb : (M.world.cpuOf s).regs = rb := hcpu.1
    obtain ⟨hprog, hall⟩ := hstep tr s hinv hrun hpc hrb hos hpref
    have hprog_all : (∃ ev s', M.sem.step s ev s') ∧
        ∀ ev s', M.sem.step s ev s' →
          prefixOk (tr ++ ev.toList) ∧
          ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
           (M.sem.isRunning s' ∧ ∃ nextPc, (M.world.cpuOf s').pc = nextPc)) := by
      refine ⟨hprog, fun ev s' hs' => ?_⟩
      obtain ⟨hpref', hcase⟩ := hall ev s' hs'
      refine ⟨hpref', ?_⟩
      rcases hcase with hex | ⟨hrun', _⟩
      · exact Or.inl hex
      · exact Or.inr ⟨hrun', (M.world.cpuOf s').pc, rfl⟩
    refine (pure_sep_intro_l_for hprog_all ?_).trans Iris.BIUpdate.intro
    refine Iris.BI.forall_intro fun ev => Iris.BI.forall_intro fun s' => Iris.BI.wand_intro ?_
    refine Iris.BI.sep_symm.trans (pure_sep_elim_l_for fun ⟨hs', hrun'⟩ => ?_)
    obtain ⟨_, hcase⟩ := hall ev s' hs'
    rcases hcase with ⟨out, hterm, _⟩ | ⟨_, hinv', hmem', htp', hexcl', os', hq', hos_upd⟩
    · exact False.elim (M.sem.running_not_terminated _ _ hrun' hterm)
    · have hupd := stateInterpFor_frame_update M.world s s'
        (MachineFragFor.ofCpuOs (cpuFragRegs rb) ⟨os⟩)
        (MachineFragFor.ofCpuOs (cpuFragRegs (M.world.cpuOf s').regs) ⟨os'⟩)
        (fun bf _ hcpu_bf hos_bf => by
          refine ⟨hinv', ?_, hos_upd bf.os.val hos_bf⟩
          rcases hcpu_bf with ⟨hr, htp_bf, hd, hc, hex⟩
          obtain ⟨hbc_none, _⟩ := exclOptRel_op_some_frame_none
            (show ExclOptRel (fun r => (M.world.cpuOf s).regs = r)
              ((cpuFragRegs rb).regs • bf.cpu.regs) from hr)
          refine ⟨?_, by rw [htp']; exact htp_bf, by rw [hmem']; exact hd,
                  by rw [hmem']; exact hc, by rw [hexcl']; exact hex⟩
          change ExclOptRel (fun r => (M.world.cpuOf s').regs = r)
            (some (Iris.Excl.excl ⟨(M.world.cpuOf s').regs⟩) • bf.cpu.regs)
          rw [hbc_none]; rfl)
      refine hupd.trans (Iris.BIUpdate.mono ?_)
      refine Iris.BI.sep_mono .rfl ?_
      have hsplit :
          ownFragFor M.world (MachineFragFor.ofCpuOs (cpuFragRegs (M.world.cpuOf s').regs) ⟨os'⟩) =
          Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs (M.world.cpuOf s').regs))
            (ownOsFor M.world os') := by
        unfold ownCpuFragFor ownOsFor
        rw [← ownFragFor_op]
        congr 1
        exact MachineFragFor.ext_cpu_os
          (by change cpuFragRegs (M.world.cpuOf s').regs = cpuFragRegs (M.world.cpuOf s').regs • ({} : CpuFrag)
              exact (Iris.CMRA.comm.trans Iris.UCMRA.unit_left_id).symm)
          (by change (DiscreteUCMRA.Wrap.mk os' : DiscreteUCMRA.Wrap M.world.OsUR) =
                (Iris.UCMRA.unit : DiscreteUCMRA.Wrap M.world.OsUR) • DiscreteUCMRA.Wrap.mk os'
              exact Iris.UCMRA.unit_left_id.symm)
      rw [hsplit]
      refine (pure_sep_intro_l_for hq' .rfl).trans ?_
      refine (Iris.BI.exists_intro (Ψ := fun os'' =>
        Iris.BI.BIBase.sep (Iris.BI.BIBase.pure (Q (M.world.cpuOf s').pc (M.world.cpuOf s').regs os''))
          (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs (M.world.cpuOf s').regs))
            (ownOsFor M.world os''))) os').trans ?_
      exact Iris.BI.exists_intro (Ψ := fun rb'' => Iris.BI.BIBase.exists fun os'' =>
        Iris.BI.BIBase.sep (Iris.BI.BIBase.pure (Q (M.world.cpuOf s').pc rb'' os''))
          (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb''))
            (ownOsFor M.world os''))) (M.world.cpuOf s').regs
  have hcont_raw :
      Iris.BI.BIBase.Entails P.raw
        (Iris.BI.BIBase.forall fun nextPc =>
          Iris.BI.BIBase.wand (Qraw nextPc) (ExecAtInfRawFor M prefixOk onExit k nextPc)) := by
    refine Iris.BI.forall_intro fun nextPc => Iris.BI.wand_intro ?_
    refine Iris.BI.sep_symm.trans ?_
    refine Iris.BI.sep_exists_right.mp.trans (Iris.BI.exists_elim fun rb' => ?_)
    refine Iris.BI.sep_exists_right.mp.trans (Iris.BI.exists_elim fun os' => ?_)
    refine Iris.BI.sep_assoc.mp.trans (pure_sep_elim_l_for fun hq => ?_)
    exact Iris.BI.sep_assoc.mp.trans (hcont nextPc rb' os' hq)
  exact (Iris.BI.sep_assoc.mpr.trans (Iris.BI.sep_mono .rfl hcont_raw)).trans
    (ExecAtInfRawFor.step_raw_event_succ hraw_step)

/-- Code-bearing OS / MMIO / syscall / hypercall 1-step transition rule for `SafeForHorizon`
    (`k → k + 1`): identical to `step_os_event_succ` except it carries `codeAtFor pc (leBytes32 word)`
    in the precondition, hands `canExec pc 4 = true` and `read32 pc = word` directly to `hstep`,
    and preserves `codeAtFor` into the continuation `hcont`. -/
theorem SafeForHorizon.step_code_os_event_succ {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat} {pc : BitVec 64} {word : BitVec 32}
    {rb : MachineRegs} {os : M.world.OsUR.Carrier}
    {P : SepPropFor M.world}
    {Q : BitVec 64 → MachineRegs → M.world.OsUR.Carrier → Prop}
    (hstep : ∀ (tr : List M.Event) (s : M.world.State),
      M.world.stateInv s →
      M.sem.isRunning s →
      (M.world.cpuOf s).pc = pc →
      (M.world.cpuOf s).mem.canExec pc 4 = true →
      (M.world.cpuOf s).mem.read32 pc = word →
      (M.world.cpuOf s).regs = rb →
      M.world.osRel s os →
      prefixOk tr →
      (∃ ev s', M.sem.step s ev s') ∧
      ∀ ev s', M.sem.step s ev s' →
        prefixOk (tr ++ ev.toList) ∧
        ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
         (M.sem.isRunning s' ∧
          M.world.stateInv s' ∧
          (M.world.cpuOf s').mem = (M.world.cpuOf s).mem ∧
          (M.world.cpuOf s').tpidrEl0 = (M.world.cpuOf s).tpidrEl0 ∧
          (M.world.cpuOf s').exclFails = (M.world.cpuOf s).exclFails ∧
          ∃ os', Q (M.world.cpuOf s').pc (M.world.cpuOf s').regs os' ∧
            ∀ bos, M.world.osRel s (M.world.OsUR.op os bos) →
                   M.world.osRel s' (M.world.OsUR.op os' bos))))
    (hcont : ∀ pc' rb' os', Q pc' rb' os' →
      SafeForHorizon M prefixOk onExit k pc'
        (sepConjFor (codeAtFor M.world pc (leBytes32 word))
          (sepConjFor (regsOwnFor M.world rb') (sepConjFor (osOwnFor M.world os') P)))) :
    SafeForHorizon M prefixOk onExit (k + 1) pc
      (sepConjFor (codeAtFor M.world pc (leBytes32 word))
        (sepConjFor (regsOwnFor M.world rb) (sepConjFor (osOwnFor M.world os) P))) := by
  let Qraw : BitVec 64 → Iris.UPred (WorldURFor M.world) := fun pc' =>
    Iris.BI.BIBase.exists fun rb' => Iris.BI.BIBase.exists fun os' =>
      Iris.BI.BIBase.sep (Iris.BI.BIBase.pure (Q pc' rb' os'))
        (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)))
          (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb')) (ownOsFor M.world os')))
  let fIn : MachineFragFor (DiscreteUCMRA.Wrap M.world.OsUR) :=
    MachineFragFor.ofCpuOs (cpuFragCodeAt pc (leBytes32 word) • cpuFragRegs rb) ⟨os⟩
  have hcomb_in :
      Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)))
        (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb)) (ownOsFor M.world os)) =
      ownFragFor M.world fIn := by
    unfold ownCpuFragFor ownOsFor
    rw [← ownFragFor_op, ← ownFragFor_op]
    congr 1
    exact MachineFragFor.ext_cpu_os
      (by change cpuFragCodeAt pc (leBytes32 word) • (cpuFragRegs rb • ({} : CpuFrag)) =
            cpuFragCodeAt pc (leBytes32 word) • cpuFragRegs rb
          rw [show ({} : CpuFrag) = Iris.UCMRA.unit from rfl, Iris.CMRA.comm (x := cpuFragRegs rb),
              Iris.UCMRA.unit_left_id])
      (by change (Iris.UCMRA.unit : DiscreteUCMRA.Wrap M.world.OsUR) •
            ((Iris.UCMRA.unit : DiscreteUCMRA.Wrap M.world.OsUR) • DiscreteUCMRA.Wrap.mk os) =
              DiscreteUCMRA.Wrap.mk os
          rw [Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id])
  have hraw_step : ∀ (tr : List M.Event) (s : M.world.State),
      M.sem.isRunning s → (M.world.cpuOf s).pc = pc → prefixOk tr →
      Iris.BI.BIBase.Entails
        (Iris.BI.BIBase.sep (StateInterpFor M.world s) (ownFragFor M.world fIn))
        (Iris.BUpd.bupd (Iris.BI.BIBase.sep
          (Iris.BI.BIBase.pure
            ((∃ ev s', M.sem.step s ev s') ∧
              ∀ ev s', M.sem.step s ev s' →
                prefixOk (tr ++ ev.toList) ∧
                ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
                 (M.sem.isRunning s' ∧ ∃ nextPc, (M.world.cpuOf s').pc = nextPc))))
          (Iris.BI.BIBase.forall fun ev => Iris.BI.BIBase.forall fun s' =>
            Iris.BI.BIBase.wand (Iris.BI.BIBase.pure (M.sem.step s ev s' ∧ M.sem.isRunning s'))
              (Iris.BUpd.bupd (Iris.BI.BIBase.sep (StateInterpFor M.world s')
                (Qraw (M.world.cpuOf s').pc)))))) := by
    intro tr s hrun hpc hpref
    refine (assert_pure_l_for (stateInterpFor_ownFragFor_rel M.world s fIn)).trans ?_
    refine pure_sep_elim_l_for fun ⟨hinv, hcpu, hos⟩ => ?_
    have hcode_rel : CpuRelProp (M.world.cpuOf s) (cpuFragCodeAt pc (leBytes32 word)) :=
      cpuRelProp_mono_left hcpu
    obtain ⟨hcan, hread⟩ := cpuRelProp_codeAt_fetch hcode_rel
    have hregs_rel : CpuRelProp (M.world.cpuOf s) (cpuFragRegs rb) := by
      have hcpu0 : CpuRelProp (M.world.cpuOf s) (cpuFragCodeAt pc (leBytes32 word) • cpuFragRegs rb) := hcpu
      have hcpu' : CpuRelProp (M.world.cpuOf s) (cpuFragRegs rb • cpuFragCodeAt pc (leBytes32 word)) := by
        rwa [Iris.CMRA.comm] at hcpu0
      exact cpuRelProp_mono_left hcpu'
    have hrb : (M.world.cpuOf s).regs = rb := hregs_rel.1
    obtain ⟨hprog, hall⟩ := hstep tr s hinv hrun hpc hcan hread hrb hos hpref
    have hprog_all : (∃ ev s', M.sem.step s ev s') ∧
        ∀ ev s', M.sem.step s ev s' →
          prefixOk (tr ++ ev.toList) ∧
          ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
           (M.sem.isRunning s' ∧ ∃ nextPc, (M.world.cpuOf s').pc = nextPc)) := by
      refine ⟨hprog, fun ev s' hs' => ?_⟩
      obtain ⟨hpref', hcase⟩ := hall ev s' hs'
      refine ⟨hpref', ?_⟩
      rcases hcase with hex | ⟨hrun', _⟩
      · exact Or.inl hex
      · exact Or.inr ⟨hrun', (M.world.cpuOf s').pc, rfl⟩
    refine (pure_sep_intro_l_for hprog_all ?_).trans Iris.BIUpdate.intro
    refine Iris.BI.forall_intro fun ev => Iris.BI.forall_intro fun s' => Iris.BI.wand_intro ?_
    refine Iris.BI.sep_symm.trans (pure_sep_elim_l_for fun ⟨hs', hrun'⟩ => ?_)
    obtain ⟨_, hcase⟩ := hall ev s' hs'
    rcases hcase with ⟨out, hterm, _⟩ | ⟨_, hinv', hmem', htp', hexcl', os', hq', hos_upd⟩
    · exact False.elim (M.sem.running_not_terminated _ _ hrun' hterm)
    · let fOut : MachineFragFor (DiscreteUCMRA.Wrap M.world.OsUR) :=
        MachineFragFor.ofCpuOs (cpuFragCodeAt pc (leBytes32 word) • cpuFragRegs (M.world.cpuOf s').regs) ⟨os'⟩
      have hupd := stateInterpFor_frame_update M.world s s' fIn fOut
        (fun bf _ hcpu_bf hos_bf => by
          refine ⟨hinv', ?_, hos_upd bf.os.val hos_bf⟩
          rcases hcpu_bf with ⟨hr, htp_bf, hd, hc, hex⟩
          have hr' : ExclOptRel (fun r => (M.world.cpuOf s).regs = r)
              ((cpuFragRegs rb).regs • bf.cpu.regs) := by
            change ExclOptRel (fun r => (M.world.cpuOf s).regs = r)
              ((none • (cpuFragRegs rb).regs) • bf.cpu.regs) at hr
            exact hr
          obtain ⟨hbc_none, _⟩ := exclOptRel_op_some_frame_none hr'
          refine ⟨?_, by rw [htp']; exact htp_bf, by rw [hmem']; exact hd,
                  by rw [hmem']; exact hc, by rw [hexcl']; exact hex⟩
          change ExclOptRel (fun r => (M.world.cpuOf s').regs = r)
            (((none : Option (Iris.Excl (DiscreteVal MachineRegs))) •
              some (Iris.Excl.excl ⟨(M.world.cpuOf s').regs⟩)) • bf.cpu.regs)
          rw [hbc_none]; rfl)
      refine hupd.trans (Iris.BIUpdate.mono ?_)
      refine Iris.BI.sep_mono .rfl ?_
      have hsplit :
          ownFragFor M.world fOut =
          Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)))
            (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs (M.world.cpuOf s').regs))
              (ownOsFor M.world os')) := by
        unfold ownCpuFragFor ownOsFor
        rw [← ownFragFor_op, ← ownFragFor_op]
        congr 1
        exact MachineFragFor.ext_cpu_os
          (by change cpuFragCodeAt pc (leBytes32 word) • (cpuFragRegs (M.world.cpuOf s').regs) =
                cpuFragCodeAt pc (leBytes32 word) • (cpuFragRegs (M.world.cpuOf s').regs • ({} : CpuFrag))
              rw [show ({} : CpuFrag) = Iris.UCMRA.unit from rfl,
                  Iris.CMRA.comm (x := cpuFragRegs (M.world.cpuOf s').regs), Iris.UCMRA.unit_left_id])
          (by change (DiscreteUCMRA.Wrap.mk os' : DiscreteUCMRA.Wrap M.world.OsUR) =
                (Iris.UCMRA.unit : DiscreteUCMRA.Wrap M.world.OsUR) •
                  ((Iris.UCMRA.unit : DiscreteUCMRA.Wrap M.world.OsUR) • DiscreteUCMRA.Wrap.mk os')
              rw [Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id])
      rw [hsplit]
      refine (pure_sep_intro_l_for hq' .rfl).trans ?_
      refine (Iris.BI.exists_intro (Ψ := fun os'' =>
        Iris.BI.BIBase.sep (Iris.BI.BIBase.pure (Q (M.world.cpuOf s').pc (M.world.cpuOf s').regs os''))
          (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)))
            (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs (M.world.cpuOf s').regs))
              (ownOsFor M.world os'')))) os').trans ?_
      exact Iris.BI.exists_intro (Ψ := fun rb'' => Iris.BI.BIBase.exists fun os'' =>
        Iris.BI.BIBase.sep (Iris.BI.BIBase.pure (Q (M.world.cpuOf s').pc rb'' os''))
          (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)))
            (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb''))
              (ownOsFor M.world os'')))) (M.world.cpuOf s').regs
  have hcont_raw :
      Iris.BI.BIBase.Entails P.raw
        (Iris.BI.BIBase.forall fun nextPc =>
          Iris.BI.BIBase.wand (Qraw nextPc) (ExecAtInfRawFor M prefixOk onExit k nextPc)) := by
    refine Iris.BI.forall_intro fun nextPc => Iris.BI.wand_intro ?_
    refine Iris.BI.sep_symm.trans ?_
    refine Iris.BI.sep_exists_right.mp.trans (Iris.BI.exists_elim fun rb' => ?_)
    refine Iris.BI.sep_exists_right.mp.trans (Iris.BI.exists_elim fun os' => ?_)
    refine Iris.BI.sep_assoc.mp.trans (pure_sep_elim_l_for fun hq => ?_)
    refine Iris.BI.sep_assoc.mp.trans ?_
    refine (Iris.BI.sep_mono .rfl Iris.BI.sep_assoc.mp).trans ?_
    exact hcont nextPc rb' os' hq
  have hpre_raw :
      Iris.BI.BIBase.Entails
        (sepConjFor (codeAtFor M.world pc (leBytes32 word))
          (sepConjFor (regsOwnFor M.world rb) (sepConjFor (osOwnFor M.world os) P))).raw
        (Iris.BI.BIBase.sep (ownFragFor M.world fIn) P.raw) := by
    change Iris.BI.BIBase.Entails
      (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragCodeAt pc (leBytes32 word)))
        (Iris.BI.BIBase.sep (ownCpuFragFor M.world (cpuFragRegs rb))
          (Iris.BI.BIBase.sep (ownOsFor M.world os) P.raw)))
      (Iris.BI.BIBase.sep (ownFragFor M.world fIn) P.raw)
    rw [← hcomb_in]
    exact (Iris.BI.sep_mono .rfl Iris.BI.sep_assoc.mpr).trans Iris.BI.sep_assoc.mpr
  exact (hpre_raw.trans (Iris.BI.sep_mono .rfl hcont_raw)).trans
    (ExecAtInfRawFor.step_raw_event_succ hraw_step)

/-! ## 5. OS-Portable Subroutine Contracts (`AbiSpecFor` & `AbiCallOkFor`) -/

/-- OS-portable AArch64 AAPCS64 subroutine specification parameterized over any `W : WorldModel`. -/
structure AbiSpecFor (W : WorldModel) where
  stackNeed : Nat
  pre       : MachineRegs → SepPropFor W
  post      : MachineRegs → MachineRegs → SepPropFor W

/-- OS-portable subroutine call soundness (`AbiCallOkFor`): calling `entryPc` with `code`,
    `regsOwnFor rb`, `StackBelowFor rb.sp spec.stackNeed`, and `spec.pre rb` returns to `rb.x30`
    preserving callee-saved registers (`CalleeSavedPreserved rb rb'`) and `StackBelowFor`. -/
@[expose] def AbiCallOkFor (M : MachineModel) (prefixOk : List M.Event → Prop)
    (onExit : M.Outcome → Prop) (entryPc : BitVec 64)
    (code : SepPropFor M.world) (spec : AbiSpecFor M.world) : Prop :=
  ∀ (rb : MachineRegs) (stackAvail : Nat),
    spec.stackNeed ≤ stackAvail →
    rb.sp.toNat % 16 = 0 →
    ReachesFor M prefixOk onExit entryPc
      (sepConjFor code
        (sepConjFor (regsOwnFor M.world rb)
          (sepConjFor (StackBelowFor M.world rb.sp stackAvail) (spec.pre rb))))
      (fun pc' =>
        sepConjFor (pureFor M.world (pc' = rb.x30))
          (sepExistsFor fun rb' =>
            sepConjFor (pureFor M.world (CalleeSavedPreserved rb rb'))
              (sepConjFor (regsOwnFor M.world rb')
                (sepConjFor (StackBelowFor M.world rb.sp stackAvail) (spec.post rb rb')))))

private local instance {W : WorldModel} : Std.Associative (α := SepPropFor W) sepConjFor :=
  ⟨fun a b c => sepConjFor_assoc a b c⟩

private local instance {W : WorldModel} : Std.Commutative (α := SepPropFor W) sepConjFor :=
  ⟨fun a b => sepConjFor_comm a b⟩

/-- **Terminating-Callee-in-Reactive-Loop Composition (`AbiCallOkFor.step_bl_horizon`)**:
    executes a `BL` instruction to a terminating `AbiCallOkFor` callee inside a `SafeForHorizon`
    (and thus `SafeForever.coind_loop`) reactive server loop! -/
theorem AbiCallOkFor.step_bl_horizon {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {k : Nat}
    {pc target : BitVec 64} {word : BitVec 32} {offset : BitVec 64}
    {rb : MachineRegs} {stackAvail : Nat}
    {code R : SepPropFor M.world} [SepPersistentFor code]
    {spec : AbiSpecFor M.world}
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some (.bl offset))
    (htarget : pc + offset = target)
    (hstk : spec.stackNeed ≤ stackAvail)
    (hsp : rb.sp.toNat % 16 = 0)
    (hcallee : AbiCallOkFor M prefixOk onExit target code spec)
    (hcont : ∀ rb',
      CalleeSavedPreserved { rb with x30 := pc + 4#64 } rb' →
      SafeForHorizon M prefixOk onExit k (pc + 4#64)
        (sepConjFor (codeAtFor M.world pc (leBytes32 word))
          (sepConjFor code
            (sepConjFor (regsOwnFor M.world rb')
              (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                (sepConjFor (spec.post { rb with x30 := pc + 4#64 } rb') R)))))) :
    SafeForHorizon M prefixOk onExit (k + 1) pc
      (sepConjFor (codeAtFor M.world pc (leBytes32 word))
        (sepConjFor code
          (sepConjFor (regsOwnFor M.world rb)
            (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
              (sepConjFor (spec.pre { rb with x30 := pc + 4#64 }) R))))) := by
  let rbCall : MachineRegs := { rb with x30 := pc + 4#64 }
  have heval : evalPureInstr? pc (.bl offset) rb = some (target, rbCall) := by
    unfold evalPureInstr?
    dsimp only
    rw [htarget]
    rfl
  have hpre_swap :
      EntailsFor
        (sepConjFor (codeAtFor M.world pc (leBytes32 word))
          (sepConjFor code
            (sepConjFor (regsOwnFor M.world rb)
              (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                (sepConjFor (spec.pre rbCall) R)))))
        (sepConjFor (codeAtFor M.world pc (leBytes32 word))
          (sepConjFor (regsOwnFor M.world rb)
            (sepConjFor code
              (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                (sepConjFor (spec.pre rbCall) R))))) :=
    EntailsFor.of_eq (by ac_rfl)
  refine SafeForHorizon.conseq hpre_swap ?_
  refine SafeForHorizon.step_pure_succ halign hdec heval ?_
  have hcall_reach :=
    (hcallee rbCall stackAvail hstk hsp).frame
      (sepConjFor (codeAtFor M.world pc (leBytes32 word)) (sepConjFor code R))
  have hpre_call :
      EntailsFor
        (sepConjFor (codeAtFor M.world pc (leBytes32 word))
          (sepConjFor (regsOwnFor M.world rbCall)
            (sepConjFor code
              (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                (sepConjFor (spec.pre rbCall) R)))))
        (sepConjFor
          (sepConjFor code
            (sepConjFor (regsOwnFor M.world rbCall)
              (sepConjFor (StackBelowFor M.world rbCall.sp stackAvail) (spec.pre rbCall))))
          (sepConjFor (codeAtFor M.world pc (leBytes32 word)) (sepConjFor code R))) := by
    apply EntailsFor.of_eq
    have hdup : code = sepConjFor code code := persFor_dup code
    calc
      sepConjFor (codeAtFor M.world pc (leBytes32 word))
          (sepConjFor (regsOwnFor M.world rbCall)
            (sepConjFor code
              (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                (sepConjFor (spec.pre rbCall) R))))
        = sepConjFor (codeAtFor M.world pc (leBytes32 word))
            (sepConjFor (regsOwnFor M.world rbCall)
              (sepConjFor (sepConjFor code code)
                (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                  (sepConjFor (spec.pre rbCall) R)))) := by
            rw [← hdup]
      _ = sepConjFor
            (sepConjFor code
              (sepConjFor (regsOwnFor M.world rbCall)
                (sepConjFor (StackBelowFor M.world rbCall.sp stackAvail) (spec.pre rbCall))))
            (sepConjFor (codeAtFor M.world pc (leBytes32 word)) (sepConjFor code R)) := by
            change _ = sepConjFor
              (sepConjFor code
                (sepConjFor (regsOwnFor M.world rbCall)
                  (sepConjFor (StackBelowFor M.world rb.sp stackAvail) (spec.pre rbCall))))
              (sepConjFor (codeAtFor M.world pc (leBytes32 word)) (sepConjFor code R))
            ac_rfl
  refine SafeForHorizon.conseq hpre_call ?_
  refine SafeForHorizon.prepend_reaches hcall_reach fun pc' => ?_
  -- Unpack `pc' = pc + 4#64`, `rb'`, `CalleeSavedPreserved rbCall rb'`:
  have hret1 :
      EntailsFor
        (sepConjFor
          (sepConjFor (pureFor M.world (pc' = rbCall.x30))
            (sepExistsFor fun rb' =>
              sepConjFor (pureFor M.world (CalleeSavedPreserved rbCall rb'))
                (sepConjFor (regsOwnFor M.world rb')
                  (sepConjFor (StackBelowFor M.world rbCall.sp stackAvail) (spec.post rbCall rb')))))
          (sepConjFor (codeAtFor M.world pc (leBytes32 word)) (sepConjFor code R)))
        (sepConjFor (pureFor M.world (pc' = rbCall.x30))
          (sepExistsFor fun rb' =>
            sepConjFor (pureFor M.world (CalleeSavedPreserved rbCall rb'))
              (sepConjFor (codeAtFor M.world pc (leBytes32 word))
                (sepConjFor code
                  (sepConjFor (regsOwnFor M.world rb')
                    (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                      (sepConjFor (spec.post rbCall rb') R))))))) := by
    rw [sepConjFor_assoc]
    refine sepConjFor_mono EntailsFor.rfl ?_
    refine (Iris.BI.sep_exists_right.mp).trans (Iris.BI.exists_elim fun rb' => ?_)
    have heq :
        sepConjFor
          (sepConjFor (pureFor M.world (CalleeSavedPreserved rbCall rb'))
            (sepConjFor (regsOwnFor M.world rb')
              (sepConjFor (StackBelowFor M.world rbCall.sp stackAvail) (spec.post rbCall rb'))))
          (sepConjFor (codeAtFor M.world pc (leBytes32 word)) (sepConjFor code R)) =
        sepConjFor (pureFor M.world (CalleeSavedPreserved rbCall rb'))
          (sepConjFor (codeAtFor M.world pc (leBytes32 word))
            (sepConjFor code
              (sepConjFor (regsOwnFor M.world rb')
                (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                  (sepConjFor (spec.post rbCall rb') R))))) := by
      change sepConjFor
          (sepConjFor (pureFor M.world (CalleeSavedPreserved rbCall rb'))
            (sepConjFor (regsOwnFor M.world rb')
              (sepConjFor (StackBelowFor M.world rb.sp stackAvail) (spec.post rbCall rb'))))
          (sepConjFor (codeAtFor M.world pc (leBytes32 word)) (sepConjFor code R)) = _
      ac_rfl
    refine (EntailsFor.of_eq heq).trans
      (sepExistsFor_intro (fun rb'' =>
        sepConjFor (pureFor M.world (CalleeSavedPreserved rbCall rb''))
          (sepConjFor (codeAtFor M.world pc (leBytes32 word))
            (sepConjFor code
              (sepConjFor (regsOwnFor M.world rb'')
                (sepConjFor (StackBelowFor M.world rb.sp stackAvail)
                  (sepConjFor (spec.post rbCall rb'') R)))))) rb')
  refine SafeForHorizon.conseq hret1 ?_
  refine SafeForHorizon.pure_pre fun hpc' => ?_
  have hpc'_eq : pc' = pc + 4#64 := hpc'
  subst hpc'_eq
  refine SafeForHorizon.exists_pre fun rb' => ?_
  refine SafeForHorizon.pure_pre fun hcs => ?_
  exact hcont rb' hcs

/-! ## 6. End-to-End Adequacy & Linux Instantiation Bridges -/

/-- End-to-end adequacy of `ReachesFor` from an initial `(rb0, code, os0)` configuration. -/
theorem ReachesFor.adequate_cpu_os {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {tr0 : List M.Event} {s0 : M.world.State}
    {pc0 : BitVec 64} {rb0 : MachineRegs} {codeAddr : BitVec 64} {codeBytes : List (BitVec 8)}
    {os0 : M.world.OsUR.Carrier} {P : SepPropFor M.world}
    (hrun : M.sem.isRunning s0)
    (hpc : (M.world.cpuOf s0).pc = pc0)
    (hpref : prefixOk tr0)
    (hinv : M.world.stateInv s0)
    (hrb : (M.world.cpuOf s0).regs = rb0)
    (hcode_len : codeBytes.length ≤ 2 ^ 64)
    (hcode : ∀ (i : Nat) (hi : i < codeBytes.length),
      (M.world.cpuOf s0).mem.perm (codeAddr + BitVec.ofNat 64 i) = some .rx ∧
      (M.world.cpuOf s0).mem.metaReadable (codeAddr + BitVec.ofNat 64 i) = true ∧
      (M.world.cpuOf s0).mem.read8 (codeAddr + BitVec.ofNat 64 i) = codeBytes[i]'hi)
    (hos : M.world.osRel s0 os0)
    (hpre : EntailsFor
      (sepConjFor (codeAtFor M.world codeAddr codeBytes)
        (sepConjFor (regsOwnFor M.world rb0) (osOwnFor M.world os0))) P)
    (hreach : ReachesFor M prefixOk onExit pc0 P (fun _ => pureFor M.world False)) :
    SafeRunUntil M prefixOk onExit (fun _ _ => False) tr0 s0 := by
  let f0 : MachineFragFor (DiscreteUCMRA.Wrap M.world.OsUR) :=
    MachineFragFor.ofCpuOs (cpuFragCodeAt codeAddr codeBytes • cpuFragRegs rb0) ⟨os0⟩
  have hcpu : CpuRelProp (M.world.cpuOf s0) f0.cpu := by
    refine ⟨hrb, trivial, (fun _ _ h => nomatch h), ?_, (fun _ h => nomatch h)⟩
    intro a ag hag
    have hag' : (cpuFragCodeAt codeAddr codeBytes).codeMem a = some ag := by
      change (cpuFragCodeAt codeAddr codeBytes).codeMem a • none = some ag at hag
      exact (Iris.CMRA.comm.trans Iris.UCMRA.unit_left_id).symm.trans hag
    simp only [cpuFragCodeAt, hcode_len, ↓reduceIte] at hag'
    split at hag'
    · rename_i hIdx
      injection hag' with hag_eq
      have ha_eq : codeAddr + BitVec.ofNat 64 (a - codeAddr).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm codeAddr, BitVec.sub_add_cancel]
      obtain ⟨hperm, hnlf, hr8⟩ := hcode (a - codeAddr).toNat hIdx
      rw [ha_eq] at hperm hnlf hr8
      exact ⟨codeBytes[(a - codeAddr).toNat]'hIdx, hag_eq.symm, hperm, hnlf, hr8⟩
    · cases hag'
  have hf0_eq :
      ownFragFor M.world f0 =
        (sepConjFor (codeAtFor M.world codeAddr codeBytes)
          (sepConjFor (regsOwnFor M.world rb0) (osOwnFor M.world os0))).raw := by
    unfold sepConjFor codeAtFor regsOwnFor osOwnFor ownCpuFragFor ownOsFor
    rw [← ownFragFor_op, ← ownFragFor_op]
    congr 1
    exact MachineFragFor.ext_cpu_os
      (by change cpuFragCodeAt codeAddr codeBytes • cpuFragRegs rb0 =
            cpuFragCodeAt codeAddr codeBytes • (cpuFragRegs rb0 • ({} : CpuFrag))
          rw [show ({} : CpuFrag) = Iris.UCMRA.unit from rfl,
              Iris.CMRA.comm (x := cpuFragRegs rb0), Iris.UCMRA.unit_left_id])
      (by change (DiscreteUCMRA.Wrap.mk os0 : DiscreteUCMRA.Wrap M.world.OsUR) =
            Iris.UCMRA.unit • (Iris.UCMRA.unit • DiscreteUCMRA.Wrap.mk os0)
          rw [Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id])
  have hreach_false : ReachesRawFor M prefixOk onExit pc0 P.raw (fun _ => Iris.BI.BIBase.pure False) :=
    ReachesRawFor.conseq .rfl (fun _ => Iris.BI.pure_elim' False.elim) hreach
  exact ReachesRawFor.adequate hrun hpc hpref hinv hcpu hos
    (by rw [hf0_eq]; exact hpre) hreach_false

/-- End-to-end reachability adequacy of `SafeForever` from an initial `(rb0, code, os0)` state:
    every state reachable from `(tr0, s0)` preserves `prefixOk` and never faults or gets stuck. -/
theorem SafeForever.adequate_reachable_cpu_os {M : MachineModel} {prefixOk : List M.Event → Prop}
    {onExit : M.Outcome → Prop} {tr0 tr' : List M.Event} {s0 s' : M.world.State}
    {pc0 : BitVec 64} {rb0 : MachineRegs} {codeAddr : BitVec 64} {codeBytes : List (BitVec 8)}
    {os0 : M.world.OsUR.Carrier} {P : SepPropFor M.world}
    (hrun : M.sem.isRunning s0)
    (hpc : (M.world.cpuOf s0).pc = pc0)
    (hpref : prefixOk tr0)
    (hinv : M.world.stateInv s0)
    (hrb : (M.world.cpuOf s0).regs = rb0)
    (hcode_len : codeBytes.length ≤ 2 ^ 64)
    (hcode : ∀ (i : Nat) (hi : i < codeBytes.length),
      (M.world.cpuOf s0).mem.perm (codeAddr + BitVec.ofNat 64 i) = some .rx ∧
      (M.world.cpuOf s0).mem.metaReadable (codeAddr + BitVec.ofNat 64 i) = true ∧
      (M.world.cpuOf s0).mem.read8 (codeAddr + BitVec.ofNat 64 i) = codeBytes[i]'hi)
    (hos : M.world.osRel s0 os0)
    (hpre : EntailsFor
      (sepConjFor (codeAtFor M.world codeAddr codeBytes)
        (sepConjFor (regsOwnFor M.world rb0) (osOwnFor M.world os0))) P)
    (hsafe : SafeForever M prefixOk onExit pc0 P)
    (hreach : Reachable M tr0 s0 tr' s') :
    prefixOk tr' ∧
      ((∃ out, M.sem.isTerminated s' out ∧ onExit out) ∨
       (M.sem.isRunning s' ∧ ∃ ev s'', M.sem.step s' ev s'')) := by
  let f0 : MachineFragFor (DiscreteUCMRA.Wrap M.world.OsUR) :=
    MachineFragFor.ofCpuOs (cpuFragCodeAt codeAddr codeBytes • cpuFragRegs rb0) ⟨os0⟩
  have hcpu : CpuRelProp (M.world.cpuOf s0) f0.cpu := by
    refine ⟨hrb, trivial, (fun _ _ h => nomatch h), ?_, (fun _ h => nomatch h)⟩
    intro a ag hag
    have hag' : (cpuFragCodeAt codeAddr codeBytes).codeMem a = some ag := by
      change (cpuFragCodeAt codeAddr codeBytes).codeMem a • none = some ag at hag
      exact (Iris.CMRA.comm.trans Iris.UCMRA.unit_left_id).symm.trans hag
    simp only [cpuFragCodeAt, hcode_len, ↓reduceIte] at hag'
    split at hag'
    · rename_i hIdx
      injection hag' with hag_eq
      have ha_eq : codeAddr + BitVec.ofNat 64 (a - codeAddr).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm codeAddr, BitVec.sub_add_cancel]
      obtain ⟨hperm, hnlf, hr8⟩ := hcode (a - codeAddr).toNat hIdx
      rw [ha_eq] at hperm hnlf hr8
      exact ⟨codeBytes[(a - codeAddr).toNat]'hIdx, hag_eq.symm, hperm, hnlf, hr8⟩
    · cases hag'
  have hf0_eq :
      ownFragFor M.world f0 =
        (sepConjFor (codeAtFor M.world codeAddr codeBytes)
          (sepConjFor (regsOwnFor M.world rb0) (osOwnFor M.world os0))).raw := by
    unfold sepConjFor codeAtFor regsOwnFor osOwnFor ownCpuFragFor ownOsFor
    rw [← ownFragFor_op, ← ownFragFor_op]
    congr 1
    exact MachineFragFor.ext_cpu_os
      (by change cpuFragCodeAt codeAddr codeBytes • cpuFragRegs rb0 =
            cpuFragCodeAt codeAddr codeBytes • (cpuFragRegs rb0 • ({} : CpuFrag))
          rw [show ({} : CpuFrag) = Iris.UCMRA.unit from rfl,
              Iris.CMRA.comm (x := cpuFragRegs rb0), Iris.UCMRA.unit_left_id])
      (by change (DiscreteUCMRA.Wrap.mk os0 : DiscreteUCMRA.Wrap M.world.OsUR) =
            Iris.UCMRA.unit • (Iris.UCMRA.unit • DiscreteUCMRA.Wrap.mk os0)
          rw [Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id])
  exact SafeForeverRaw.adequate_reachable hrun hpc hpref hinv hcpu hos
    (by rw [hf0_eq]; exact hpre) hsafe hreach

/-- Sealed Linux OS resource algebra (opaque to callers; zero `Iris` types exposed). -/
noncomputable def linuxOsURSealed : DiscreteUCMRA := linuxOsUR

/-- Sealed Linux `CpuView` projection. -/
def linuxCpuOfSealed (s : State) : CpuView LinuxVmMeta := linuxCpuView s

/-- Sealed Linux machine-state invariant (`UserVaMapped s.mem ∧ SigStateInv s`). -/
def linuxStateInvSealed (s : State) : Prop := linuxWorld.stateInv s

/-- Sealed Linux OS resource relation. -/
def linuxOsRelSealed (s : State) (o : linuxOsURSealed.Carrier) : Prop := linuxWorld.osRel s o

theorem linuxOsRelSealed_mono (s : State) (x y : linuxOsURSealed.Carrier)
    (h : linuxOsRelSealed s (linuxOsURSealed.op x y)) : linuxOsRelSealed s x :=
  linuxWorld.osRel_mono s x y h

theorem linuxOsRelSealed_valid (s : State) (x : linuxOsURSealed.Carrier)
    (h : linuxOsRelSealed s x) : linuxOsURSealed.Valid x :=
  linuxWorld.osRel_valid s x h

theorem linuxOsRelSealed_unit (s : State) : linuxOsRelSealed s linuxOsURSealed.unit :=
  linuxWorld.osRel_unit s

theorem linuxStateInvSealed_inhabited : ∃ s, linuxStateInvSealed s :=
  linuxWorld.stateInv_inhabited

/-- Sealed Linux user-space `WorldModel` exposing `State := Arm64.State` and `VmExt := LinuxVmMeta`
    with zero `Iris` in the public import cone. -/
@[expose] noncomputable def linuxWorldModel : WorldModel where
  State := State
  VmExt := LinuxVmMeta
  vmMeta := inferInstance
  OsUR := linuxOsURSealed
  cpuOf := linuxCpuOfSealed
  stateInv := linuxStateInvSealed
  osRel := linuxOsRelSealed
  osRel_mono := linuxOsRelSealed_mono
  osRel_valid := linuxOsRelSealed_valid
  osRel_unit := linuxOsRelSealed_unit
  stateInv_inhabited := linuxStateInvSealed_inhabited

set_option warn.classDefReducibility false in
/-- Sealed Linux `MachineSemantics` instance over `linuxWorldModel` (`Event := Empty`,
    `Outcome := ProcessOutcome`). -/
noncomputable def linuxMachineSemSealed : MachineSemantics linuxWorldModel Empty ProcessOutcome :=
  linuxMachineSem

/-- Sealed Linux user-space `MachineModel` exposing `world.State = State`, `Event = Empty`, and
    `Outcome = ProcessOutcome` with zero `Iris` types in the public import cone. -/
@[expose] noncomputable def linuxMachineModel : MachineModel where
  world := linuxWorldModel
  Event := Empty
  Outcome := ProcessOutcome
  sem := linuxMachineSemSealed

/-- Bridge from `linuxMachineModel` finite safety to trusted Linux `ProcessRunsTo`. -/
theorem linuxMachineModel_safeRunUntil_to_processRunsTo
    {onExit : ProcessOutcome → Prop} {s0 : State}
    (h : SafeRunUntil linuxMachineModel (fun _ => True) onExit (fun _ _ => False) [] s0) :
    ProcessRunsTo Program.pureMem s0 onExit :=
  linuxMachine_safeRunUntil_to_processRunsTo h

/-- Bridge from `linuxMachineModel` reactive safety to trusted Linux `ProcessPartialRunsTo`. -/
theorem linuxMachineModel_safeForever_to_processPartialRunsTo
    {onExit : ProcessOutcome → Prop} {s0 : State}
    (h : SafeForeverState linuxMachineModel (fun _ => True) onExit [] s0) :
    ProcessPartialRunsTo Program.pureMem s0 onExit :=
  linuxMachine_safeForever_to_processPartialRunsTo h

end Carbon
