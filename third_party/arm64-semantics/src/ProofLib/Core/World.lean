/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Process
public import ProofLib.BV.Regs
public import ProofLib.Core.SyscallDefs
public import ProofLib.Core.MachineSemantics
public import Iris.Algebra.OFE
public import Iris.Algebra.CMRA
public import Iris.Algebra.Functions
public import Iris.Algebra.Frac
public import Iris.Algebra.DFrac
public import Iris.Algebra.Excl
public import Iris.Algebra.Agree
public import Iris.Algebra.Csum
public import Iris.Algebra.GenMap
public import Iris.Algebra.View
public import Iris.Algebra.UPred
public import Iris.Instances.UPred.Instance

/-!
# Internal Resource Algebra & Machine View Relation (`ProofLib.Core.World`)

- **Layer / Role**: Internal engine algebra (`ProofLib:Proof`, imported privately via
  `ProofLib.Core.Model` into `ProofLib.Logic.Core`).
- **Purpose**: Constructs the step-indexed separation-logic camera `WorldUR := MachineUR × GhostUR`
  backing `SepProp`:
  1. `GhostUR`: dynamic finite-map ghost heap indexed by `GhostSchemaRaw` and `Nat` ghost names,
     supporting fresh ghost allocation via `Iris.GenMap.exists_fresh`.
  2. `MachineFrag`: flat discrete unital camera of architectural registers (`MachineRegs`),
     `TPIDR_EL0`, byte-granular data memory (`uninit` vs fractional/persistent initialized bytes),
     read-execute code memory, unmapped virtual-address credits, program break, physical-memory
     budget, file descriptors and free-slot pigeonhole credits, standard streams (`stdin`,
     `stdout`, `stderr`), and working-directory filesystem entries.
  3. `MachineViewRel` & `MachineUR := Iris.View MachineViewRel`: authoritative-fragment view
     tying `StateInterp s` (`●V ⟨s⟩`) to user-level machine assertions (`◯V frag`).
-/

@[expose] public section

namespace Carbon

open Arm64 Arm64.Process

/-! ## Discrete Value Wrapper & Additive `Nat` Camera -/

/-- Wrapper equipping any Lean type `α` with the discrete `COFE` (`x ≡{n}≡ y ↔ x = y`), avoiding
    orphan or diamond `OFE` instances on standard product/option/function types. -/
@[ext]
structure DiscreteVal (α : Type) where
  val : α
  deriving DecidableEq, Repr, Inhabited, BEq

instance instCOFEDiscreteVal (α : Type) : Iris.COFE (DiscreteVal α) :=
  Iris.COFE.ofDiscrete (DiscreteVal α)

instance instOFEDiscreteVal (α : Type) : Iris.OFE.Discrete (DiscreteVal α) :=
  ⟨fun h => h⟩

instance instDiscreteEDiscreteVal {α : Type} (x : DiscreteVal α) : Iris.OFE.DiscreteE x :=
  ⟨fun h => h⟩

/-- If `x • y = toAgree v` in `Iris.Agree`, then `x = toAgree v` (and `y = toAgree v`). -/
theorem agree_eq_of_op_eq_toAgree {α : Type} [Iris.OFE α] {x y : Iris.Agree α} {v : α}
    (h : x • y = Iris.toAgree v) : x = Iris.toAgree v := by
  have hv : ✓ (x • y) := by
    rw [h]
    exact Iris.Agree.toAgree_valid
  have hxy : x = y := Iris.Agree.op_inv hv
  calc
    x = x • x := Iris.Agree.idemp.symm
    _ = x • y := by rw [← hxy]
    _ = Iris.toAgree v := h

/-- Invalid element of `Iris.Agree (DiscreteVal (BitVec 8))` that remains `CoreId`, used to make
    over-2^64-length `codeAt` and `.discarded` `ptsTo` slices invalid while unconditionally
    preserving `CoreId`. -/
def badAgreeByte : Iris.Agree (DiscreteVal (BitVec 8)) :=
  Iris.toAgree (DiscreteVal.mk 0#8) • Iris.toAgree (DiscreteVal.mk 1#8)

theorem badAgreeByte_not_validN : ¬ ✓{0} badAgreeByte := by
  intro hv
  have heq :
      Iris.OFE.Dist 0
        (Iris.toAgree (DiscreteVal.mk 0#8) : Iris.Agree (DiscreteVal (BitVec 8)))
        (Iris.toAgree (DiscreteVal.mk 1#8)) :=
    Iris.Agree.op_invN hv
  have hval : (⟨0#8⟩ : DiscreteVal (BitVec 8)) = ⟨1#8⟩ := Iris.toAgree.inj heq
  cases hval

theorem badAgreeByte_not_valid : ¬ ✓ badAgreeByte := by
  intro hv
  exact badAgreeByte_not_validN hv.validN

/-- Unital additive `Nat` camera (`op a b = a + b`, `unit = 0`, `core _ = 0`, always valid), used
    for physical-memory byte credits (`physBudget`) and free file-descriptor credits (`fdCredit`)
    whose upper bounds are enforced against `Arm64.State` by `MachineViewRel`. -/
@[ext]
structure NatAdd where
  val : Nat := 0
  deriving DecidableEq, Repr, Inhabited, BEq

namespace NatAdd

instance : Iris.COFE NatAdd := Iris.COFE.ofDiscrete NatAdd
instance : Iris.OFE.Discrete NatAdd := ⟨fun h => h⟩
instance (x : NatAdd) : Iris.OFE.DiscreteE x := ⟨fun h => h⟩

instance : Iris.CMRA NatAdd where
  pcore _ := some ⟨0⟩
  op a b := ⟨a.val + b.val⟩
  Valid _ := True
  ValidN _ _ := True
  op_ne.ne _ _ _ h := h ▸ rfl
  pcore_ne {_ _ _ _} _ h := ⟨⟨0⟩, rfl, Option.some.inj h ▸ rfl⟩
  validN_ne _ h := h
  valid_iff_validN := ⟨fun h _ => h, fun h => h 0⟩
  validN_succ h := h
  validN_op_left h := h
  assoc := by intro x y z; ext; exact Nat.add_assoc x.val y.val z.val |>.symm
  comm := by intro x y; ext; exact Nat.add_comm x.val y.val
  pcore_op_left {_ cx} h := by
    have hcx : cx = ⟨0⟩ := (Option.some.inj h).symm
    subst hcx; ext; exact Nat.zero_add _
  pcore_idem {_ cx} h := by
    have hcx : cx = ⟨0⟩ := (Option.some.inj h).symm
    subst hcx; rfl
  pcore_op_mono {_ cx} h _ := by
    have hcx : cx = ⟨0⟩ := (Option.some.inj h).symm
    subst hcx
    exact ⟨⟨0⟩, congrArg some (NatAdd.ext (Nat.zero_add _).symm)⟩
  extend _ h := ⟨_, _, h, rfl, rfl⟩

instance : Iris.CMRA.Discrete NatAdd where
  discrete_valid h := h

instance : Iris.UCMRA NatAdd where
  unit := ⟨0⟩
  unit_valid := trivial
  unit_left_id := by intro x; exact NatAdd.ext (Nat.zero_add x.val)
  pcore_unit := rfl

@[simp] theorem op_mk (a b : Nat) :
    Iris.CMRA.op (⟨a⟩ : NatAdd) (⟨b⟩ : NatAdd) = ⟨a + b⟩ := rfl
@[simp] theorem unit_eq : (Iris.UCMRA.unit : NatAdd) = ⟨0⟩ := rfl

instance : Iris.CMRA.CoreId (⟨0⟩ : NatAdd) where
  core_id := rfl

end NatAdd

/-- Per-granularity virtual-address slot count and redeemable VMA token multiset. -/
@[ext]
structure VaPool where
  val    : Nat := 0
  tokens : BitVec 64 → Nat → Nat := fun _ _ => 0
  deriving Inhabited

namespace VaPool

def add (a b : VaPool) : VaPool :=
  ⟨a.val + b.val, fun addr sz => a.tokens addr sz + b.tokens addr sz⟩

def Empty (p : VaPool) : Prop :=
  p.val = 0 ∧ ∀ addr sz, p.tokens addr sz = 0

theorem empty_unit : Empty {} := ⟨rfl, fun _ _ => rfl⟩

theorem empty_of_add {a b : VaPool} (h : Empty (add a b)) : Empty a ∧ Empty b := by
  rcases h with ⟨hv, ht⟩
  dsimp only [add] at hv ht
  refine ⟨⟨by omega, fun addr sz => ?_⟩, ⟨by omega, fun addr sz => ?_⟩⟩
  · have := ht addr sz; omega
  · have := ht addr sz; omega

end VaPool

/-- Unital camera combining per-`VaGranularity` virtual-address slot pools with an optional
    exclusive unmapped break window `brkWin`, mutually excluded when active and enforced against
    `Arm64.Memory` by `VaSlotsRel`. -/
@[ext]
structure VaAccount where
  gib64  : VaPool := {}
  gib2   : VaPool := {}
  gib1   : VaPool := {}
  mib512 : VaPool := {}
  mib256 : VaPool := {}
  mib64  : VaPool := {}
  brkWin : Option (Iris.Excl (DiscreteVal (Nat × Nat))) := none
  deriving Inhabited

namespace VaAccount

def pool (va : VaAccount) : VaGranularity → VaPool
  | .gib64  => va.gib64
  | .gib2   => va.gib2
  | .gib1   => va.gib1
  | .mib512 => va.mib512
  | .mib256 => va.mib256
  | .mib64  => va.mib64

def ofPool : VaGranularity → VaPool → VaAccount
  | .gib64,  p => { gib64 := p }
  | .gib2,   p => { gib2 := p }
  | .gib1,   p => { gib1 := p }
  | .mib512, p => { mib512 := p }
  | .mib256, p => { mib256 := p }
  | .mib64,  p => { mib64 := p }

@[simp] theorem pool_unit (g : VaGranularity) : ({} : VaAccount).pool g = {} := by
  cases g <;> rfl

@[simp] theorem pool_ofPool_self (g : VaGranularity) (p : VaPool) :
    (ofPool g p).pool g = p := by
  cases g <;> rfl

theorem pool_ofPool_ne {g g' : VaGranularity} (p : VaPool) (hne : g' ≠ g) :
    (ofPool g p).pool g' = {} := by
  cases g <;> cases g' <;> first | exact absurd rfl hne | rfl

@[simp] theorem brkWin_ofPool (g : VaGranularity) (p : VaPool) :
    (ofPool g p).brkWin = none := by
  cases g <;> rfl

instance : Iris.COFE VaAccount := Iris.COFE.ofDiscrete VaAccount
instance : Iris.OFE.Discrete VaAccount := ⟨fun h => h⟩
instance (x : VaAccount) : Iris.OFE.DiscreteE x := ⟨fun h => h⟩

instance : Iris.CMRA VaAccount where
  pcore _ := some {}
  op a b := ⟨VaPool.add a.gib64 b.gib64, VaPool.add a.gib2 b.gib2,
    VaPool.add a.gib1 b.gib1, VaPool.add a.mib512 b.mib512, VaPool.add a.mib256 b.mib256,
    VaPool.add a.mib64 b.mib64, a.brkWin • b.brkWin⟩
  Valid x := ✓ x.brkWin
  ValidN _ x := ✓ x.brkWin
  op_ne.ne _ _ _ h := h ▸ rfl
  pcore_ne {_ _ _ _} _ h := ⟨{}, rfl, Option.some.inj h ▸ rfl⟩
  validN_ne hEq hv := hEq ▸ hv
  valid_iff_validN := ⟨fun h _ => h, fun h => h 0⟩
  validN_succ h := h
  validN_op_left h := Iris.CMRA.valid_op_left h
  assoc := by
    intro x y z
    apply VaAccount.ext
    · exact VaPool.ext (Nat.add_assoc x.gib64.val y.gib64.val z.gib64.val).symm
        (funext fun _ => funext fun _ => (Nat.add_assoc _ _ _).symm)
    · exact VaPool.ext (Nat.add_assoc x.gib2.val y.gib2.val z.gib2.val).symm
        (funext fun _ => funext fun _ => (Nat.add_assoc _ _ _).symm)
    · exact VaPool.ext (Nat.add_assoc x.gib1.val y.gib1.val z.gib1.val).symm
        (funext fun _ => funext fun _ => (Nat.add_assoc _ _ _).symm)
    · exact VaPool.ext (Nat.add_assoc x.mib512.val y.mib512.val z.mib512.val).symm
        (funext fun _ => funext fun _ => (Nat.add_assoc _ _ _).symm)
    · exact VaPool.ext (Nat.add_assoc x.mib256.val y.mib256.val z.mib256.val).symm
        (funext fun _ => funext fun _ => (Nat.add_assoc _ _ _).symm)
    · exact VaPool.ext (Nat.add_assoc x.mib64.val y.mib64.val z.mib64.val).symm
        (funext fun _ => funext fun _ => (Nat.add_assoc _ _ _).symm)
    · exact Iris.CMRA.assoc (x := x.brkWin) (y := y.brkWin) (z := z.brkWin)
  comm := by
    intro x y
    apply VaAccount.ext
    · exact VaPool.ext (Nat.add_comm x.gib64.val y.gib64.val)
        (funext fun _ => funext fun _ => Nat.add_comm _ _)
    · exact VaPool.ext (Nat.add_comm x.gib2.val y.gib2.val)
        (funext fun _ => funext fun _ => Nat.add_comm _ _)
    · exact VaPool.ext (Nat.add_comm x.gib1.val y.gib1.val)
        (funext fun _ => funext fun _ => Nat.add_comm _ _)
    · exact VaPool.ext (Nat.add_comm x.mib512.val y.mib512.val)
        (funext fun _ => funext fun _ => Nat.add_comm _ _)
    · exact VaPool.ext (Nat.add_comm x.mib256.val y.mib256.val)
        (funext fun _ => funext fun _ => Nat.add_comm _ _)
    · exact VaPool.ext (Nat.add_comm x.mib64.val y.mib64.val)
        (funext fun _ => funext fun _ => Nat.add_comm _ _)
    · exact Iris.CMRA.comm (x := x.brkWin) (y := y.brkWin)
  pcore_op_left {x cx} h := by
    have hcx : cx = {} := (Option.some.inj h).symm
    subst hcx
    apply VaAccount.ext
    · exact VaPool.ext (Nat.zero_add x.gib64.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.gib2.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.gib1.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.mib512.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.mib256.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.mib64.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact Iris.UCMRA.unit_left_id (x := x.brkWin)
  pcore_idem {_ cx} h := by
    have hcx : cx = {} := (Option.some.inj h).symm
    subst hcx; rfl
  pcore_op_mono {_ cx} h _ := by
    have hcx : cx = {} := (Option.some.inj h).symm
    subst hcx
    refine ⟨{}, congrArg some ?_⟩
    apply VaAccount.ext
    · exact VaPool.ext (Nat.zero_add _).symm (funext fun _ => funext fun _ => (Nat.zero_add _).symm)
    · exact VaPool.ext (Nat.zero_add _).symm (funext fun _ => funext fun _ => (Nat.zero_add _).symm)
    · exact VaPool.ext (Nat.zero_add _).symm (funext fun _ => funext fun _ => (Nat.zero_add _).symm)
    · exact VaPool.ext (Nat.zero_add _).symm (funext fun _ => funext fun _ => (Nat.zero_add _).symm)
    · exact VaPool.ext (Nat.zero_add _).symm (funext fun _ => funext fun _ => (Nat.zero_add _).symm)
    · exact VaPool.ext (Nat.zero_add _).symm (funext fun _ => funext fun _ => (Nat.zero_add _).symm)
    · rfl
  extend _ h := ⟨_, _, h, rfl, rfl⟩

instance : Iris.CMRA.Discrete VaAccount where
  discrete_valid h := h

instance : Iris.UCMRA VaAccount where
  unit := {}
  unit_valid := trivial
  unit_left_id := by
    intro x
    apply VaAccount.ext
    · exact VaPool.ext (Nat.zero_add x.gib64.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.gib2.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.gib1.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.mib512.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.mib256.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact VaPool.ext (Nat.zero_add x.mib64.val) (funext fun _ => funext fun _ => Nat.zero_add _)
    · exact Iris.UCMRA.unit_left_id (x := x.brkWin)
  pcore_unit := rfl

@[simp] theorem unit_eq : (Iris.UCMRA.unit : VaAccount) = {} := rfl

@[simp] theorem pool_op (a b : VaAccount) (g : VaGranularity) :
    (a • b).pool g = VaPool.add (a.pool g) (b.pool g) := by
  cases g <;> rfl

instance : Iris.CMRA.CoreId ({} : VaAccount) where
  core_id := rfl

end VaAccount

theorem vaAccount_zero_op (x : VaAccount) : ({} : VaAccount) • x = x :=
  Iris.UCMRA.unit_left_id

theorem vaAccount_op_zero (x : VaAccount) : x • ({} : VaAccount) = x :=
  Iris.CMRA.comm.trans Iris.UCMRA.unit_left_id

/-- Unital idempotent min-bound camera (`op none y = y`, `op x none = x`,
    `op (some a) (some b) = some (Nat.min a b)`, `unit = none`, `core x = x`, always valid), used
    for persistent store-exclusive failure bounds (`exclBound` / `exclFuel`). -/
@[ext]
structure ExclBound where
  bound : Option Nat := none
  deriving DecidableEq, Repr, Inhabited, BEq

namespace ExclBound

instance : Iris.COFE ExclBound := Iris.COFE.ofDiscrete ExclBound
instance : Iris.OFE.Discrete ExclBound := ⟨fun h => h⟩
instance (x : ExclBound) : Iris.OFE.DiscreteE x := ⟨fun h => h⟩

def opOpt : Option Nat → Option Nat → Option Nat
  | none, y => y
  | x, none => x
  | some a, some b => some (Nat.min a b)

instance : Iris.CMRA ExclBound where
  pcore x := some x
  op a b := ⟨opOpt a.bound b.bound⟩
  Valid _ := True
  ValidN _ _ := True
  op_ne.ne _ _ _ h := h ▸ rfl
  pcore_ne {_ _ y _} hEq h := ⟨y, rfl, (Option.some.inj h).symm.trans hEq⟩
  validN_ne _ h := h
  valid_iff_validN := ⟨fun h _ => h, fun h => h 0⟩
  validN_succ h := h
  validN_op_left h := h
  assoc := by
    intro x y z; ext
    rcases x with ⟨_ | a⟩ <;> rcases y with ⟨_ | b⟩ <;> rcases z with ⟨_ | c⟩ <;>
      simp [opOpt, Nat.min_assoc]
  comm := by
    intro x y; ext
    rcases x with ⟨_ | a⟩ <;> rcases y with ⟨_ | b⟩ <;>
      simp [opOpt, Nat.min_comm]
  pcore_op_left {x _} h := by
    cases h; ext
    rcases x with ⟨_ | a⟩ <;> simp [opOpt]
  pcore_idem {_ _} h := by
    cases h; rfl
  pcore_op_mono {_ _} h y := by
    cases h
    exact ⟨y, rfl⟩
  extend _ h := ⟨_, _, h, rfl, rfl⟩

instance : Iris.CMRA.IsTotal ExclBound where
  total x := ⟨x, rfl⟩

instance : Iris.CMRA.Discrete ExclBound where
  discrete_valid h := h

instance : Iris.UCMRA ExclBound where
  unit := ⟨none⟩
  unit_valid := trivial
  unit_left_id := by intro x; rcases x with ⟨_ | a⟩ <;> rfl
  pcore_unit := rfl

@[simp] theorem unit_eq : (Iris.UCMRA.unit : ExclBound) = ⟨none⟩ := rfl

@[simp] theorem core_eq (x : ExclBound) : Iris.CMRA.core x = x := rfl

instance (x : ExclBound) : Iris.CMRA.CoreId x where
  core_id := rfl

end ExclBound

/-! ## Authoritative `Nat → Option (List (BitVec 8))` Ghost Map View -/

instance instCMRADiscreteGenMap {β : Type} [Iris.CMRA β] [Iris.CMRA.Discrete β] :
    Iris.CMRA.Discrete (Iris.GenMap β) where
  discrete_0 {_ _} h := Iris.GenMap.ext (Iris.OFE.Discrete.discrete_0 h)
  discrete_valid h k := Iris.CMRA.Discrete.discrete_valid (h k)

abbrev NatMapAuthCarrier := DiscreteVal (Nat → Option (List (BitVec 8)))
abbrev NatMapFragElem := Iris.DFrac × Iris.Agree (DiscreteVal (List (BitVec 8)))
abbrev NatMapFragUR := Iris.GenMap NatMapFragElem

/-- View relation for authoritative `Nat ↦ List (BitVec 8)` ghost maps with discardable
    per-key fragments. -/
def NatMapViewRel : ViewRel NatMapAuthCarrier NatMapFragUR :=
  fun _ a f =>
    ∀ k x, f.car k = some x →
      ✓ x.1 ∧ ∃ v, x.2 = Iris.toAgree ⟨v⟩ ∧ a.val k = some v

instance instIsViewRelNatMap : IsViewRel NatMapViewRel where
  mono {n1 a1 b1 n2 a2 b2} hrel ha hb _ k x hx := by
    have ha_eq : a1 = a2 := ha
    subst ha_eq
    rcases hb with ⟨bf, hbf⟩
    have hcar : b1.car k = (b2 • bf).car k := by
      have hd := hbf k
      exact Iris.OFE.Discrete.discrete_0 (hd.le (Nat.zero_le n2))
    have hlookup : (b2.car k) • (bf.car k) = b1.car k := hcar.symm
    cases hbfk : bf.car k with
    | none =>
      rw [hx, hbfk] at hlookup
      exact hrel k x hlookup.symm
    | some z =>
      rw [hx, hbfk] at hlookup
      change some (x • z) = b1.car k at hlookup
      obtain ⟨hdq, v, hag, hmap⟩ := hrel k (x • z) hlookup.symm
      refine ⟨Iris.CMRA.valid_op_left hdq, v, ?_, hmap⟩
      exact agree_eq_of_op_eq_toAgree hag
  rel_validN n _ b hrel k := by
    cases hbk : b.car k with
    | none => trivial
    | some x =>
      obtain ⟨hdq, v, hag, _⟩ := hrel k x hbk
      refine ⟨hdq.validN, ?_⟩
      rw [hag]
      exact Iris.Agree.toAgree_validN
  rel_unit _ := ⟨⟨fun _ => none⟩, fun _ _ h => nomatch h⟩

instance instIsViewRelDiscreteNatMap : IsViewRelDiscrete NatMapViewRel where
  discrete _ _ _ h := h

/-! ## Dynamic Ghost Heap (`GhostSchemaRaw`, `GhostUR`) -/

/-- Internal ghost-camera schema selector. -/
inductive GhostSchemaRaw where
  | exclNat
  | exclBytes
  | agreeBytes
  | dfracNat
  | dfracBytes
  | authNatMap
  deriving DecidableEq, Repr, Inhabited

/-- Per-slot camera for each `GhostSchemaRaw`. -/
abbrev GhostSlotCMRA : GhostSchemaRaw → Type
  | .exclNat    => Iris.Excl (DiscreteVal Nat)
  | .exclBytes  => Iris.Excl (DiscreteVal (List (BitVec 8)))
  | .agreeBytes => Iris.Agree (DiscreteVal (List (BitVec 8)))
  | .dfracNat   => Iris.DFrac × Iris.Agree (DiscreteVal Nat)
  | .dfracBytes => Iris.DFrac × Iris.Agree (DiscreteVal (List (BitVec 8)))
  | .authNatMap => View NatMapViewRel

instance instCMRAGhostSlot (s : GhostSchemaRaw) : Iris.CMRA (GhostSlotCMRA s) := by
  cases s <;> infer_instance

instance instCMRADiscreteGhostSlot (s : GhostSchemaRaw) : Iris.CMRA.Discrete (GhostSlotCMRA s) := by
  cases s <;> infer_instance

/-- Dynamic ghost heap mapping each schema `s` and ghost name `γ : Nat` to an optional slot. -/
abbrev GhostUR : Type := (s : GhostSchemaRaw) → Iris.GenMap (GhostSlotCMRA s)

/-- Build a single-slot `GhostUR` element at `(s, γ)`. -/
def ghostSingleton (s : GhostSchemaRaw) (γ : Nat) (x : GhostSlotCMRA s) : GhostUR :=
  Iris.discreteFunSingleton s (Iris.GenMap.singleton γ x)

/-! ## Flat Machine Fragment Camera (`MachineFrag`) -/

/-- Exclusive non-readable byte classification in `DataCellUR`:
    - `.uninit`: uninitialized writable byte (`Perm.rw`, `!isLazyFree`, arbitrary contents),
    - `.protNone`: mapped `PROT_NONE` guard/reservation byte (`Perm.protNone`, `!isLazyFree`),
    - `.lazyFree`: writable `MADV_FREE` byte (`Perm.rw`, `isLazyFree` unconstrained; reading fails
      closed until overwritten by a store, `MADV_DONTNEED`, or `MAP_FIXED` `mmap`). -/
inductive DataExclTag where
  | uninit
  | protNone
  | lazyFree
  deriving DecidableEq, Repr, Inhabited

/-- Per-byte data memory cell:
    - `.inl (.excl ⟨.uninit⟩)`: uninitialized writable byte (`s.mem.perm a = some .rw`,
      `!s.mem.isLazyFree a`, arbitrary byte),
    - `.inl (.excl ⟨.protNone⟩)`: mapped `PROT_NONE` guard byte (`s.mem.perm a = some .protNone`,
      `!s.mem.isLazyFree a`),
    - `.inl (.excl ⟨.lazyFree⟩)`: writable `MADV_FREE` byte (`s.mem.perm a = some .rw`,
      `s.mem.isLazyFree a` unconstrained),
    - `.inr (dq, toAgree ⟨b⟩)`: initialized byte `b` with `!s.mem.isLazyFree a`, writable `.rw`
      when `dq` owns a positive fraction and readable (`(s.mem.perm a).r = true`) when discarded. -/
abbrev DataCellUR : Type :=
  Iris.Csum (Iris.Excl (DiscreteVal DataExclTag)) (Iris.DFrac × Iris.Agree (DiscreteVal (BitVec 8)))

/-- Per-byte executable code cell (`s.mem.perm a = some .rx`, `!s.mem.isLazyFree a`, `read8 = b`). -/
abbrev CodeCellUR : Type :=
  Iris.Agree (DiscreteVal (BitVec 8))

/-- Base virtual address `g.slotBytes * (j + 1)` (inside `[MMAP_MIN_ADDR, USER_VA_LIMIT)`)
    of virtual-address slot `j < g.numSlots` at granularity `g`. -/
def vaSlotBaseAt (g : VaGranularity) (j : Nat) : Nat := g.slotBytes * (j + 1)

/-- Base virtual address `(2 ^ 36) * (j + 1)` (`64 GiB` aligned, inside `[MMAP_MIN_ADDR, USER_VA_LIMIT)`)
    of 64 GiB virtual-address slot `j < 4094`. -/
abbrev vaSlotBase (j : Nat) : Nat := vaSlotBaseAt .gib64 j

/-- Virtual-address slot `j < g.numSlots` is completely unmapped in `m` across all `g.slotBytes`
    bytes `[vaSlotBaseAt g j, vaSlotBaseAt g j + g.slotBytes)`. -/
def VaSlotUnmappedAt (g : VaGranularity) (m : Memory) (j : Nat) : Prop :=
  j < g.numSlots ∧ ∀ off < g.slotBytes, m.perm (BitVec.ofNat 64 (vaSlotBaseAt g j + off)) = none

/-- Virtual-address slot `j < 4094` is completely unmapped in `m` across all `2 ^ 36` (`64 GiB`) bytes
    `[vaSlotBase j, vaSlotBase j + 2 ^ 36)`. -/
abbrev VaSlotUnmapped (m : Memory) (j : Nat) : Prop := VaSlotUnmappedAt .gib64 m j

/-- Virtual-address slot `j < g.numSlots` is unmapped in `m` everywhere outside the tracked VMA
    token ranges `entries`. -/
def VaSlotUnmappedOutsideAt (g : VaGranularity) (m : Memory)
    (entries : List (BitVec 64 × Nat)) (j : Nat) : Prop :=
  j < g.numSlots ∧
  ∀ off < g.slotBytes,
    (∀ e ∈ entries, vaSlotBaseAt g j + off < e.1.toNat ∨ e.1.toNat + e.2 ≤ vaSlotBaseAt g j + off) →
    m.perm (BitVec.ofNat 64 (vaSlotBaseAt g j + off)) = none

/-- Virtual-address slot `j < 4094` is unmapped in `m` everywhere outside the tracked VMA token
    ranges `entries`. -/
abbrev VaSlotUnmappedOutside (m : Memory) (entries : List (BitVec 64 × Nat)) (j : Nat) : Prop :=
  VaSlotUnmappedOutsideAt .gib64 m entries j

/-- Per-obstacle VA-slot weight in the interval-gap model (`2` for standard `≤ g.maxVmaBytes`
    mappings, `4` for `.gib2` triple `≤ 3 * g.slotBytes` mappings). -/
def vaObsSlotCost (g : VaGranularity) (sz : Nat) : Nat :=
  if sz ≤ g.maxVmaBytes then 2 else 4

/-- Single-granularity joint invariant tying `p.val` free-slot credits and `p.tokens` redeemable
    VMA tokens to `m` at granularity `g` via interval-gap accounting in `[2 ^ 38, 2 ^ 48)`. -/
def VaPoolRelAt (g : VaGranularity) (m : Memory) (p : VaPool) : Prop :=
  VaPool.Empty p ∨
  ∃ (entries : List (BitVec 64 × Nat)) (obstacles : List (Nat × Nat)) (stackLo stackSize : Nat),
    stackSize ≤ 2 * g.slotBytes ∧
    (∀ addr sz, entries.count (addr, sz) = p.tokens addr sz) ∧
    (∀ e ∈ entries, e.2 ≤ g.maxVmaBytes ∧ e.1.toNat + e.2 ≤ 2 ^ 64) ∧
    (∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat → a.toNat < 2 ^ 48 →
      (a.toNat < stackLo ∨ stackLo + stackSize ≤ a.toNat) →
      (∀ e ∈ entries, a.toNat < e.1.toNat ∨ e.1.toNat + e.2 ≤ a.toNat) →
      (∀ e ∈ obstacles, a.toNat < e.1 ∨ e.1 + e.2 ≤ a.toNat) →
      m.perm a = none) ∧
    (∀ e ∈ obstacles, e.2 ≤ g.maxVmaBytes ∨ (g = .gib2 ∧ e.2 ≤ 3 * g.slotBytes)) ∧
    p.val + 2 * entries.length + (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply

/-- Joint invariant tying `va` to `m`: either `brkWin` is inactive (`none`) and at most one
    granularity pool is populated, or `brkWin` exclusively owns an unmapped interval
    `[lo, hi) ⊆ [0, USER_VA_LIMIT)` while every granularity pool is empty. -/
def VaSlotsRel (m : Memory) (va : VaAccount) : Prop :=
  match va.brkWin with
  | none =>
    ∃ g : VaGranularity,
      (∀ g' : VaGranularity, g' ≠ g → VaPool.Empty (va.pool g')) ∧
      VaPoolRelAt g m (va.pool g)
  | some (.excl ⟨(lo, hi)⟩) =>
    (∀ g : VaGranularity, VaPool.Empty (va.pool g)) ∧
    lo ≤ hi ∧
    hi ≤ USER_VA_LIMIT ∧
    ∀ a : BitVec 64, lo ≤ a.toNat → a.toNat < hi → m.perm a = none
  | some .invalid => False

theorem vaPoolRelAt_of_window {g : VaGranularity} {m : Memory} {stackLo stackSize : Nat}
    (hsize : stackSize ≤ 2 * g.slotBytes)
    (hunmap : ∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat →
      (a.toNat < stackLo ∨ stackLo + stackSize ≤ a.toNat) → m.perm a = none) :
    VaPoolRelAt g m { val := g.initSupply } := by
  refine Or.inr ⟨[], [], stackLo, stackSize, hsize, fun _ _ => rfl, (fun _ hm => nomatch hm),
    fun a hlo _ hs _ _ => hunmap a hlo hs, (fun _ hm => nomatch hm), by simp⟩

theorem vaSlotsRel_of_window (g : VaGranularity) {m : Memory} {stackLo stackSize : Nat}
    (hsize : stackSize ≤ 2 * g.slotBytes)
    (hunmap : ∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat →
      (a.toNat < stackLo ∨ stackLo + stackSize ≤ a.toNat) → m.perm a = none) :
    VaSlotsRel m (VaAccount.ofPool g { val := g.initSupply }) := by
  unfold VaSlotsRel
  rw [VaAccount.brkWin_ofPool]
  refine ⟨g, fun g' hne => ?_, ?_⟩
  · rw [VaAccount.pool_ofPool_ne _ hne]; exact VaPool.empty_unit
  · rw [VaAccount.pool_ofPool_self]; exact vaPoolRelAt_of_window hsize hunmap

theorem vaPoolRelAt_to_gap {g : VaGranularity} {m : Memory} {k : Nat}
    (hk : 0 < k) (hr : VaPoolRelAt g m { val := k }) :
    ∃ (obstacles : List (Nat × Nat)) (stackLo stackSize : Nat),
      stackSize ≤ 2 * g.slotBytes ∧
      (∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat → a.toNat < 2 ^ 48 →
        (a.toNat < stackLo ∨ stackLo + stackSize ≤ a.toNat) →
        (∀ e ∈ obstacles, a.toNat < e.1 ∨ e.1 + e.2 ≤ a.toNat) →
        m.perm a = none) ∧
      (∀ e ∈ obstacles, e.2 ≤ g.maxVmaBytes ∨ (g = .gib2 ∧ e.2 ≤ 3 * g.slotBytes)) ∧
      k + (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply := by
  rcases hr with hemp | ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, _, hunmap, hobs, hbud⟩
  · have h0 := hemp.1; dsimp only at h0; omega
  · have hent_nil : entries = [] := by
      cases entries with
      | nil => rfl
      | cons e es =>
        have hc := hcnt e.1 e.2
        have hself : (e :: es).count (e.1, e.2) = es.count (e.1, e.2) + 1 := by
          rcases e with ⟨_, _⟩; exact List.count_cons_self
        dsimp only at hc; omega
    subst hent_nil
    exact ⟨obstacles, stackLo, stackSize, hst,
      fun a hlo hhi hs ho => hunmap a hlo hhi hs (fun _ h => nomatch h) ho,
      hobs, by simpa using hbud⟩

theorem vaSlotsRel_to_gap (g : VaGranularity) {m : Memory} {k : Nat}
    (hk : 0 < k) (hr : VaSlotsRel m (VaAccount.ofPool g { val := k })) :
    ∃ (obstacles : List (Nat × Nat)) (stackLo stackSize : Nat),
      stackSize ≤ 2 * g.slotBytes ∧
      (∀ a : BitVec 64, 2 ^ 38 ≤ a.toNat → a.toNat < 2 ^ 48 →
        (a.toNat < stackLo ∨ stackLo + stackSize ≤ a.toNat) →
        (∀ e ∈ obstacles, a.toNat < e.1 ∨ e.1 + e.2 ≤ a.toNat) →
        m.perm a = none) ∧
      (∀ e ∈ obstacles, e.2 ≤ g.maxVmaBytes ∨ (g = .gib2 ∧ e.2 ≤ 3 * g.slotBytes)) ∧
      k + (obstacles.map (fun e => vaObsSlotCost g e.2)).sum ≤ g.initSupply := by
  unfold VaSlotsRel at hr
  rw [VaAccount.brkWin_ofPool] at hr
  obtain ⟨g0, hemp, hr0⟩ := hr
  by_cases hgg : g = g0
  · subst hgg
    rw [VaAccount.pool_ofPool_self] at hr0
    exact vaPoolRelAt_to_gap hk hr0
  · have he := hemp g hgg
    rw [VaAccount.pool_ofPool_self] at he
    have h0 := he.1; dsimp only at h0; omega

theorem vaSlotsRel_le_numSlots (g : VaGranularity) {m : Memory} {k : Nat}
    (hr : VaSlotsRel m (VaAccount.ofPool g { val := k })) :
    k ≤ g.numSlots := by
  cases k with
  | zero => exact Nat.zero_le _
  | succ k' =>
    obtain ⟨_, _, _, _, _, _, hbud⟩ := vaSlotsRel_to_gap g (Nat.succ_pos k') hr
    have hsup : g.initSupply ≤ g.numSlots := by cases g <;> decide
    omega

theorem vaSlotsRel_disjoint_granularity {g1 g2 : VaGranularity} {m : Memory} {k1 k2 : Nat}
    (hne : g1 ≠ g2) (h1 : 0 < k1) (h2 : 0 < k2)
    (hr : VaSlotsRel m (VaAccount.ofPool g1 { val := k1 } • VaAccount.ofPool g2 { val := k2 })) :
    False := by
  unfold VaSlotsRel at hr
  have hbw : (VaAccount.ofPool g1 { val := k1 } • VaAccount.ofPool g2 { val := k2 }).brkWin = none := by
    change (VaAccount.ofPool g1 { val := k1 }).brkWin • (VaAccount.ofPool g2 { val := k2 }).brkWin = none
    rw [VaAccount.brkWin_ofPool, VaAccount.brkWin_ofPool]; rfl
  rw [hbw] at hr
  obtain ⟨g0, hemp, _⟩ := hr
  by_cases hg1 : g1 = g0
  · subst hg1
    have he2 := hemp g2 hne.symm
    rw [VaAccount.pool_op, VaAccount.pool_ofPool_self, VaAccount.pool_ofPool_ne _ hne.symm] at he2
    have hv := he2.1
    dsimp only [VaPool.add] at hv
    omega
  · have he1 := hemp g1 hg1
    rw [VaAccount.pool_op, VaAccount.pool_ofPool_self, VaAccount.pool_ofPool_ne _ hne] at he1
    have hv := he1.1
    dsimp only [VaPool.add] at hv
    omega

theorem vaSlotsRel_unit (m : Memory) : VaSlotsRel m {} := by
  unfold VaSlotsRel
  change ∃ g : VaGranularity, (∀ g' : VaGranularity, g' ≠ g → VaPool.Empty (({} : VaAccount).pool g')) ∧
    VaPoolRelAt g m (({} : VaAccount).pool g)
  exact ⟨.gib64, fun g' _ => by rw [VaAccount.pool_unit]; exact VaPool.empty_unit,
    Or.inl (by rw [VaAccount.pool_unit]; exact VaPool.empty_unit)⟩

/-- Universal AArch64 architectural CPU fragment camera (5 fields, OS-independent):
    general/SIMD/status registers, `TPIDR_EL0`, byte-granular data memory, read-execute code
    memory, and the LL/SC (`STXR`/`STLXR`) failure-count upper bound. -/
@[ext]
structure CpuFrag where
  regs      : Option (Iris.Excl (DiscreteVal MachineRegs)) := none
  tpidr     : Option (Iris.DFrac × Iris.Agree (DiscreteVal (BitVec 64))) := none
  dataMem   : BitVec 64 → Option DataCellUR := fun _ => none
  codeMem   : BitVec 64 → Option CodeCellUR := fun _ => none
  exclBound : ExclBound := ⟨none⟩

private theorem core_mono_total {α : Type} [Iris.UCMRA α] {x y : α} (h : x ≼ y) :
    Iris.CMRA.core x ≼ Iris.CMRA.core y := by
  have hx : Iris.CMRA.pcore x = some (Iris.CMRA.core x) := Iris.CMRA.pcore_eq_core x
  obtain ⟨cy, hcy, hinc⟩ := Iris.CMRA.pcore_mono' h hx
  have hcy' : cy = Iris.CMRA.core y := by
    rw [Iris.CMRA.pcore_eq_core y] at hcy
    exact (Option.some.inj hcy).symm
  subst hcy'
  exact hinc

namespace CpuFrag

instance : Inhabited CpuFrag := ⟨{}⟩
instance : Iris.COFE CpuFrag := Iris.COFE.ofDiscrete CpuFrag
instance : Iris.OFE.Discrete CpuFrag := ⟨fun h => h⟩
instance (x : CpuFrag) : Iris.OFE.DiscreteE x := ⟨fun h => h⟩

/-- Validity of a `CpuFrag` (conjunction of componentwise discrete CMRA validities). -/
def ValidProp (f : CpuFrag) : Prop :=
  ✓ f.regs ∧
  ✓ f.tpidr ∧
  ✓ f.dataMem ∧
  ✓ f.codeMem ∧
  ✓ f.exclBound

/-- Total core of a `CpuFrag`. -/
def coreVal (f : CpuFrag) : CpuFrag where
  regs      := Iris.CMRA.core f.regs
  tpidr     := Iris.CMRA.core f.tpidr
  dataMem   := Iris.CMRA.core f.dataMem
  codeMem   := Iris.CMRA.core f.codeMem
  exclBound := Iris.CMRA.core f.exclBound

/-- Composition of two `CpuFrag`s. -/
def opVal (a b : CpuFrag) : CpuFrag where
  regs      := a.regs • b.regs
  tpidr     := a.tpidr • b.tpidr
  dataMem   := a.dataMem • b.dataMem
  codeMem   := a.codeMem • b.codeMem
  exclBound := a.exclBound • b.exclBound

instance : Iris.CMRA CpuFrag where
  pcore f := some (coreVal f)
  op := opVal
  Valid := ValidProp
  ValidN _ := ValidProp
  op_ne.ne _ _ _ h := h ▸ rfl
  pcore_ne {_ x y cx} hEq hpc := by subst hEq; exact ⟨cx, hpc, rfl⟩
  validN_ne hEq hv := hEq ▸ hv
  valid_iff_validN := ⟨fun h _ => h, fun h => h 0⟩
  validN_succ h := h
  validN_op_left {_ x y} hv :=
    ⟨Iris.CMRA.valid_op_left hv.1,
     Iris.CMRA.valid_op_left hv.2.1,
     Iris.CMRA.valid_op_left hv.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2⟩
  assoc := by intro x y z; apply CpuFrag.ext <;> exact Iris.CMRA.assoc
  comm := by intro x y; apply CpuFrag.ext <;> exact Iris.CMRA.comm
  pcore_op_left {x cx} h := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    apply CpuFrag.ext <;> exact Iris.CMRA.core_op _
  pcore_idem {x cx} h := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    exact congrArg some (CpuFrag.ext
      (Iris.CMRA.core_idem x.regs)
      (Iris.CMRA.core_idem x.tpidr)
      (Iris.CMRA.core_idem x.dataMem)
      (Iris.CMRA.core_idem x.codeMem)
      (Iris.CMRA.core_idem x.exclBound))
  pcore_op_mono {x cx} h y := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    obtain ⟨z1, hz1⟩ := core_mono_total (x := x.regs) (y := (opVal x y).regs) ⟨y.regs, rfl⟩
    obtain ⟨z2, hz2⟩ := core_mono_total (x := x.tpidr) (y := (opVal x y).tpidr) ⟨y.tpidr, rfl⟩
    obtain ⟨z3, hz3⟩ := core_mono_total (x := x.dataMem) (y := (opVal x y).dataMem) ⟨y.dataMem, rfl⟩
    obtain ⟨z4, hz4⟩ := core_mono_total (x := x.codeMem) (y := (opVal x y).codeMem) ⟨y.codeMem, rfl⟩
    obtain ⟨z5, hz5⟩ := core_mono_total (x := x.exclBound) (y := (opVal x y).exclBound) ⟨y.exclBound, rfl⟩
    exact ⟨⟨z1, z2, z3, z4, z5⟩, congrArg some (CpuFrag.ext hz1 hz2 hz3 hz4 hz5)⟩
  extend _ h := ⟨_, _, h, rfl, rfl⟩

instance : Iris.CMRA.Discrete CpuFrag where
  discrete_valid h := h

instance : Iris.UCMRA CpuFrag where
  unit := {}
  unit_valid :=
    ⟨Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid,
     Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid⟩
  unit_left_id {x} :=
    CpuFrag.ext
      (Iris.UCMRA.unit_left_id (x := x.regs))
      (Iris.UCMRA.unit_left_id (x := x.tpidr))
      (Iris.UCMRA.unit_left_id (x := x.dataMem))
      (Iris.UCMRA.unit_left_id (x := x.codeMem))
      (Iris.UCMRA.unit_left_id (x := x.exclBound))
  pcore_unit := congrArg some (CpuFrag.ext rfl rfl rfl rfl rfl)

@[simp] theorem op_regs (a b : CpuFrag) : (a • b).regs = a.regs • b.regs := rfl
@[simp] theorem op_tpidr (a b : CpuFrag) : (a • b).tpidr = a.tpidr • b.tpidr := rfl
@[simp] theorem op_dataMem (a b : CpuFrag) : (a • b).dataMem = a.dataMem • b.dataMem := rfl
@[simp] theorem op_codeMem (a b : CpuFrag) : (a • b).codeMem = a.codeMem • b.codeMem := rfl
@[simp] theorem op_exclBound (a b : CpuFrag) : (a • b).exclBound = a.exclBound • b.exclBound := rfl
@[simp] theorem unit_eq : (Iris.UCMRA.unit : CpuFrag) = {} := rfl

end CpuFrag

/-- Linux-specific OS resource algebra (16 discrete unital camera fields): anonymous-mapping tags,
    program break, physical-memory budget, file descriptors and free-slot credits, standard
    streams, filesystem entries, VA-slot accounting, signal state, and entropy oracle. -/
@[ext]
structure LinuxUR where
  anonMem     : BitVec 64 → Option (Iris.Agree (DiscreteVal Bool)) := fun _ => none
  brk         : Option (Iris.Excl (DiscreteVal (BitVec 64 × BitVec 64))) := none
  physBudget  : NatAdd := ⟨0⟩
  fds         : BitVec 64 → Option (Iris.DFrac × Iris.Agree (DiscreteVal Arm64.FdEntry)) := fun _ => none
  fdCredit    : NatAdd := ⟨0⟩
  stdin       : Option (Iris.Excl (DiscreteVal (List (BitVec 8)))) := none
  stdout      : Option (Iris.Excl (DiscreteVal (List (BitVec 8)))) := none
  stderr      : Option (Iris.Excl (DiscreteVal (List (BitVec 8)))) := none
  fsEntries   : Option (Iris.DFrac × Iris.Agree (DiscreteVal (Arm64.FsPath → Option Arm64.FsEntry))) := none
  vaSlots     : VaAccount := {}
  sigActions  : Option (Iris.Excl (DiscreteVal (BitVec 32 → Arm64.SigAction))) := none
  sigAltStack : Option (Iris.Excl (DiscreteVal Arm64.SigAltStack)) := none
  oracle      : Option (Iris.DFrac × Iris.Agree (DiscreteVal Arm64.Oracle)) := none
  oracleIdx   : Option (Iris.Excl (DiscreteVal Nat)) := none
  sigMask     : Option (Iris.Excl (DiscreteVal (BitVec 64))) := none
  sigPending  : Option (Iris.Excl (DiscreteVal (BitVec 64))) := none

namespace LinuxUR

instance : Inhabited LinuxUR := ⟨{}⟩
instance : Iris.COFE LinuxUR := Iris.COFE.ofDiscrete LinuxUR
instance : Iris.OFE.Discrete LinuxUR := ⟨fun h => h⟩
instance (x : LinuxUR) : Iris.OFE.DiscreteE x := ⟨fun h => h⟩

def ValidProp (f : LinuxUR) : Prop :=
  ✓ f.anonMem ∧
  ✓ f.brk ∧
  ✓ f.physBudget ∧
  ✓ f.fds ∧
  ✓ f.fdCredit ∧
  ✓ f.stdin ∧
  ✓ f.stdout ∧
  ✓ f.stderr ∧
  ✓ f.fsEntries ∧
  ✓ f.vaSlots ∧
  ✓ f.sigActions ∧
  ✓ f.sigAltStack ∧
  ✓ f.oracle ∧
  ✓ f.oracleIdx ∧
  ✓ f.sigMask ∧
  ✓ f.sigPending

def coreVal (f : LinuxUR) : LinuxUR where
  anonMem     := Iris.CMRA.core f.anonMem
  brk         := Iris.CMRA.core f.brk
  physBudget  := Iris.CMRA.core f.physBudget
  fds         := Iris.CMRA.core f.fds
  fdCredit    := Iris.CMRA.core f.fdCredit
  stdin       := Iris.CMRA.core f.stdin
  stdout      := Iris.CMRA.core f.stdout
  stderr      := Iris.CMRA.core f.stderr
  fsEntries   := Iris.CMRA.core f.fsEntries
  vaSlots     := Iris.CMRA.core f.vaSlots
  sigActions  := Iris.CMRA.core f.sigActions
  sigAltStack := Iris.CMRA.core f.sigAltStack
  oracle      := Iris.CMRA.core f.oracle
  oracleIdx   := Iris.CMRA.core f.oracleIdx
  sigMask     := Iris.CMRA.core f.sigMask
  sigPending  := Iris.CMRA.core f.sigPending

def opVal (a b : LinuxUR) : LinuxUR where
  anonMem     := a.anonMem • b.anonMem
  brk         := a.brk • b.brk
  physBudget  := a.physBudget • b.physBudget
  fds         := a.fds • b.fds
  fdCredit    := a.fdCredit • b.fdCredit
  stdin       := a.stdin • b.stdin
  stdout      := a.stdout • b.stdout
  stderr      := a.stderr • b.stderr
  fsEntries   := a.fsEntries • b.fsEntries
  vaSlots     := a.vaSlots • b.vaSlots
  sigActions  := a.sigActions • b.sigActions
  sigAltStack := a.sigAltStack • b.sigAltStack
  oracle      := a.oracle • b.oracle
  oracleIdx   := a.oracleIdx • b.oracleIdx
  sigMask     := a.sigMask • b.sigMask
  sigPending  := a.sigPending • b.sigPending

instance : Iris.CMRA LinuxUR where
  pcore f := some (coreVal f)
  op := opVal
  Valid := ValidProp
  ValidN _ := ValidProp
  op_ne.ne _ _ _ h := h ▸ rfl
  pcore_ne {_ x y cx} hEq hpc := by subst hEq; exact ⟨cx, hpc, rfl⟩
  validN_ne hEq hv := hEq ▸ hv
  valid_iff_validN := ⟨fun h _ => h, fun h => h 0⟩
  validN_succ h := h
  validN_op_left {_ x y} hv :=
    ⟨Iris.CMRA.valid_op_left hv.1,
     Iris.CMRA.valid_op_left hv.2.1,
     Iris.CMRA.valid_op_left hv.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1,
     Iris.CMRA.valid_op_left hv.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2⟩
  assoc := by intro x y z; apply LinuxUR.ext <;> exact Iris.CMRA.assoc
  comm := by intro x y; apply LinuxUR.ext <;> exact Iris.CMRA.comm
  pcore_op_left {x cx} h := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    apply LinuxUR.ext <;> exact Iris.CMRA.core_op _
  pcore_idem {x cx} h := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    exact congrArg some (LinuxUR.ext
      (Iris.CMRA.core_idem x.anonMem)
      (Iris.CMRA.core_idem x.brk)
      (Iris.CMRA.core_idem x.physBudget)
      (Iris.CMRA.core_idem x.fds)
      (Iris.CMRA.core_idem x.fdCredit)
      (Iris.CMRA.core_idem x.stdin)
      (Iris.CMRA.core_idem x.stdout)
      (Iris.CMRA.core_idem x.stderr)
      (Iris.CMRA.core_idem x.fsEntries)
      (Iris.CMRA.core_idem x.vaSlots)
      (Iris.CMRA.core_idem x.sigActions)
      (Iris.CMRA.core_idem x.sigAltStack)
      (Iris.CMRA.core_idem x.oracle)
      (Iris.CMRA.core_idem x.oracleIdx)
      (Iris.CMRA.core_idem x.sigMask)
      (Iris.CMRA.core_idem x.sigPending))
  pcore_op_mono {x cx} h y := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    obtain ⟨z1, hz1⟩ := core_mono_total (x := x.anonMem) (y := (opVal x y).anonMem) ⟨y.anonMem, rfl⟩
    obtain ⟨z2, hz2⟩ := core_mono_total (x := x.brk) (y := (opVal x y).brk) ⟨y.brk, rfl⟩
    obtain ⟨z3, hz3⟩ := core_mono_total (x := x.physBudget) (y := (opVal x y).physBudget) ⟨y.physBudget, rfl⟩
    obtain ⟨z4, hz4⟩ := core_mono_total (x := x.fds) (y := (opVal x y).fds) ⟨y.fds, rfl⟩
    obtain ⟨z5, hz5⟩ := core_mono_total (x := x.fdCredit) (y := (opVal x y).fdCredit) ⟨y.fdCredit, rfl⟩
    obtain ⟨z6, hz6⟩ := core_mono_total (x := x.stdin) (y := (opVal x y).stdin) ⟨y.stdin, rfl⟩
    obtain ⟨z7, hz7⟩ := core_mono_total (x := x.stdout) (y := (opVal x y).stdout) ⟨y.stdout, rfl⟩
    obtain ⟨z8, hz8⟩ := core_mono_total (x := x.stderr) (y := (opVal x y).stderr) ⟨y.stderr, rfl⟩
    obtain ⟨z9, hz9⟩ := core_mono_total (x := x.fsEntries) (y := (opVal x y).fsEntries) ⟨y.fsEntries, rfl⟩
    obtain ⟨z10, hz10⟩ := core_mono_total (x := x.vaSlots) (y := (opVal x y).vaSlots) ⟨y.vaSlots, rfl⟩
    obtain ⟨z11, hz11⟩ := core_mono_total (x := x.sigActions) (y := (opVal x y).sigActions) ⟨y.sigActions, rfl⟩
    obtain ⟨z12, hz12⟩ := core_mono_total (x := x.sigAltStack) (y := (opVal x y).sigAltStack) ⟨y.sigAltStack, rfl⟩
    obtain ⟨z13, hz13⟩ := core_mono_total (x := x.oracle) (y := (opVal x y).oracle) ⟨y.oracle, rfl⟩
    obtain ⟨z14, hz14⟩ := core_mono_total (x := x.oracleIdx) (y := (opVal x y).oracleIdx) ⟨y.oracleIdx, rfl⟩
    obtain ⟨z15, hz15⟩ := core_mono_total (x := x.sigMask) (y := (opVal x y).sigMask) ⟨y.sigMask, rfl⟩
    obtain ⟨z16, hz16⟩ := core_mono_total (x := x.sigPending) (y := (opVal x y).sigPending) ⟨y.sigPending, rfl⟩
    exact ⟨⟨z1, z2, z3, z4, z5, z6, z7, z8, z9, z10, z11, z12, z13, z14, z15, z16⟩,
      congrArg some (LinuxUR.ext hz1 hz2 hz3 hz4 hz5 hz6 hz7 hz8 hz9 hz10 hz11 hz12 hz13 hz14 hz15 hz16)⟩
  extend _ h := ⟨_, _, h, rfl, rfl⟩

instance : Iris.CMRA.Discrete LinuxUR where
  discrete_valid h := h

instance : Iris.UCMRA LinuxUR where
  unit := {}
  unit_valid :=
    ⟨Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid,
     Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid,
     Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid,
     Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid, Iris.UCMRA.unit_valid⟩
  unit_left_id {x} :=
    LinuxUR.ext
      (Iris.UCMRA.unit_left_id (x := x.anonMem))
      (Iris.UCMRA.unit_left_id (x := x.brk))
      (Iris.UCMRA.unit_left_id (x := x.physBudget))
      (Iris.UCMRA.unit_left_id (x := x.fds))
      (Iris.UCMRA.unit_left_id (x := x.fdCredit))
      (Iris.UCMRA.unit_left_id (x := x.stdin))
      (Iris.UCMRA.unit_left_id (x := x.stdout))
      (Iris.UCMRA.unit_left_id (x := x.stderr))
      (Iris.UCMRA.unit_left_id (x := x.fsEntries))
      (Iris.UCMRA.unit_left_id (x := x.vaSlots))
      (Iris.UCMRA.unit_left_id (x := x.sigActions))
      (Iris.UCMRA.unit_left_id (x := x.sigAltStack))
      (Iris.UCMRA.unit_left_id (x := x.oracle))
      (Iris.UCMRA.unit_left_id (x := x.oracleIdx))
      (Iris.UCMRA.unit_left_id (x := x.sigMask))
      (Iris.UCMRA.unit_left_id (x := x.sigPending))
  pcore_unit := congrArg some (LinuxUR.ext rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl)

@[simp] theorem unit_eq : (Iris.UCMRA.unit : LinuxUR) = {} := rfl
@[simp] theorem empty_op (x : LinuxUR) : ({} : LinuxUR) • x = x := Iris.UCMRA.unit_left_id
@[simp] theorem op_empty (x : LinuxUR) : x • ({} : LinuxUR) = x :=
  Iris.CMRA.comm.trans Iris.UCMRA.unit_left_id
@[simp] theorem op_anonMem (a b : LinuxUR) : (a • b).anonMem = a.anonMem • b.anonMem := rfl
@[simp] theorem op_brk (a b : LinuxUR) : (a • b).brk = a.brk • b.brk := rfl
@[simp] theorem op_physBudget (a b : LinuxUR) : (a • b).physBudget = a.physBudget • b.physBudget := rfl
@[simp] theorem op_fds (a b : LinuxUR) : (a • b).fds = a.fds • b.fds := rfl
@[simp] theorem op_fdCredit (a b : LinuxUR) : (a • b).fdCredit = a.fdCredit • b.fdCredit := rfl
@[simp] theorem op_stdin (a b : LinuxUR) : (a • b).stdin = a.stdin • b.stdin := rfl
@[simp] theorem op_stdout (a b : LinuxUR) : (a • b).stdout = a.stdout • b.stdout := rfl
@[simp] theorem op_stderr (a b : LinuxUR) : (a • b).stderr = a.stderr • b.stderr := rfl
@[simp] theorem op_fsEntries (a b : LinuxUR) : (a • b).fsEntries = a.fsEntries • b.fsEntries := rfl
@[simp] theorem op_vaSlots (a b : LinuxUR) : (a • b).vaSlots = a.vaSlots • b.vaSlots := rfl
@[simp] theorem op_sigActions (a b : LinuxUR) : (a • b).sigActions = a.sigActions • b.sigActions := rfl
@[simp] theorem op_sigAltStack (a b : LinuxUR) : (a • b).sigAltStack = a.sigAltStack • b.sigAltStack := rfl
@[simp] theorem op_oracle (a b : LinuxUR) : (a • b).oracle = a.oracle • b.oracle := rfl
@[simp] theorem op_oracleIdx (a b : LinuxUR) : (a • b).oracleIdx = a.oracleIdx • b.oracleIdx := rfl
@[simp] theorem op_sigMask (a b : LinuxUR) : (a • b).sigMask = a.sigMask • b.sigMask := rfl
@[simp] theorem op_sigPending (a b : LinuxUR) : (a • b).sigPending = a.sigPending • b.sigPending := rfl

end LinuxUR

/-- Generic OS-parameterized machine-fragment camera pairing universal AArch64 `CpuFrag` with
    any discrete unital OS resource algebra `OsUR`. -/
@[ext]
structure MachineFragFor (OsUR : Type) where
  regs      : Option (Iris.Excl (DiscreteVal MachineRegs)) := none
  tpidr     : Option (Iris.DFrac × Iris.Agree (DiscreteVal (BitVec 64))) := none
  dataMem   : BitVec 64 → Option DataCellUR := fun _ => none
  codeMem   : BitVec 64 → Option CodeCellUR := fun _ => none
  exclBound : ExclBound := {}
  os        : OsUR

namespace MachineFragFor

/-- Project the 5 universal AArch64 CPU fields as a `CpuFrag`. -/
@[simp] def cpu {OsUR : Type} (f : MachineFragFor OsUR) : CpuFrag :=
  ⟨f.regs, f.tpidr, f.dataMem, f.codeMem, f.exclBound⟩

/-- Combine a universal `CpuFrag` with an OS fragment `os : OsUR`. -/
@[simp] def ofCpuOs {OsUR : Type} (c : CpuFrag) (o : OsUR) : MachineFragFor OsUR :=
  ⟨c.regs, c.tpidr, c.dataMem, c.codeMem, c.exclBound, o⟩

theorem ext_cpu_os {OsUR : Type} {a b : MachineFragFor OsUR}
    (hc : a.cpu = b.cpu) (ho : a.os = b.os) : a = b := by
  cases a; cases b
  cases hc; cases ho; rfl

instance {OsUR : Type} [Inhabited OsUR] : Inhabited (MachineFragFor OsUR) :=
  ⟨ofCpuOs {} default⟩
instance {OsUR : Type} : Iris.COFE (MachineFragFor OsUR) := Iris.COFE.ofDiscrete (MachineFragFor OsUR)
instance {OsUR : Type} : Iris.OFE.Discrete (MachineFragFor OsUR) := ⟨fun h => h⟩
instance {OsUR : Type} (x : MachineFragFor OsUR) : Iris.OFE.DiscreteE x := ⟨fun h => h⟩

/-- Validity of a `MachineFragFor OsUR` (preserving `.2.2.1` for `dataMem` and `.2.2.2.1` for `codeMem`). -/
def ValidProp {OsUR : Type} [Iris.UCMRA OsUR] (f : MachineFragFor OsUR) : Prop :=
  ✓ f.regs ∧ ✓ f.tpidr ∧ (∀ a, ✓ f.dataMem a) ∧ (∀ a, ✓ f.codeMem a) ∧ ✓ f.os

theorem validProp_of_cpu_os {OsUR : Type} [Iris.UCMRA OsUR] {f : MachineFragFor OsUR}
    (hc : ✓ f.cpu) (ho : ✓ f.os) : ValidProp f :=
  ⟨hc.1, hc.2.1, hc.2.2.1, hc.2.2.2.1, ho⟩

theorem validProp_to_cpu {OsUR : Type} [Iris.UCMRA OsUR] {f : MachineFragFor OsUR}
    (hv : ValidProp f) : ✓ f.cpu :=
  ⟨hv.1, hv.2.1, hv.2.2.1, hv.2.2.2.1, trivial⟩

/-- Total core of a `MachineFragFor OsUR`. -/
def coreVal {OsUR : Type} [Iris.UCMRA OsUR] (f : MachineFragFor OsUR) : MachineFragFor OsUR where
  regs      := Iris.CMRA.core f.regs
  tpidr     := Iris.CMRA.core f.tpidr
  dataMem   := fun a => Iris.CMRA.core (f.dataMem a)
  codeMem   := fun a => Iris.CMRA.core (f.codeMem a)
  exclBound := f.exclBound
  os        := Iris.CMRA.core f.os

/-- Composition of two `MachineFragFor OsUR` fragments. -/
def opVal {OsUR : Type} [Iris.UCMRA OsUR] (a b : MachineFragFor OsUR) : MachineFragFor OsUR where
  regs      := a.regs • b.regs
  tpidr     := a.tpidr • b.tpidr
  dataMem   := fun addr => a.dataMem addr • b.dataMem addr
  codeMem   := fun addr => a.codeMem addr • b.codeMem addr
  exclBound := a.exclBound • b.exclBound
  os        := a.os • b.os

instance {OsUR : Type} [Iris.UCMRA OsUR] : Iris.CMRA (MachineFragFor OsUR) where
  pcore f := some (coreVal f)
  op := opVal
  Valid := ValidProp
  ValidN _ := ValidProp
  op_ne.ne _ _ _ h := h ▸ rfl
  pcore_ne {_ x y cx} hEq hpc := by subst hEq; exact ⟨cx, hpc, rfl⟩
  validN_ne hEq hv := hEq ▸ hv
  valid_iff_validN := ⟨fun h _ => h, fun h => h 0⟩
  validN_succ h := h
  validN_op_left {_ x y} hv :=
    ⟨Iris.CMRA.valid_op_left hv.1,
     Iris.CMRA.valid_op_left hv.2.1,
     fun a => Iris.CMRA.valid_op_left (hv.2.2.1 a),
     fun a => Iris.CMRA.valid_op_left (hv.2.2.2.1 a),
     Iris.CMRA.valid_op_left hv.2.2.2.2⟩
  assoc := by
    intro x y z
    exact ext_cpu_os (Iris.CMRA.assoc (x := x.cpu) (y := y.cpu) (z := z.cpu)) Iris.CMRA.assoc
  comm := by
    intro x y
    exact ext_cpu_os (Iris.CMRA.comm (x := x.cpu) (y := y.cpu)) Iris.CMRA.comm
  pcore_op_left {x cx} h := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    exact ext_cpu_os (Iris.CMRA.core_op x.cpu) (Iris.CMRA.core_op x.os)
  pcore_idem {x cx} h := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    exact congrArg some (ext_cpu_os (Iris.CMRA.core_idem x.cpu) (Iris.CMRA.core_idem x.os))
  pcore_op_mono {x cx} h y := by
    have hcx : cx = coreVal x := (Option.some.inj h).symm
    subst hcx
    obtain ⟨zc, hzc⟩ := core_mono_total (x := x.cpu) (y := (opVal x y).cpu) ⟨y.cpu, rfl⟩
    obtain ⟨zo, hzo⟩ := core_mono_total (x := x.os) (y := (opVal x y).os) ⟨y.os, rfl⟩
    refine ⟨ofCpuOs zc zo, congrArg some ?_⟩
    exact ext_cpu_os hzc hzo
  extend _ h := ⟨_, _, h, rfl, rfl⟩

instance {OsUR : Type} [Iris.UCMRA OsUR] :
    Iris.CMRA.Discrete (MachineFragFor OsUR) where
  discrete_valid h := h

instance {OsUR : Type} [Iris.UCMRA OsUR] :
    Iris.UCMRA (MachineFragFor OsUR) where
  unit := ofCpuOs {} Iris.UCMRA.unit
  unit_valid := ⟨trivial, trivial, fun _ => trivial, fun _ => trivial, Iris.UCMRA.unit_valid⟩
  unit_left_id {x} :=
    ext_cpu_os (Iris.UCMRA.unit_left_id (x := x.cpu)) (Iris.UCMRA.unit_left_id (x := x.os))
  pcore_unit := by
    have hos : Iris.CMRA.core (Iris.UCMRA.unit : OsUR) = Iris.UCMRA.unit := by
      have h1 := Iris.CMRA.pcore_eq_core (Iris.UCMRA.unit : OsUR)
      have h2 := Iris.UCMRA.pcore_unit (α := OsUR)
      exact Option.some.inj (h1.symm.trans h2)
    exact congrArg some (ext_cpu_os rfl hos)

instance {OsUR : Type} [Iris.UCMRA OsUR] : EmptyCollection (MachineFragFor OsUR) :=
  ⟨ofCpuOs {} Iris.UCMRA.unit⟩

@[simp] theorem op_cpu {OsUR : Type} [Iris.UCMRA OsUR]
    (a b : MachineFragFor OsUR) : (a • b).cpu = a.cpu • b.cpu := rfl
@[simp] theorem op_os {OsUR : Type} [Iris.UCMRA OsUR]
    (a b : MachineFragFor OsUR) : (a • b).os = a.os • b.os := rfl
@[simp] theorem unit_cpu {OsUR : Type} [Iris.UCMRA OsUR] :
    (Iris.UCMRA.unit : MachineFragFor OsUR).cpu = {} := rfl
@[simp] theorem unit_os {OsUR : Type} [Iris.UCMRA OsUR] :
    (Iris.UCMRA.unit : MachineFragFor OsUR).os = Iris.UCMRA.unit := rfl

-- Linux-specific field projections via dot notation on `MachineFragFor LinuxUR`:
@[simp] abbrev anonMem (f : MachineFragFor LinuxUR) := f.os.anonMem
@[simp] abbrev brk (f : MachineFragFor LinuxUR) := f.os.brk
@[simp] abbrev physBudget (f : MachineFragFor LinuxUR) := f.os.physBudget
@[simp] abbrev fds (f : MachineFragFor LinuxUR) := f.os.fds
@[simp] abbrev fdCredit (f : MachineFragFor LinuxUR) := f.os.fdCredit
@[simp] abbrev stdin (f : MachineFragFor LinuxUR) := f.os.stdin
@[simp] abbrev stdout (f : MachineFragFor LinuxUR) := f.os.stdout
@[simp] abbrev stderr (f : MachineFragFor LinuxUR) := f.os.stderr
@[simp] abbrev fsEntries (f : MachineFragFor LinuxUR) := f.os.fsEntries
@[simp] abbrev vaSlots (f : MachineFragFor LinuxUR) := f.os.vaSlots
@[simp] abbrev sigActions (f : MachineFragFor LinuxUR) := f.os.sigActions
@[simp] abbrev sigAltStack (f : MachineFragFor LinuxUR) := f.os.sigAltStack
@[simp] abbrev oracle (f : MachineFragFor LinuxUR) := f.os.oracle
@[simp] abbrev oracleIdx (f : MachineFragFor LinuxUR) := f.os.oracleIdx
@[simp] abbrev sigMask (f : MachineFragFor LinuxUR) := f.os.sigMask
@[simp] abbrev sigPending (f : MachineFragFor LinuxUR) := f.os.sigPending

end MachineFragFor

/-- Linux user-space machine fragment (`MachineFragFor LinuxUR`), preserving full backwards
    compatibility across existing Linux `Core`, `Logic`, `Process`, and `CaseStudies` modules. -/
abbrev MachineFrag := MachineFragFor LinuxUR

namespace MachineFrag

abbrev ValidProp (f : MachineFrag) : Prop := MachineFragFor.ValidProp f
abbrev coreVal (f : MachineFrag) : MachineFrag := MachineFragFor.coreVal f
abbrev opVal (a b : MachineFrag) : MachineFrag := MachineFragFor.opVal a b

/-- Backwards-compatible 21-field extensionality lemma for `MachineFrag`. -/
theorem ext {a b : MachineFrag}
    (h1 : a.regs = b.regs) (h2 : a.tpidr = b.tpidr)
    (h3 : a.dataMem = b.dataMem) (h4 : a.codeMem = b.codeMem)
    (h5 : a.anonMem = b.anonMem) (h6 : a.brk = b.brk)
    (h7 : a.physBudget = b.physBudget) (h8 : a.fds = b.fds)
    (h9 : a.fdCredit = b.fdCredit) (h10 : a.stdin = b.stdin)
    (h11 : a.stdout = b.stdout) (h12 : a.stderr = b.stderr)
    (h13 : a.fsEntries = b.fsEntries) (h14 : a.vaSlots = b.vaSlots)
    (h15 : a.sigActions = b.sigActions) (h16 : a.sigAltStack = b.sigAltStack)
    (h17 : a.exclBound = b.exclBound) (h18 : a.oracle = b.oracle)
    (h19 : a.oracleIdx = b.oracleIdx) (h20 : a.sigMask = b.sigMask)
    (h21 : a.sigPending = b.sigPending) : a = b :=
  MachineFragFor.ext h1 h2 h3 h4 h17
    (LinuxUR.ext h5 h6 h7 h8 h9 h10 h11 h12 h13 h14 h15 h16 h18 h19 h20 h21)

@[simp] theorem op_regs (a b : MachineFrag) : (a • b).regs = a.regs • b.regs := rfl
@[simp] theorem op_tpidr (a b : MachineFrag) : (a • b).tpidr = a.tpidr • b.tpidr := rfl
@[simp] theorem op_dataMem (a b : MachineFrag) : (a • b).dataMem = a.dataMem • b.dataMem := rfl
@[simp] theorem op_codeMem (a b : MachineFrag) : (a • b).codeMem = a.codeMem • b.codeMem := rfl
@[simp] theorem op_anonMem (a b : MachineFrag) : (a • b).anonMem = a.anonMem • b.anonMem := rfl
@[simp] theorem op_brk (a b : MachineFrag) : (a • b).brk = a.brk • b.brk := rfl
@[simp] theorem op_physBudget (a b : MachineFrag) : (a • b).physBudget = a.physBudget • b.physBudget := rfl
@[simp] theorem op_fds (a b : MachineFrag) : (a • b).fds = a.fds • b.fds := rfl
@[simp] theorem op_fdCredit (a b : MachineFrag) : (a • b).fdCredit = a.fdCredit • b.fdCredit := rfl
@[simp] theorem op_stdin (a b : MachineFrag) : (a • b).stdin = a.stdin • b.stdin := rfl
@[simp] theorem op_stdout (a b : MachineFrag) : (a • b).stdout = a.stdout • b.stdout := rfl
@[simp] theorem op_stderr (a b : MachineFrag) : (a • b).stderr = a.stderr • b.stderr := rfl
@[simp] theorem op_fsEntries (a b : MachineFrag) : (a • b).fsEntries = a.fsEntries • b.fsEntries := rfl
@[simp] theorem op_vaSlots (a b : MachineFrag) : (a • b).vaSlots = a.vaSlots • b.vaSlots := rfl
@[simp] theorem op_sigActions (a b : MachineFrag) : (a • b).sigActions = a.sigActions • b.sigActions := rfl
@[simp] theorem op_sigAltStack (a b : MachineFrag) : (a • b).sigAltStack = a.sigAltStack • b.sigAltStack := rfl
@[simp] theorem op_exclBound (a b : MachineFrag) : (a • b).exclBound = a.exclBound • b.exclBound := rfl
@[simp] theorem op_oracle (a b : MachineFrag) : (a • b).oracle = a.oracle • b.oracle := rfl
@[simp] theorem op_oracleIdx (a b : MachineFrag) : (a • b).oracleIdx = a.oracleIdx • b.oracleIdx := rfl
@[simp] theorem op_sigMask (a b : MachineFrag) : (a • b).sigMask = a.sigMask • b.sigMask := rfl
@[simp] theorem op_sigPending (a b : MachineFrag) : (a • b).sigPending = a.sigPending • b.sigPending := rfl

@[simp] theorem unit_eq : (Iris.UCMRA.unit : MachineFrag) = ({} : MachineFrag) := rfl

end MachineFrag

/-! ## Machine State Interpretation & `MachineViewRel` -/

/-- Count of closed (`none`) file-descriptor slots in `[3, 1024)` (`FsState.maxOpenFds = 1024`). -/
def freeDynamicFds (fs : FsState) : Nat :=
  (List.range (FsState.maxOpenFds - 3)).countP fun i =>
    fs.fds (BitVec.ofNat 64 (i + 3)) == none

/-- Standard input descriptor at `fd = 0` at byte offset `pos`. -/
def stdioStdinFd (pos : Nat) : FdEntry :=
  { path := "", accMode := .rdonly, append := false, cloexec := false, offset := pos, kind := .stdio }

/-- Standard output/error descriptor (`fd = 1` or `fd = 2`). -/
def stdioOutFd : FdEntry :=
  { path := "", accMode := .wronly, append := true, cloexec := false, offset := 0, kind := .stdio }

/-- Per-byte tie between `DataCellUR` and `Arm64.Memory` at address `a`. -/
def DataCellRel (m : Memory) (a : BitVec 64) (c : DataCellUR) : Prop :=
  match c with
  | .inl (.excl ⟨.uninit⟩) =>
    m.perm a = some Perm.rw ∧ m.isLazyFree a = false
  | .inl (.excl ⟨.protNone⟩) =>
    m.perm a = some Perm.protNone ∧ m.isLazyFree a = false
  | .inl (.excl ⟨.lazyFree⟩) =>
    m.perm a = some Perm.rw
  | .inl .invalid =>
    False
  | .invalid =>
    False
  | .inr (dq, ag) =>
    ✓ dq ∧
    ∃ b : BitVec 8,
      ag = Iris.toAgree ⟨b⟩ ∧
      m.isLazyFree a = false ∧
      m.read8 a = b ∧
      match dq with
      | .discard => (m.perm a).r = true
      | .own _ | .ownDiscard _ => m.perm a = some Perm.rw

/-- Optional exclusive slot predicate. -/
def ExclOptRel {α : Type} (P : α → Prop) (o : Option (Iris.Excl (DiscreteVal α))) : Prop :=
  match o with
  | none => True
  | some (.excl ⟨v⟩) => P v
  | some .invalid => False

/-- Optional discardable-fraction + agreement slot predicate. -/
def DfracAgreeOptRel {α : Type} (target : α)
    (o : Option (Iris.DFrac × Iris.Agree (DiscreteVal α))) : Prop :=
  match o with
  | none => True
  | some (dq, ag) => ✓ dq ∧ ag = Iris.toAgree ⟨target⟩

/-- Authoritative-fragment relation between concrete `Arm64.State` and `MachineFrag`. -/
def MachineRelProp (s : State) (f : MachineFrag) : Prop :=
  ExclOptRel (fun rb => MachineRegs.ofState s = rb) f.regs ∧
  DfracAgreeOptRel s.tpidrEl0 f.tpidr ∧
  (∀ a c, f.dataMem a = some c → DataCellRel s.mem a c) ∧
  (∀ a ag, f.codeMem a = some ag →
    ∃ b : BitVec 8,
      ag = Iris.toAgree ⟨b⟩ ∧
      s.mem.perm a = some Perm.rx ∧
      s.mem.isLazyFree a = false ∧
      s.mem.read8 a = b) ∧
  (∀ a ag, f.anonMem a = some ag →
    ag = Iris.toAgree ⟨true⟩ ∧ ((s.mem.perm a).mapped = true → s.mem.isAnon a = true)) ∧
  ExclOptRel (fun p => s.brkStart = p.1 ∧ s.brk = p.2) f.brk ∧
  (f.physBudget.val ≤ s.physMemAvail) ∧
  (∀ fd x, f.fds fd = some x →
    fd ≠ 0#64 ∧ ✓ x.1 ∧ ∃ entry : FdEntry, x.2 = Iris.toAgree ⟨entry⟩ ∧ s.fs.fds fd = some entry) ∧
  (f.fdCredit.val ≤ freeDynamicFds s.fs) ∧
  ExclOptRel (fun rem => ∃ pos : Nat, s.fs.fds 0#64 = some (stdioStdinFd pos) ∧ s.fs.stdin.drop pos = rem) f.stdin ∧
  ExclOptRel (fun bs => ProcessOutcome.traceStreamBytes .stdout s.trace = bs) f.stdout ∧
  ExclOptRel (fun bs => ProcessOutcome.traceStreamBytes .stderr s.trace = bs) f.stderr ∧
  DfracAgreeOptRel s.fs.entries f.fsEntries ∧
  VaSlotsRel s.mem f.vaSlots ∧
  ExclOptRel (fun acts => s.sigActions = acts) f.sigActions ∧
  ExclOptRel (fun sas => s.sigAltStack = sas) f.sigAltStack ∧
  (∀ k, f.exclBound.bound = some k → s.exclFails.length ≤ k) ∧
  DfracAgreeOptRel s.oracle f.oracle ∧
  ExclOptRel (fun lb => lb ≤ s.oracleIdx) f.oracleIdx ∧
  ExclOptRel (fun mask => s.sigMask = mask) f.sigMask ∧
  ExclOptRel (fun pend => s.sigPending = pend) f.sigPending

/-- Inductive invariant on per-thread blocked/pending signal masks across `.Running` states:
    1. Every pending signal bit is currently blocked in `s.sigMask`
       (`(s.sigPending &&& ~~~s.sigMask) = 0#64`), and
    2. Only `SIGABRT_BIT` (`0x20#64`) can ever be queued in `s.sigPending`
       (`(s.sigPending &&& ~~~SIGABRT_BIT) = 0#64`). -/
def SigStateInv (s : State) : Prop :=
  (s.sigPending &&& ~~~s.sigMask) = 0#64 ∧
  (s.sigPending &&& ~~~SIGABRT_BIT) = 0#64

/-- Canonical 48-bit user virtual-address mapping invariant: every mapped byte in `m` lies strictly
    below `USER_VA_LIMIT` (`2 ^ 48`). -/
def UserVaMapped (m : Memory) : Prop :=
  ∀ a : BitVec 64, (m.perm a).mapped = true → a.toNat < USER_VA_LIMIT

theorem allPerm_at_offset_world {m : Memory} {p : Option Perm → Bool} {addr : BitVec 64} {n : Nat}
    (hall : m.allPerm p addr n = true) {i : Nat} (hi : i < n) :
    p (m.perm (addr + BitVec.ofNat 64 i)) = true := by
  induction i generalizing addr n with
  | zero =>
    cases n with
    | zero => omega
    | succ n' =>
      simp only [Mem.allPerm, Bool.and_eq_true] at hall
      simpa using hall.1
  | succ i' ih =>
    cases n with
    | zero => omega
    | succ n' =>
      simp only [Mem.allPerm, Bool.and_eq_true] at hall
      have hstep := ih hall.2 (by omega)
      have hadd : addr + 1#64 + BitVec.ofNat 64 i' = addr + BitVec.ofNat 64 (i' + 1) := by
        rw [BitVec.add_assoc]
        congr 1
        change BitVec.ofNat 64 1 + BitVec.ofNat 64 i' = BitVec.ofNat 64 (i' + 1)
        rw [← BitVec.ofNat_add, Nat.add_comm]
      rwa [hadd] at hstep

/-- Any non-empty mapped range `[addr, addr + n)` (`0 < n ≤ 2 ^ 64`) in a `UserVaMapped` memory
    satisfies `addr.toNat + n ≤ USER_VA_LIMIT` (`2 ^ 48`) without wrap-around. -/
theorem va_bound_of_userVaMapped {m : Memory} (hva : UserVaMapped m)
    {addr : BitVec 64} {n : Nat} (hpos : 0 < n) (hn : n ≤ 2 ^ 64)
    (hmapped : m.allPerm (·.mapped) addr n = true) :
    addr.toNat + n ≤ USER_VA_LIMIT := by
  have h0_map : (m.perm addr).mapped = true := by
    simpa using allPerm_at_offset_world hmapped hpos
  have h0_lt : addr.toNat < USER_VA_LIMIT := hva addr h0_map
  apply Classical.byContradiction
  intro hover
  have hgt : USER_VA_LIMIT < addr.toNat + n := by omega
  let k : Nat := USER_VA_LIMIT - addr.toNat
  have hk_lt : k < n := by omega
  have hk_map : (m.perm (addr + BitVec.ofNat 64 k)).mapped = true :=
    allPerm_at_offset_world hmapped hk_lt
  have hk_va := hva (addr + BitVec.ofNat 64 k) hk_map
  have hlim_lt : USER_VA_LIMIT < 2 ^ 64 := by decide
  have hk_u64 : k < 2 ^ 64 := by omega
  have hsum_eq : (addr + BitVec.ofNat 64 k).toNat = USER_VA_LIMIT := by
    rw [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hk_u64,
        show addr.toNat + k = USER_VA_LIMIT by omega, Nat.mod_eq_of_lt hlim_lt]
  omega

theorem allPerm_mapped_of_r_world {m : Memory} {addr : BitVec 64} {n : Nat}
    (h : m.allPerm (·.r) addr n = true) :
    m.allPerm (·.mapped) addr n = true := by
  induction n generalizing addr with
  | zero => rfl
  | succ n' ih =>
    simp only [Mem.allPerm, Bool.and_eq_true] at h ⊢
    refine ⟨?_, ih h.2⟩
    cases hp : m.perm addr with
    | none => rw [hp] at h; cases h.1
    | some _ => rfl

theorem va_bound_of_canRead {m : Memory} (hva : UserVaMapped m)
    {addr : BitVec 64} {n : Nat} (hpos : 0 < n) (hn : n ≤ 2 ^ 64)
    (hcr : m.canRead addr n = true) :
    addr.toNat + n ≤ USER_VA_LIMIT :=
  va_bound_of_userVaMapped hva hpos hn
    (allPerm_mapped_of_r_world ((Bool.and_eq_true _ _).mp hcr).1)

theorem allPerm_mapped_of_canWrite_world {m : Memory} {addr : BitVec 64} {n : Nat}
    (h : m.canWrite addr n = true) :
    m.allPerm (·.mapped) addr n = true := by
  unfold Mem.canWrite at h
  induction n generalizing addr with
  | zero => rfl
  | succ n' ih =>
    simp only [Mem.allPerm, Bool.and_eq_true] at h ⊢
    refine ⟨?_, ih h.2⟩
    cases hp : m.perm addr with
    | none => rw [hp] at h; cases h.1.1
    | some _ => rfl

theorem va_bound_of_canWrite {m : Memory} (hva : UserVaMapped m)
    {addr : BitVec 64} {n : Nat} (hpos : 0 < n) (hn : n ≤ 2 ^ 64)
    (hcw : m.canWrite addr n = true) :
    addr.toNat + n ≤ USER_VA_LIMIT :=
  va_bound_of_userVaMapped hva hpos hn (allPerm_mapped_of_canWrite_world hcw)

/-- Step-indexed `ViewRel` wrapper combining `UserVaMapped`, `SigStateInv`, and `MachineRelProp`. -/
def MachineViewRel : ViewRel (DiscreteVal State) MachineFrag :=
  fun _ s f => UserVaMapped s.val.mem ∧ SigStateInv s.val ∧ MachineRelProp s.val f

private theorem dataCellRel_valid {m : Memory} {a : BitVec 64} {c : DataCellUR}
    (h : DataCellRel m a c) : ✓ c := by
  rcases c with (_ | _) | ⟨dq, ag⟩ | _
  · trivial
  · exact h.elim
  · obtain ⟨hdq, b, rfl, _⟩ := h
    exact ⟨hdq, Iris.Agree.toAgree_valid⟩
  · exact h.elim

private theorem dataCellRel_mono_left {m : Memory} {a : BitVec 64} {c1 c2 : DataCellUR}
    (h : DataCellRel m a (c1 • c2)) : DataCellRel m a c1 := by
  rcases c1 with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq1, ag1⟩ | _ <;>
    rcases c2 with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq2, ag2⟩ | _
  all_goals try exact False.elim h
  obtain ⟨hdq, b, hag, hnlf, hr8, hperm⟩ := h
  have hdq1 : ✓ dq1 := Iris.CMRA.valid_op_left hdq
  have hag1 : ag1 = Iris.toAgree ⟨b⟩ := agree_eq_of_op_eq_toAgree hag
  refine ⟨hdq1, b, hag1, hnlf, hr8, ?_⟩
  cases dq1 with
  | discard =>
    cases dq2 with
    | discard => exact hperm
    | own _ | ownDiscard _ =>
      change m.perm a = some Perm.rw at hperm
      rw [hperm]; rfl
  | own _ | ownDiscard _ =>
    cases dq2 <;> exact hperm

theorem machineRelProp_valid {s : State} {f : MachineFrag} (h : MachineRelProp s f) : ✓ f := by
  rcases f with ⟨r, tp, dm, cm, eb, o⟩
  rcases h with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, _, hfds, _, hstdin, hstdout, hstderr,
                 hfs, hva, hsa, hsas, _, horacle, horacleIdx, hsm, hsp⟩
  dsimp only [MachineFragFor.anonMem,
    MachineFragFor.brk, MachineFragFor.physBudget, MachineFragFor.fds,
    MachineFragFor.fdCredit, MachineFragFor.stdin, MachineFragFor.stdout,
    MachineFragFor.stderr, MachineFragFor.fsEntries, MachineFragFor.vaSlots,
    MachineFragFor.sigActions, MachineFragFor.sigAltStack, MachineFragFor.oracle,
    MachineFragFor.oracleIdx, MachineFragFor.sigMask, MachineFragFor.sigPending] at *
  show MachineFragFor.ValidProp ⟨r, tp, dm, cm, eb, o⟩
  refine ⟨?_, ?_, ?_, ?_, ⟨?_, ?_, trivial, ?_, trivial, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩⟩
  · cases hr : r with
    | none => trivial
    | some z =>
      rw [hr] at hregs
      cases z with
      | excl _ => trivial
      | invalid => exact hregs
  · cases ht : tp with
    | none => trivial
    | some p =>
      rw [ht] at htpidr
      rcases p with ⟨dq, ag⟩
      rw [htpidr.2]
      exact (Iris.CMRA.valid_iff_validN' 0).mpr ⟨htpidr.1.validN, Iris.Agree.toAgree_validN⟩
  · intro a
    dsimp only
    cases hda : dm a with
    | none => trivial
    | some cell => exact dataCellRel_valid (hdata a cell hda)
  · intro a
    dsimp only
    cases hca : cm a with
    | none => trivial
    | some ag =>
      obtain ⟨b, rfl, _⟩ := hcode a ag hca
      exact Iris.Agree.toAgree_valid
  · intro a
    cases hva' : o.anonMem a with
    | none => trivial
    | some ag =>
      rw [(hanon a ag hva').1]
      exact Iris.Agree.toAgree_valid
  · cases hb : o.brk with
    | none => trivial
    | some z =>
      rw [hb] at hbrk
      cases z with
      | excl _ => trivial
      | invalid => exact hbrk
  · intro fd
    cases hfd : o.fds fd with
    | none => trivial
    | some x =>
      obtain ⟨_, hdq, entry, hag, _⟩ := hfds fd x hfd
      rcases x with ⟨dq, ag⟩
      simp only at hdq hag
      rw [hag]
      exact (Iris.CMRA.valid_iff_validN' 0).mpr ⟨hdq.validN, Iris.Agree.toAgree_validN⟩
  · cases hsi : o.stdin with
    | none => trivial
    | some z =>
      rw [hsi] at hstdin
      cases z with
      | excl _ => trivial
      | invalid => exact hstdin
  · cases hso : o.stdout with
    | none => trivial
    | some z =>
      rw [hso] at hstdout
      cases z with
      | excl _ => trivial
      | invalid => exact hstdout
  · cases hse : o.stderr with
    | none => trivial
    | some z =>
      rw [hse] at hstderr
      cases z with
      | excl _ => trivial
      | invalid => exact hstderr
  · cases hfe : o.fsEntries with
    | none => trivial
    | some p =>
      rw [hfe] at hfs
      rcases p with ⟨dq, ag⟩
      rw [hfs.2]
      exact (Iris.CMRA.valid_iff_validN' 0).mpr ⟨hfs.1.validN, Iris.Agree.toAgree_validN⟩
  · show ✓ o.vaSlots.brkWin
    unfold VaSlotsRel at hva
    cases hbw : o.vaSlots.brkWin with
    | none => trivial
    | some z =>
      rw [hbw] at hva
      cases z with
      | excl _ => trivial
      | invalid => exact hva
  · cases hsa_opt : o.sigActions with
    | none => trivial
    | some z =>
      rw [hsa_opt] at hsa
      cases z with
      | excl _ => trivial
      | invalid => exact hsa
  · cases hs : o.sigAltStack with
    | none => trivial
    | some z =>
      rw [hs] at hsas
      cases z with
      | excl _ => trivial
      | invalid => exact hsas
  · cases hor : o.oracle with
    | none => trivial
    | some p =>
      rw [hor] at horacle
      rcases p with ⟨dq, ag⟩
      rw [horacle.2]
      exact (Iris.CMRA.valid_iff_validN' 0).mpr ⟨horacle.1.validN, Iris.Agree.toAgree_validN⟩
  · cases hoi : o.oracleIdx with
    | none => trivial
    | some z =>
      rw [hoi] at horacleIdx
      cases z with
      | excl _ => trivial
      | invalid => exact horacleIdx
  · cases hsm_opt : o.sigMask with
    | none => trivial
    | some z =>
      rw [hsm_opt] at hsm
      cases z with
      | excl _ => trivial
      | invalid => exact hsm
  · cases hsp_opt : o.sigPending with
    | none => trivial
    | some z =>
      rw [hsp_opt] at hsp
      cases z with
      | excl _ => trivial
      | invalid => exact hsp

theorem exclOptRel_mono_left {α : Type} {P : α → Prop}
    {o1 o2 : Option (Iris.Excl (DiscreteVal α))} :
    ExclOptRel P (o1 • o2) → ExclOptRel P o1 := by
  cases o1 with
  | none => intro _; trivial
  | some z1 =>
    cases z1 with
    | excl v =>
      rcases v with ⟨v⟩
      cases o2 with
      | none => exact id
      | some z2 => cases z2 <;> exact False.elim
    | invalid =>
      cases o2 with
      | none => exact id
      | some z2 => cases z2 <;> exact id

theorem dfracAgreeOptRel_mono_left {α : Type} {target : α}
    {o1 o2 : Option (Iris.DFrac × Iris.Agree (DiscreteVal α))} :
    DfracAgreeOptRel target (o1 • o2) → DfracAgreeOptRel target o1 := by
  cases o1 with
  | none => intro _; trivial
  | some p1 =>
    rcases p1 with ⟨dq1, ag1⟩
    cases o2 with
    | none => exact id
    | some p2 =>
      rcases p2 with ⟨dq2, ag2⟩
      intro h
      exact ⟨Iris.CMRA.valid_op_left h.1, agree_eq_of_op_eq_toAgree h.2⟩

private theorem split_vma_entries :
    ∀ (entries : List (BitVec 64 × Nat)) (t1 t2 : BitVec 64 → Nat → Nat),
      (∀ addr sz, entries.count (addr, sz) = t1 addr sz + t2 addr sz) →
      ∃ e1 e2 : List (BitVec 64 × Nat),
        (∀ addr sz, e1.count (addr, sz) = t1 addr sz) ∧
        entries.length = e1.length + e2.length ∧
        (∀ x, x ∈ e1 → x ∈ entries) ∧
        (∀ x, x ∈ e2 → x ∈ entries) ∧
        (∀ x, x ∈ entries → x ∈ e1 ∨ x ∈ e2)
  | [], t1, t2, hcnt => by
    refine ⟨[], [], fun addr sz => ?_, rfl, fun _ h => h, fun _ h => h, (fun _ h => nomatch h)⟩
    have hc := hcnt addr sz
    rw [List.count_nil] at hc ⊢
    omega
  | (a0, s0) :: es, t1, t2, hcnt => by
    have h0 := hcnt a0 s0
    rw [List.count_cons_self] at h0
    by_cases hpos : 0 < t1 a0 s0
    · let t1' : BitVec 64 → Nat → Nat := fun a s =>
        if a == a0 && s == s0 then t1 a s - 1 else t1 a s
      obtain ⟨e1, e2, he1_cnt, hlen, hsub1, hsub2, hcov⟩ := split_vma_entries es t1' t2 (fun addr sz => by
        have hc := hcnt addr sz
        by_cases heq : (a0, s0) = (addr, sz)
        · rcases Prod.mk.inj heq with ⟨rfl, rfl⟩
          rw [List.count_cons_self] at hc
          dsimp only [t1']
          simp only [beq_self_eq_true, Bool.and_self, ↓reduceIte]
          omega
        · rw [List.count_cons_of_ne heq] at hc
          have hneq : (addr == a0 && sz == s0) = false := by
            cases ha : addr == a0 <;> cases hs : sz == s0 <;> simp_all [beq_iff_eq]
          dsimp only [t1']
          rw [hneq]
          simpa using hc)
      refine ⟨(a0, s0) :: e1, e2, fun addr sz => ?_, by simp [hlen]; omega,
        fun x hx => ?_, fun x hx => List.mem_cons_of_mem _ (hsub2 x hx), fun x hx => ?_⟩
      · by_cases heq : (a0, s0) = (addr, sz)
        · rcases Prod.mk.inj heq with ⟨rfl, rfl⟩
          rw [List.count_cons_self, he1_cnt]
          dsimp only [t1']
          simp only [beq_self_eq_true, Bool.and_self, ↓reduceIte]
          omega
        · rw [List.count_cons_of_ne heq, he1_cnt]
          have hneq : (addr == a0 && sz == s0) = false := by
            cases ha : addr == a0 <;> cases hs : sz == s0 <;> simp_all [beq_iff_eq]
          dsimp only [t1']
          simp [hneq]
      · rcases List.mem_cons.mp hx with rfl | hx'
        · exact List.mem_cons_self
        · exact List.mem_cons_of_mem _ (hsub1 x hx')
      · rcases List.mem_cons.mp hx with rfl | hx'
        · exact Or.inl List.mem_cons_self
        · rcases hcov x hx' with h1 | h2
          · exact Or.inl (List.mem_cons_of_mem _ h1)
          · exact Or.inr h2
    · have ht1_zero : t1 a0 s0 = 0 := by omega
      have hpos2 : 0 < t2 a0 s0 := by omega
      let t2' : BitVec 64 → Nat → Nat := fun a s =>
        if a == a0 && s == s0 then t2 a s - 1 else t2 a s
      obtain ⟨e1, e2, he1_cnt, hlen, hsub1, hsub2, hcov⟩ := split_vma_entries es t1 t2' (fun addr sz => by
        have hc := hcnt addr sz
        by_cases heq : (a0, s0) = (addr, sz)
        · rcases Prod.mk.inj heq with ⟨rfl, rfl⟩
          rw [List.count_cons_self] at hc
          dsimp only [t2']
          simp only [beq_self_eq_true, Bool.and_self, ↓reduceIte]
          omega
        · rw [List.count_cons_of_ne heq] at hc
          have hneq : (addr == a0 && sz == s0) = false := by
            cases ha : addr == a0 <;> cases hs : sz == s0 <;> simp_all [beq_iff_eq]
          dsimp only [t2']
          rw [hneq]
          simpa using hc)
      refine ⟨e1, (a0, s0) :: e2, he1_cnt, by simp [hlen]; omega,
        fun x hx => List.mem_cons_of_mem _ (hsub1 x hx),
        fun x hx => ?_, fun x hx => ?_⟩
      · rcases List.mem_cons.mp hx with rfl | hx'
        · exact List.mem_cons_self
        · exact List.mem_cons_of_mem _ (hsub2 x hx')
      · rcases List.mem_cons.mp hx with rfl | hx'
        · exact Or.inr List.mem_cons_self
        · rcases hcov x hx' with h1 | h2
          · exact Or.inl h1
          · exact Or.inr (List.mem_cons_of_mem _ h2)

private theorem obsSlotCost_sum_of_le (g : VaGranularity) :
    ∀ (l : List (Nat × Nat)), (∀ e ∈ l, e.2 ≤ g.maxVmaBytes) →
      (l.map (fun e => vaObsSlotCost g e.2)).sum = 2 * l.length
  | [], _ => rfl
  | e :: es, hle => by
    have he := hle e List.mem_cons_self
    have ih := obsSlotCost_sum_of_le g es (fun x hx => hle x (List.mem_cons_of_mem _ hx))
    have hc : vaObsSlotCost g e.2 = 2 := by simp [vaObsSlotCost, he]
    simp only [List.map_cons, List.sum_cons, List.length_cons, hc, ih]
    omega

theorem vaPoolRelAt_mono_left {g : VaGranularity} {m : Memory} {p1 p2 : VaPool}
    (hr : VaPoolRelAt g m (VaPool.add p1 p2)) : VaPoolRelAt g m p1 := by
  rcases hr with hemp | ⟨entries, obstacles, stackLo, stackSize, hst, hcnt, hbnd, hunmap, hobs, hbud⟩
  · exact Or.inl (VaPool.empty_of_add hemp).1
  · obtain ⟨e1, e2, he1_cnt, helen, hsub1, hsub2, hcov⟩ :=
      split_vma_entries entries p1.tokens p2.tokens hcnt
    let e2Obs : List (Nat × Nat) := e2.map (fun e => (e.1.toNat, e.2))
    have he2_le : ∀ e ∈ e2Obs, e.2 ≤ g.maxVmaBytes := by
      intro e he
      obtain ⟨x, hx, rfl⟩ := List.mem_map.mp he
      exact (hbnd x (hsub2 x hx)).1
    have he2_cost : (e2Obs.map (fun e => vaObsSlotCost g e.2)).sum = 2 * e2.length := by
      rw [obsSlotCost_sum_of_le g e2Obs he2_le, List.length_map]
    refine Or.inr ⟨e1, e2Obs ++ obstacles, stackLo, stackSize, hst, he1_cnt,
      fun e he => hbnd e (hsub1 e he), ?_, ?_, ?_⟩
    · intro a hlo hhi hs hout1 hout_obs
      refine hunmap a hlo hhi hs (fun e he => ?_) (fun e he => hout_obs e (List.mem_append_right _ he))
      rcases hcov e he with h1 | h2
      · exact hout1 e h1
      · exact hout_obs (e.1.toNat, e.2) (List.mem_append_left _ (List.mem_map.mpr ⟨e, h2, rfl⟩))
    · intro e he
      rcases List.mem_append.mp he with h2 | ho
      · exact Or.inl (he2_le e h2)
      · exact hobs e ho
    · have hv_op : (VaPool.add p1 p2).val = p1.val + p2.val := rfl
      rw [List.map_append, List.sum_append, he2_cost]
      omega

theorem vaSlotsRel_mono_left {m : Memory} {va1 va2 : VaAccount}
    (hr : VaSlotsRel m (va1 • va2)) : VaSlotsRel m va1 := by
  have hbw_op : (va1 • va2).brkWin = va1.brkWin • va2.brkWin := rfl
  unfold VaSlotsRel at hr ⊢
  rw [hbw_op] at hr
  cases hbw1 : va1.brkWin with
  | none =>
    rw [hbw1] at hr
    cases hbw2 : va2.brkWin with
    | none =>
      rw [hbw2] at hr
      obtain ⟨g, hemp, hrg⟩ := hr
      refine ⟨g, fun g' hne => ?_, ?_⟩
      · have he := hemp g' hne
        rw [VaAccount.pool_op] at he
        exact (VaPool.empty_of_add he).1
      · rw [VaAccount.pool_op] at hrg
        exact vaPoolRelAt_mono_left hrg
    | some z2 =>
      rw [hbw2] at hr
      cases z2 with
      | invalid => exact False.elim hr
      | excl p =>
        rcases p with ⟨⟨_, _⟩⟩
        obtain ⟨he_all, _⟩ := hr
        have he64 := he_all .gib64
        rw [VaAccount.pool_op] at he64
        obtain ⟨hv64, ht64⟩ := (VaPool.empty_of_add he64).1
        refine ⟨.gib64, fun g' _ => ?_, Or.inl ⟨hv64, ht64⟩⟩
        have heg := he_all g'
        rw [VaAccount.pool_op] at heg
        exact (VaPool.empty_of_add heg).1
  | some z1 =>
    rw [hbw1] at hr
    cases z1 with
    | invalid =>
      cases hbw2 : va2.brkWin <;> (rw [hbw2] at hr; exact False.elim hr)
    | excl p =>
      rcases p with ⟨⟨lo, hi⟩⟩
      cases hbw2 : va2.brkWin with
      | some _ => rw [hbw2] at hr; exact False.elim hr
      | none =>
        rw [hbw2] at hr
        obtain ⟨he_all, hlo, hhi, hun⟩ := hr
        refine ⟨fun g => ?_, hlo, hhi, hun⟩
        have heg := he_all g
        rw [VaAccount.pool_op] at heg
        exact (VaPool.empty_of_add heg).1

theorem machineRelProp_mono {s : State} {b1 b2 : MachineFrag}
    (hrel : MachineRelProp s b1) (hinc : b2 ≼ b1) : MachineRelProp s b2 := by
  rcases hinc with ⟨bf, rfl⟩
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout,
                    hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx, hsm, hsp⟩
  simp only [MachineFrag.op_regs, MachineFrag.op_tpidr, MachineFrag.op_dataMem,
    MachineFrag.op_codeMem, MachineFrag.op_anonMem, MachineFrag.op_brk,
    MachineFrag.op_physBudget, MachineFrag.op_fds, MachineFrag.op_fdCredit,
    MachineFrag.op_stdin, MachineFrag.op_stdout, MachineFrag.op_stderr,
    MachineFrag.op_fsEntries, MachineFrag.op_vaSlots, MachineFrag.op_sigActions,
    MachineFrag.op_sigAltStack, MachineFrag.op_exclBound, MachineFrag.op_oracle,
    MachineFrag.op_oracleIdx, MachineFrag.op_sigMask, MachineFrag.op_sigPending] at *
  refine ⟨exclOptRel_mono_left hregs,
          dfracAgreeOptRel_mono_left htpidr,
          ?_, ?_, ?_,
          exclOptRel_mono_left hbrk,
          ?_, ?_, ?_,
          exclOptRel_mono_left hstdin,
          exclOptRel_mono_left hstdout,
          exclOptRel_mono_left hstderr,
          dfracAgreeOptRel_mono_left hfs,
          ?_,
          exclOptRel_mono_left hsa,
          exclOptRel_mono_left hsas,
          ?_,
          dfracAgreeOptRel_mono_left horacle,
          exclOptRel_mono_left horacleIdx,
          exclOptRel_mono_left hsm,
          exclOptRel_mono_left hsp⟩
  · intro a c hc
    have hcomb : (b2.dataMem • bf.dataMem) a = b2.dataMem a • bf.dataMem a := rfl
    cases hbfa : bf.dataMem a with
    | none =>
      rw [hc, hbfa] at hcomb
      exact hdata a c hcomb
    | some c2 =>
      rw [hc, hbfa] at hcomb
      exact dataCellRel_mono_left (hdata a (c • c2) hcomb)
  · intro a ag hc
    have hcomb : (b2.codeMem • bf.codeMem) a = b2.codeMem a • bf.codeMem a := rfl
    cases hbfa : bf.codeMem a with
    | none =>
      rw [hc, hbfa] at hcomb
      exact hcode a ag hcomb
    | some ag2 =>
      rw [hc, hbfa] at hcomb
      obtain ⟨b, hag, hperm, hnlf, hr8⟩ := hcode a (ag • ag2) hcomb
      exact ⟨b, agree_eq_of_op_eq_toAgree hag, hperm, hnlf, hr8⟩
  · intro a ag hc
    have hcomb : (b2.anonMem • bf.anonMem) a = b2.anonMem a • bf.anonMem a := rfl
    cases hbfa : bf.anonMem a with
    | none =>
      rw [hc, hbfa] at hcomb
      exact hanon a ag hcomb
    | some ag2 =>
      rw [hc, hbfa] at hcomb
      obtain ⟨hag, han⟩ := hanon a (ag • ag2) hcomb
      exact ⟨agree_eq_of_op_eq_toAgree hag, han⟩
  · have hp : (b2.physBudget • bf.physBudget).val = b2.physBudget.val + bf.physBudget.val := rfl
    omega
  · intro fd x hfd
    have hcomb : (b2.fds • bf.fds) fd = b2.fds fd • bf.fds fd := rfl
    cases hbffd : bf.fds fd with
    | none =>
      rw [hfd, hbffd] at hcomb
      exact hfds fd x hcomb
    | some z =>
      rw [hfd, hbffd] at hcomb
      obtain ⟨hne, hdq, entry, hag, hsfd⟩ := hfds fd (x • z) hcomb
      exact ⟨hne, Iris.CMRA.valid_op_left hdq, entry, agree_eq_of_op_eq_toAgree hag, hsfd⟩
  · have hc : (b2.fdCredit • bf.fdCredit).val = b2.fdCredit.val + bf.fdCredit.val := rfl
    omega
  · exact vaSlotsRel_mono_left hva
  · intro k hk
    have hcomb : (b2.exclBound • bf.exclBound).bound = ExclBound.opOpt b2.exclBound.bound bf.exclBound.bound := rfl
    cases hbfx : bf.exclBound.bound with
    | none =>
      rw [hk, hbfx] at hcomb
      exact hexcl k hcomb
    | some k2 =>
      rw [hk, hbfx] at hcomb
      have hmin := hexcl (Nat.min k k2) hcomb
      exact Nat.le_trans hmin (Nat.min_le_left k k2)

instance instIsViewRelMachine : IsViewRel MachineViewRel where
  mono {_ a1 b1 _ a2 b2} hrel ha hb _ := by
    have ha_eq : a1 = a2 := ha
    subst ha_eq
    rcases hb with ⟨bf, hbf⟩
    have hbf_eq : b1 = b2 • bf := Iris.OFE.Discrete.discrete_0 (hbf.le (Nat.zero_le _))
    exact ⟨hrel.1, hrel.2.1, machineRelProp_mono hrel.2.2 ⟨bf, hbf_eq⟩⟩
  rel_validN _ a b hrel := (machineRelProp_valid (s := a.val) hrel.2.2).validN
  rel_unit _ := by
    refine ⟨⟨{ os := {} }⟩, ?_⟩
    show UserVaMapped ({ os := {} } : State).mem ∧ SigStateInv ({ os := {} } : State) ∧ MachineRelProp ({ os := {} } : State) ({} : MachineFrag)
    refine And.intro (fun _ ha => nomatch ha) (And.intro ⟨rfl, rfl⟩ ?_)
    show MachineRelProp ({ os := {} } : State) ({} : MachineFrag)
    exact ⟨trivial, trivial,
      (fun _ _ h => nomatch h),
      (fun _ _ h => nomatch h),
      (fun _ _ h => nomatch h),
      trivial, Nat.zero_le _,
      (fun _ _ h => nomatch h),
      Nat.zero_le _,
      trivial, trivial, trivial, trivial,
      vaSlotsRel_unit ({ os := {} } : State).mem,
      trivial,
      trivial,
      (fun _ h => nomatch h),
      trivial,
      trivial,
      trivial,
      trivial⟩

instance instIsViewRelDiscreteMachine : IsViewRelDiscrete MachineViewRel where
  discrete _ _ _ h := h

/-- Authoritative-fragment machine camera. -/
abbrev MachineUR : Type := View MachineViewRel

/-- Predicate on the execution trace so far (`List State`) and the current `State` for
    excused non-exit stops. -/
abbrev StopPred : Type := List State → State → Prop

/-- Fragment carrier for `StopTraceUR`:
    - `fst`: persistent agreement on the active `StopPred`
    - `snd`: persistent pointwise agreement on visited states `tr[idx]? = some st` -/
abbrev StopTraceFragUR : Type :=
  Option (Iris.Agree (DiscreteVal StopPred)) ×
    (Nat → Option (Iris.Agree (DiscreteVal State)))

private theorem optAgree_dist0_mono {α : Type}
    {m1 m2 mf : Option (Iris.Agree (DiscreteVal α))} {v : α}
    (h1 : ∀ ag1, m1 = some ag1 → Iris.OFE.Dist 0 ag1 (Iris.toAgree (DiscreteVal.mk v)))
    (hinc : Iris.OFE.Dist 0 m1 (m2 • mf)) :
    ∀ ag2, m2 = some ag2 → Iris.OFE.Dist 0 ag2 (Iris.toAgree (DiscreteVal.mk v)) := by
  intro ag2 hm2
  subst hm2
  cases mf with
  | none =>
    cases hm1 : m1 with
    | none =>
      rw [hm1] at hinc
      exact nomatch hinc
    | some ag1 =>
      have h1_ag := h1 ag1 hm1
      rw [hm1] at hinc
      have hag1 : Iris.OFE.Dist 0 ag1 ag2 := hinc
      exact hag1.symm.trans h1_ag
  | some agf =>
    cases hm1 : m1 with
    | none =>
      rw [hm1] at hinc
      exact nomatch hinc
    | some ag1 =>
      have h1_ag := h1 ag1 hm1
      rw [hm1] at hinc
      have hinc' : Iris.OFE.Dist 0 ag1 (ag2 • agf) := hinc
      have hop : Iris.OFE.Dist 0 (ag2 • agf) (Iris.toAgree (DiscreteVal.mk v)) :=
        hinc'.symm.trans h1_ag
      have hop_eq : ag2 • agf = Iris.toAgree (DiscreteVal.mk v) :=
        Iris.OFE.Discrete.discrete_0 hop
      rw [agree_eq_of_op_eq_toAgree hop_eq]

private theorem optAgree_validN_of_dist0 {α : Type} {n : Nat}
    {m : Option (Iris.Agree (DiscreteVal α))} {v : α}
    (h : ∀ ag, m = some ag → Iris.OFE.Dist 0 ag (Iris.toAgree (DiscreteVal.mk v))) :
    ✓{n} m := by
  cases hm : m with
  | none => trivial
  | some ag =>
    have heq : ag = Iris.toAgree (DiscreteVal.mk v) :=
      Iris.OFE.Discrete.discrete_0 (h ag hm)
    rw [heq]
    exact Iris.Agree.toAgree_validN (n := n) (a := DiscreteVal.mk v)

/-- View relation tying `(onStop, tr)` to stop-predicate and trace-index agreements. -/
def StopTraceViewRel :
    ViewRel (DiscreteVal (StopPred × List State)) StopTraceFragUR :=
  fun _ auth frag =>
    (∀ ag, frag.1 = some ag →
      Iris.OFE.Dist 0 ag (Iris.toAgree ⟨auth.val.1⟩)) ∧
    (∀ idx ag, frag.2 idx = some ag →
      ∃ st : State, Iris.OFE.Dist 0 ag (Iris.toAgree ⟨st⟩) ∧ auth.val.2[idx]? = some st)

/-- `IsViewRel` instance for `StopTraceViewRel`. -/
instance instIsViewRelStopTrace : IsViewRel StopTraceViewRel where
  mono {_ a1 b1 n2 a2 b2} hrel ha hb _ := by
    have ha_eq : a1 = a2 := ha
    subst ha_eq
    rcases hb with ⟨bf, hbf⟩
    have hbf0 : Iris.OFE.Dist 0 b1 (b2 • bf) := hbf.le (Nat.zero_le n2)
    refine ⟨optAgree_dist0_mono hrel.1 hbf0.1, ?_⟩
    intro idx ag2 hb2
    have hidx0 : Iris.OFE.Dist 0 (b1.2 idx) (b2.2 idx • bf.2 idx) := hbf0.2 idx
    cases hbf_idx : bf.2 idx with
    | none =>
      rw [hbf_idx] at hidx0
      cases hb1_idx : b1.2 idx with
      | none =>
        rw [hb1_idx, hb2] at hidx0
        exact nomatch hidx0
      | some ag1 =>
        obtain ⟨st, hst_ag, hst_get⟩ := hrel.2 idx ag1 hb1_idx
        rw [hb1_idx, hb2] at hidx0
        have hag : Iris.OFE.Dist 0 ag1 ag2 := hidx0
        exact ⟨st, hag.symm.trans hst_ag, hst_get⟩
    | some agf =>
      rw [hbf_idx] at hidx0
      cases hb1_idx : b1.2 idx with
      | none =>
        rw [hb1_idx, hb2] at hidx0
        exact nomatch hidx0
      | some ag1 =>
        obtain ⟨st, hst_ag, hst_get⟩ := hrel.2 idx ag1 hb1_idx
        refine ⟨st, ?_, hst_get⟩
        exact optAgree_dist0_mono (m1 := some ag1) (m2 := b2.2 idx) (mf := some agf)
          (fun _ h => by injection h with h'; subst h'; exact hst_ag)
          (by simpa [hb1_idx] using hidx0) ag2 hb2
  rel_validN n a b hrel := by
    refine ⟨optAgree_validN_of_dist0 hrel.1, fun idx => ?_⟩
    cases hb : b.2 idx with
    | none => trivial
    | some ag =>
      obtain ⟨st, hst, _⟩ := hrel.2 idx ag hb
      exact optAgree_validN_of_dist0 (m := some ag) (v := st)
        (fun _ h => by injection h with h'; subst h'; exact hst)
  rel_unit n := by
    refine Exists.intro (DiscreteVal.mk (fun _ _ => False, ([] : List State))) ?_
    exact And.intro (fun _ h => nomatch h) (fun _ _ h => nomatch h)

/-- Discrete `IsViewRelDiscrete` instance for `StopTraceViewRel`. -/
instance instIsViewRelDiscreteStopTrace : IsViewRelDiscrete StopTraceViewRel where
  discrete _ _ _ h := h

/-- Authoritative-fragment stop-predicate and trace-history camera. -/
abbrev StopTraceUR : Type := View StopTraceViewRel

/-- Full separation-logic world camera (`MachineUR × (StopTraceUR × GhostUR)`). -/
abbrev WorldUR : Type := MachineUR × (StopTraceUR × GhostUR)

/-- Strip the `StopTraceUR` component of a `WorldUR` element to `unit`. -/
def stripStop (w : WorldUR) : WorldUR :=
  (w.1, (Iris.UCMRA.unit, w.2.2))

/-- Authoritative `MachineUR` element for concrete state `s`. -/
def authState (s : State) : MachineUR :=
  ●V (DiscreteVal.mk s)

/-- Authoritative `StopTraceUR` element for `(onStop, tr)`. -/
def authStopTrace (onStop : StopPred) (tr : List State) : StopTraceUR :=
  ●V (DiscreteVal.mk (onStop, tr))

/-- Persistent `StopTraceUR` fragment fixing the active `StopPred`. -/
def fragStopTrace (onStop : StopPred) : StopTraceUR :=
  ◯V (some (Iris.toAgree ⟨onStop⟩), fun _ => none)

/-- Persistent `StopTraceUR` fragment fixing a state-only excused-stop predicate. -/
def fragStopAllowed (onStop : State → Prop) : StopTraceUR :=
  fragStopTrace (fun _ s => onStop s)

/-- Persistent `StopTraceUR` fragment witnessing `tr[idx]? = some st`. -/
def fragTraceAt (idx : Nat) (st : State) : StopTraceUR :=
  ◯V (none, fun k => if k == idx then some (Iris.toAgree ⟨st⟩) else none)

/-- Embed a `MachineFrag` into `WorldUR` (`(◯V f, unit)`). -/
def machineFragWorld (f : MachineFrag) : WorldUR :=
  (◯V f, Iris.UCMRA.unit)

/-- Embed a `StopTraceUR` element into `WorldUR` (`(unit, (x, unit))`). -/
def stopTraceWorld (x : StopTraceUR) : WorldUR :=
  (Iris.UCMRA.unit, (x, Iris.UCMRA.unit))

/-- Embed a `GhostUR` element into `WorldUR` (`(unit, (unit, g))`). -/
def ghostWorld (g : GhostUR) : WorldUR :=
  (Iris.UCMRA.unit, (Iris.UCMRA.unit, g))

/-- Authoritative machine state interpretation `●V ⟨s⟩` in `UPred WorldUR`. -/
def StateInterp (s : State) : Iris.UPred WorldUR :=
  UPred.ownM (authState s, Iris.UCMRA.unit)

/-- Authoritative stop-predicate and trace-history interpretation in `UPred WorldUR`. -/
def StopTraceInterp (onStop : StopPred) (tr : List State) : Iris.UPred WorldUR :=
  UPred.ownM (stopTraceWorld (authStopTrace onStop tr))

/-- Own persistent agreement on `onStop : StopPred` in `UPred WorldUR`. -/
def ownStopTrace (onStop : StopPred) : Iris.UPred WorldUR :=
  UPred.ownM (stopTraceWorld (fragStopTrace onStop))

/-- Own persistent agreement on a state-only stop predicate `onStop : State → Prop`. -/
def ownStopAllowed (onStop : State → Prop) : Iris.UPred WorldUR :=
  ownStopTrace (fun _ s => onStop s)

/-- Own persistent agreement that visited state `idx` equals `st` (`tr[idx]? = some st`). -/
def ownTraceAt (idx : Nat) (st : State) : Iris.UPred WorldUR :=
  UPred.ownM (stopTraceWorld (fragTraceAt idx st))

/-- Own a `MachineFrag` in `UPred WorldUR`. -/
def ownFrag (f : MachineFrag) : Iris.UPred WorldUR :=
  UPred.ownM (machineFragWorld f)

/-- Own a single ghost slot `(s, γ, x)` in `UPred WorldUR`. -/
def ownGhostSlot (s : GhostSchemaRaw) (γ : Nat) (x : GhostSlotCMRA s) : Iris.UPred WorldUR :=
  UPred.ownM (ghostWorld (ghostSingleton s γ x))

theorem machineFragWorld_unit : machineFragWorld ({} : MachineFrag) = Iris.UCMRA.unit :=
  Prod.ext rfl rfl

theorem machineFragWorld_op (f1 f2 : MachineFrag) :
    machineFragWorld (f1 • f2) = machineFragWorld f1 • machineFragWorld f2 := by
  refine Prod.ext ?_ (Iris.UCMRA.unit_left_id.symm)
  rfl

theorem ownFrag_unit : ownFrag ({} : MachineFrag) = iprop(emp) := by
  rw [ownFrag, machineFragWorld_unit]
  exact UPred.ownM_unit'.to_eq.trans Iris.BI.true_emp.to_eq

theorem ownFrag_op (f1 f2 : MachineFrag) :
    ownFrag (f1 • f2) = iprop(ownFrag f1 ∗ ownFrag f2) := by
  rw [ownFrag, machineFragWorld_op]
  exact (UPred.ownM_op _ _).to_eq

/-! ## Raw CPU & Linux Fragment Constructors -/

/-- Universal CPU fragment owning architectural registers `rb`. -/
def cpuFragRegs (rb : MachineRegs) : CpuFrag :=
  { regs := some (.excl ⟨rb⟩) }

/-- Universal CPU fragment owning `TPIDR_EL0` with share `dq`. -/
def cpuFragTpidr (dq : Iris.DFrac) (tp : BitVec 64) : CpuFrag :=
  { tpidr := some (dq, Iris.toAgree ⟨tp⟩) }

/-- Universal `O(1)` range `CpuFrag` for initialized data bytes `[addr, addr + bs.length)`. -/
def cpuFragPtsTo (addr : BitVec 64) (dq : Iris.DFrac) (bs : List (BitVec 8)) : CpuFrag :=
  { dataMem := fun a =>
      if bs.length ≤ 2 ^ 64 then
        if hIdx : (a - addr).toNat < bs.length then
          some (.inr (dq, Iris.toAgree ⟨bs[(a - addr).toNat]'hIdx⟩))
        else
          none
      else
        if a == 0#64 then some (.inr (.discard, badAgreeByte)) else none }

/-- Universal `O(1)` range `CpuFrag` for uninitialized writable data bytes. -/
def cpuFragPtsToUninit (addr : BitVec 64) (len : Nat) : CpuFrag :=
  { dataMem := fun a =>
      if len ≤ 2 ^ 64 then
        if (a - addr).toNat < len then
          some (.inl (.excl ⟨.uninit⟩))
        else
          none
      else
        if a == 0#64 then some .invalid else none }

/-- Universal `O(1)` range `CpuFrag` for `PROT_NONE` reserved bytes. -/
def cpuFragProtNone (addr : BitVec 64) (len : Nat) : CpuFrag :=
  { dataMem := fun a =>
      if len ≤ 2 ^ 64 then
        if (a - addr).toNat < len then
          some (.inl (.excl ⟨.protNone⟩))
        else
          none
      else
        if a == 0#64 then some .invalid else none }

/-- Universal `O(1)` range `CpuFrag` for lazy-free writable bytes. -/
def cpuFragLazyFree (addr : BitVec 64) (len : Nat) : CpuFrag :=
  { dataMem := fun a =>
      if len ≤ 2 ^ 64 then
        if (a - addr).toNat < len then
          some (.inl (.excl ⟨.lazyFree⟩))
        else
          none
      else
        if a == 0#64 then some .invalid else none }

/-- Universal `O(1)` range `CpuFrag` for frozen read-execute code bytes. -/
def cpuFragCodeAt (addr : BitVec 64) (bs : List (BitVec 8)) : CpuFrag :=
  { codeMem := fun a =>
      if bs.length ≤ 2 ^ 64 then
        if hIdx : (a - addr).toNat < bs.length then
          some (Iris.toAgree ⟨bs[(a - addr).toNat]'hIdx⟩)
        else
          none
      else
        if a == 0#64 then some badAgreeByte else none }

/-- Universal `CpuFrag` owning LL/SC failure-count bound `k`. -/
def cpuFragExclFuel (k : Nat) : CpuFrag :=
  { exclBound := ⟨some k⟩ }

def fragRegs (rb : MachineRegs) : MachineFrag :=
  { regs := some (.excl ⟨rb⟩), os := {} }

def fragTpidr (dq : Iris.DFrac) (tp : BitVec 64) : MachineFrag :=
  { tpidr := some (dq, Iris.toAgree ⟨tp⟩), os := {} }

/-- `O(1)` range fragment for `ptsTo addr dq bs`. When `bs.length > 2 ^ 64`, places an invalid
    `CoreId`-preserving cell at `0#64` so over-wrapping slices denote `⌜False⌝`. -/
def fragPtsTo (addr : BitVec 64) (dq : Iris.DFrac) (bs : List (BitVec 8)) : MachineFrag :=
  { dataMem := fun a =>
      if bs.length ≤ 2 ^ 64 then
        if hIdx : (a - addr).toNat < bs.length then
          some (.inr (dq, Iris.toAgree ⟨bs[(a - addr).toNat]'hIdx⟩))
        else
          none
      else
        if a == 0#64 then some (.inr (.discard, badAgreeByte)) else none
    os := {} }

/-- `O(1)` range fragment for `ptsToUninit addr len`. -/
def fragPtsToUninit (addr : BitVec 64) (len : Nat) : MachineFrag :=
  { dataMem := fun a =>
      if len ≤ 2 ^ 64 then
        if (a - addr).toNat < len then
          some (.inl (.excl ⟨.uninit⟩))
        else
          none
      else
        if a == 0#64 then some .invalid else none
    os := {} }

/-- `O(1)` range fragment for `protNoneRange addr len`. -/
def fragProtNone (addr : BitVec 64) (len : Nat) : MachineFrag :=
  { dataMem := fun a =>
      if len ≤ 2 ^ 64 then
        if (a - addr).toNat < len then
          some (.inl (.excl ⟨.protNone⟩))
        else
          none
      else
        if a == 0#64 then some .invalid else none
    os := {} }

/-- `O(1)` range fragment for `ptsToLazyFree addr len` (`MADV_FREE` writable memory). -/
def fragLazyFree (addr : BitVec 64) (len : Nat) : MachineFrag :=
  { dataMem := fun a =>
      if len ≤ 2 ^ 64 then
        if (a - addr).toNat < len then
          some (.inl (.excl ⟨.lazyFree⟩))
        else
          none
      else
        if a == 0#64 then some .invalid else none
    os := {} }

/-- `O(1)` range fragment for `codeAt addr bs`. -/
def fragCodeAt (addr : BitVec 64) (bs : List (BitVec 8)) : MachineFrag :=
  { codeMem := fun a =>
      if bs.length ≤ 2 ^ 64 then
        if hIdx : (a - addr).toNat < bs.length then
          some (Iris.toAgree ⟨bs[(a - addr).toNat]'hIdx⟩)
        else
          none
      else
        if a == 0#64 then some badAgreeByte else none
    os := {} }

def badAgreeAnon : Iris.Agree (DiscreteVal Bool) :=
  (Iris.toAgree (DiscreteVal.mk false) : Iris.Agree (DiscreteVal Bool)) •
  (Iris.toAgree (DiscreteVal.mk true) : Iris.Agree (DiscreteVal Bool))

/-- `O(1)` range fragment for `anonRange addr len`. -/
def fragAnonRange (addr : BitVec 64) (len : Nat) : MachineFrag :=
  { os := { anonMem := fun a =>
      if len ≤ 2 ^ 64 then
        if (a - addr).toNat < len then
          some (Iris.toAgree (DiscreteVal.mk true))
        else
          none
      else
        if a == 0#64 then some badAgreeAnon else none } }

def fragBrk (brkStart brk : BitVec 64) : MachineFrag :=
  { os := { brk := some (.excl ⟨(brkStart, brk)⟩) } }

/-- Exclusive unmapped virtual-address interval `[lo, hi) ⊆ [0, USER_VA_LIMIT)` reserved for
    deterministic `SYS_brk` growth (mutually exclusive with `vaSlots` / `vmaToken`). -/
def fragBrkUnmapped (lo hi : Nat) : MachineFrag :=
  { os := { vaSlots := { brkWin := some (.excl ⟨(lo, hi)⟩) } } }

def fragPhysMem (bytes : Nat) : MachineFrag :=
  { os := { physBudget := ⟨bytes⟩ } }

def fragVaSlotsAt (g : VaGranularity) (k : Nat) : MachineFrag :=
  { os := { vaSlots := VaAccount.ofPool g { val := k } } }

abbrev fragVaSlots (k : Nat) : MachineFrag := fragVaSlotsAt .gib64 k

def fragVmaTokenAt (g : VaGranularity) (addr : BitVec 64) (size : Nat) : MachineFrag :=
  let tok : VaPool :=
    { tokens := fun a sz => if (size != 0) && (a == addr && sz == size) then 1 else 0 }
  { os := { vaSlots := VaAccount.ofPool g tok } }

abbrev fragVmaToken (addr : BitVec 64) (size : Nat) : MachineFrag := fragVmaTokenAt .gib64 addr size

def fragSigActions (acts : BitVec 32 → SigAction) : MachineFrag :=
  { os := { sigActions := some (.excl ⟨acts⟩) } }

def fragSigAltStack (sas : SigAltStack) : MachineFrag :=
  { os := { sigAltStack := some (.excl ⟨sas⟩) } }

def fragExclFuel (k : Nat) : MachineFrag :=
  { exclBound := ⟨some k⟩, os := {} }

/-- Invalid `CoreId` element of `Iris.Agree (DiscreteVal FdEntry)`, used when `fdOwn` is invoked on
    `fd = 0#64` (since `fd = 0` belongs exclusively to `stdinStream`). -/
def badAgreeFd : Iris.Agree (DiscreteVal FdEntry) :=
  Iris.toAgree (DiscreteVal.mk (stdioStdinFd 0)) • Iris.toAgree (DiscreteVal.mk stdioOutFd)

theorem badAgreeFd_not_validN : ¬ ✓{0} badAgreeFd := by
  intro hv
  have heq :
      Iris.OFE.Dist 0
        (Iris.toAgree (DiscreteVal.mk (stdioStdinFd 0)) : Iris.Agree (DiscreteVal FdEntry))
        (Iris.toAgree (DiscreteVal.mk stdioOutFd)) :=
    Iris.Agree.op_invN hv
  have hval : (⟨stdioStdinFd 0⟩ : DiscreteVal FdEntry) = ⟨stdioOutFd⟩ := Iris.toAgree.inj heq
  cases hval

def fragFdOwn (fd : BitVec 64) (dq : Iris.DFrac) (entry : FdEntry) : MachineFrag :=
  { os := { fds := fun k =>
      if fd == 0#64 then
        if k == 0#64 then some (.discard, badAgreeFd) else none
      else
        if k == fd then some (dq, Iris.toAgree ⟨entry⟩) else none } }

def fragFdCredit (k : Nat) : MachineFrag :=
  { os := { fdCredit := ⟨k⟩ } }

def fragStdin (bs : List (BitVec 8)) : MachineFrag :=
  { os := { stdin := some (.excl ⟨bs⟩) } }

def fragStdout (bs : List (BitVec 8)) : MachineFrag :=
  { os := { stdout := some (.excl ⟨bs⟩) } }

def fragStderr (bs : List (BitVec 8)) : MachineFrag :=
  { os := { stderr := some (.excl ⟨bs⟩) } }

def fragFsEntries (dq : Iris.DFrac) (entries : FsPath → Option FsEntry) : MachineFrag :=
  { os := { fsEntries := some (dq, Iris.toAgree ⟨entries⟩) } }

def fragOracle (dq : Iris.DFrac) (o : Arm64.Oracle) : MachineFrag :=
  { os := { oracle := some (dq, Iris.toAgree ⟨o⟩) } }

def fragOracleIdx (lb : Nat) : MachineFrag :=
  { os := { oracleIdx := some (.excl ⟨lb⟩) } }

def fragSigMask (mask : BitVec 64) : MachineFrag :=
  { os := { sigMask := some (.excl ⟨mask⟩) } }

def fragSigPending (pend : BitVec 64) : MachineFrag :=
  { os := { sigPending := some (.excl ⟨pend⟩) } }

/-! ## `CoreId` (Persistence) & Frame-Preserving Updates on `WorldUR` -/

theorem coreVal_eq_self_of_fields {f : MachineFrag}
    (h1 : Iris.CMRA.core f.regs = f.regs)
    (h2 : Iris.CMRA.core f.tpidr = f.tpidr)
    (h3 : ∀ a, Iris.CMRA.core (f.dataMem a) = f.dataMem a)
    (h4 : ∀ a, Iris.CMRA.core (f.codeMem a) = f.codeMem a)
    (h5 : ∀ a, Iris.CMRA.core (f.anonMem a) = f.anonMem a)
    (h6 : Iris.CMRA.core f.brk = f.brk)
    (h7 : f.physBudget = ⟨0⟩)
    (h8 : ∀ fd, Iris.CMRA.core (f.fds fd) = f.fds fd)
    (h9 : f.fdCredit = ⟨0⟩)
    (h10 : Iris.CMRA.core f.stdin = f.stdin)
    (h11 : Iris.CMRA.core f.stdout = f.stdout)
    (h12 : Iris.CMRA.core f.stderr = f.stderr)
    (h13 : Iris.CMRA.core f.fsEntries = f.fsEntries)
    (h14 : f.vaSlots = {})
    (h15 : Iris.CMRA.core f.sigActions = f.sigActions)
    (h16 : Iris.CMRA.core f.sigAltStack = f.sigAltStack)
    (h17 : Iris.CMRA.core f.oracle = f.oracle)
    (h18 : Iris.CMRA.core f.oracleIdx = f.oracleIdx)
    (h19 : Iris.CMRA.core f.sigMask = f.sigMask)
    (h20 : Iris.CMRA.core f.sigPending = f.sigPending) :
    Iris.CMRA.CoreId (machineFragWorld f) where
  core_id := by
    refine Iris.Prod.pcore_eq_some.mpr ⟨?_, Iris.UCMRA.pcore_unit⟩
    change some (View.mk none (MachineFrag.coreVal f) : MachineUR) = some (◯V f)
    congr 1
    congr 1
    exact MachineFrag.ext h1 h2 (funext h3) (funext h4) (funext h5) h6
      (by rw [h7]; rfl) (funext h8) (by rw [h9]; rfl) h10 h11 h12 h13
      (by rw [h14]; rfl) h15 h16 rfl h17 h18 h19 h20

theorem coreId_fragCodeAt (addr : BitVec 64) (bs : List (BitVec 8)) :
    Iris.CMRA.CoreId (machineFragWorld (fragCodeAt addr bs)) := by
  refine coreVal_eq_self_of_fields rfl rfl (fun _ => rfl) (fun a => ?_) (fun _ => rfl)
    rfl rfl (fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  cases (fragCodeAt addr bs).codeMem a <;> rfl

theorem coreId_fragPtsTo_discard (addr : BitVec 64) (bs : List (BitVec 8)) :
    Iris.CMRA.CoreId (machineFragWorld (fragPtsTo addr .discard bs)) := by
  refine coreVal_eq_self_of_fields rfl rfl (fun a => ?_) (fun _ => rfl) (fun _ => rfl)
    rfl rfl (fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  simp only [fragPtsTo]
  split
  · split <;> rfl
  · split <;> rfl

theorem coreId_fragTpidr_discard (tp : BitVec 64) :
    Iris.CMRA.CoreId (machineFragWorld (fragTpidr .discard tp)) :=
  coreVal_eq_self_of_fields rfl rfl (fun _ => rfl) (fun _ => rfl) (fun _ => rfl)
    rfl rfl (fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl

theorem coreId_fragFsEntries_discard (entries : FsPath → Option FsEntry) :
    Iris.CMRA.CoreId (machineFragWorld (fragFsEntries .discard entries)) :=
  coreVal_eq_self_of_fields rfl rfl (fun _ => rfl) (fun _ => rfl) (fun _ => rfl)
    rfl rfl (fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl

theorem coreId_fragOracle_discard (o : Arm64.Oracle) :
    Iris.CMRA.CoreId (machineFragWorld (fragOracle .discard o)) :=
  coreVal_eq_self_of_fields rfl rfl (fun _ => rfl) (fun _ => rfl) (fun _ => rfl)
    rfl rfl (fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl

theorem coreId_fragFdOwn_discard (fd : BitVec 64) (entry : FdEntry) :
    Iris.CMRA.CoreId (machineFragWorld (fragFdOwn fd .discard entry)) := by
  refine coreVal_eq_self_of_fields rfl rfl (fun _ => rfl) (fun _ => rfl) (fun _ => rfl)
    rfl rfl (fun k => ?_) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  simp only [fragFdOwn, MachineFragFor.fds]
  split <;> split <;> rfl

theorem coreId_fragExclFuel (k : Nat) :
    Iris.CMRA.CoreId (machineFragWorld (fragExclFuel k)) :=
  coreVal_eq_self_of_fields rfl rfl (fun _ => rfl) (fun _ => rfl) (fun _ => rfl)
    rfl rfl (fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl

theorem coreId_fragAnonRange (addr : BitVec 64) (len : Nat) :
    Iris.CMRA.CoreId (machineFragWorld (fragAnonRange addr len)) := by
  refine coreVal_eq_self_of_fields rfl rfl (fun _ => rfl) (fun _ => rfl) (fun _ => ?_)
    rfl rfl (fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  simp only [fragAnonRange, MachineFragFor.anonMem]
  split <;> split <;> rfl

/-- Lift a `MachineViewRel` fragment update to `UPred WorldUR`. -/
theorem ownFrag_bupd_update {b b' : MachineFrag}
    (hupd : ∀ s bf, MachineRelProp s (b • bf) → MachineRelProp s (b' • bf)) :
    ownFrag b ⊢ |==> ownFrag b' := by
  apply UPred.bupd_ownM_update
  refine Iris.Update.prod _ ?_ Iris.Update.id
  exact View.frag_update fun a _ bf hr => ⟨hr.1, hr.2.1, hupd a.val bf hr.2.2⟩

/-- Lift an authoritative+fragment `MachineViewRel` step update to `UPred WorldUR`. -/
theorem stateInterp_ownFrag_bupd_update {s s' : State} {b b' : MachineFrag}
    (hupd : ∀ bf, MachineRelProp s (b • bf) → MachineRelProp s' (b' • bf))
    (hva : UserVaMapped s.mem → UserVaMapped s'.mem := by intro h; exact h)
    (hsig : SigStateInv s → SigStateInv s' := by
      intro h; exact ⟨by simpa using h.1, by simpa using h.2⟩) :
    iprop(StateInterp s ∗ ownFrag b) ⊢ |==> iprop(StateInterp s' ∗ ownFrag b') := by
  have hop_in :
      iprop(StateInterp s ∗ ownFrag b) =
        UPred.ownM (Iris.CMRA.op (authState s) (◯V b), (Iris.UCMRA.unit : StopTraceUR × GhostUR)) := by
    unfold StateInterp ownFrag machineFragWorld
    rw [← (UPred.ownM_op _ _).to_eq]
    exact congrArg UPred.ownM (Prod.ext rfl Iris.UCMRA.unit_left_id)
  have hop_out :
      iprop(StateInterp s' ∗ ownFrag b') =
        UPred.ownM (Iris.CMRA.op (authState s') (◯V b'), (Iris.UCMRA.unit : StopTraceUR × GhostUR)) := by
    unfold StateInterp ownFrag machineFragWorld
    rw [← (UPred.ownM_op _ _).to_eq]
    exact congrArg UPred.ownM (Prod.ext rfl Iris.UCMRA.unit_left_id)
  rw [hop_in, hop_out]
  apply UPred.bupd_ownM_update
  refine Iris.Update.prod _ ?_ Iris.Update.id
  exact View.auth_one_op_frag_update (R := MachineViewRel) fun _ bf hr =>
    ⟨hva hr.1, hsig hr.2.1, hupd bf hr.2.2⟩

/-- Extract `UserVaMapped s.mem ∧ SigStateInv s ∧ MachineRelProp s b` from
    `StateInterp s ∗ ownFrag b`. -/
theorem stateInterp_ownFrag_rel_va_sig (s : State) (b : MachineFrag) :
    iprop(StateInterp s ∗ ownFrag b) ⊢
      ⌜UserVaMapped s.mem ∧ SigStateInv s ∧ MachineRelProp s b⌝ := by
  have hop :
      iprop(StateInterp s ∗ ownFrag b) =
        UPred.ownM (Iris.CMRA.op (authState s) (◯V b), (Iris.UCMRA.unit : StopTraceUR × GhostUR)) := by
    unfold StateInterp ownFrag machineFragWorld
    rw [← (UPred.ownM_op _ _).to_eq]
    exact congrArg UPred.ownM (Prod.ext rfl Iris.UCMRA.unit_left_id)
  rw [hop]
  intro n x hx
  rcases hx with ⟨z, hz⟩
  have hv0 : ✓{0} ((Iris.CMRA.op (authState s) (◯V b) : MachineUR),
      (Iris.UCMRA.unit : StopTraceUR × GhostUR)) := by
    have hvn : ✓{n} x.val := x.property
    have hinc0 : ((Iris.CMRA.op (authState s) (◯V b),
        (Iris.UCMRA.unit : StopTraceUR × GhostUR)) : WorldUR) ≼{0} x.val :=
      ⟨z, hz.le (Nat.zero_le n)⟩
    exact Iris.CMRA.validN_of_incN hinc0 (Iris.CMRA.validN_of_le (Nat.zero_le n) hvn)
  exact (View.auth_one_op_frag_validN_iff (R := MachineViewRel) (n := 0)).mp hv0.1

/-- Extract `UserVaMapped s.mem ∧ MachineRelProp s b` from `StateInterp s ∗ ownFrag b`. -/
theorem stateInterp_ownFrag_rel_va (s : State) (b : MachineFrag) :
    iprop(StateInterp s ∗ ownFrag b) ⊢ ⌜UserVaMapped s.mem ∧ MachineRelProp s b⌝ :=
  (stateInterp_ownFrag_rel_va_sig s b).trans (Iris.BI.pure_mono fun h => ⟨h.1, h.2.2⟩)

/-- Extract `MachineRelProp s b` from `StateInterp s ∗ ownFrag b`. -/
theorem stateInterp_ownFrag_rel (s : State) (b : MachineFrag) :
    iprop(StateInterp s ∗ ownFrag b) ⊢ ⌜MachineRelProp s b⌝ :=
  (stateInterp_ownFrag_rel_va s b).trans (Iris.BI.pure_mono And.right)

/-- Any `MachineFrag` incompatible with all concrete `Arm64.State`s entails `False`. -/
theorem ownFrag_invalid {b : MachineFrag} (h : ∀ s, ¬ MachineRelProp s b) :
    ownFrag b ⊢ False := by
  apply UPred.ownM_invalid
  rintro ⟨⟨⟨s⟩, hs⟩, _⟩
  exact h s hs.2.2

/-! ## Dynamic Ghost Allocation & Updates in `WorldUR` -/

/-- Allocate a fresh ghost slot `γ : Nat` for any valid `x : GhostSlotCMRA s`. -/
theorem ownGhostSlot_alloc (s : GhostSchemaRaw) (x : GhostSlotCMRA s) (hv : ✓ x) :
    (iprop(emp) : Iris.UPred WorldUR) ⊢ |==> ∃ γ : Nat, ownGhostSlot s γ x := by
  have hemp : (iprop(emp) : Iris.UPred WorldUR) = UPred.ownM Iris.UCMRA.unit :=
    (UPred.ownM_unit'.to_eq.trans Iris.BI.true_emp.to_eq).symm
  rw [hemp]
  have hupdP : (Iris.UCMRA.unit : WorldUR) ~~>:
      fun w => ∃ γ : Nat, w = ghostWorld (ghostSingleton s γ x) := by
    refine Iris.UpdateP.total.mpr fun n wf hwf => ?_
    rcases wf with ⟨mf, sf, gf⟩
    obtain ⟨γ, hfree⟩ := (gf s).exists_fresh
    refine ⟨ghostWorld (ghostSingleton s γ x), ⟨γ, rfl⟩, ?_⟩
    refine ⟨hwf.1, hwf.2.1, fun s' => ?_⟩
    have hgfvalid : ✓{n} ((Iris.UCMRA.unit : GhostUR) • gf) := hwf.2.2
    rw [Iris.UCMRA.unit_left_id] at hgfvalid
    change ✓{n} (ghostSingleton s γ x s' • gf s')
    unfold ghostSingleton
    by_cases hs : s = s'
    · subst hs
      rw [Iris.discreteFunSingleton_self]
      intro k
      change ✓{n} (((Iris.GenMap.singleton γ x).car k) • ((gf s).car k))
      by_cases hk : γ = k
      · subst hk
        rw [Iris.GenMap.singleton_map_in, hfree]
        exact hv.validN
      · rw [Iris.GenMap.singleton_map_none (Ne.symm hk)]
        exact hgfvalid s k
    · rw [Iris.discreteFunSingleton_of_ne _ hs, Iris.UCMRA.unit_left_id]
      exact hgfvalid s'
  refine (UPred.bupd_ownM_updateP _ _ hupdP).trans ?_
  apply Iris.BIUpdate.mono
  refine Iris.BI.exists_elim fun w => ?_
  refine Iris.BI.pure_elim_left fun ⟨γ, hw⟩ => ?_
  subst hw
  exact Iris.BI.exists_intro (Ψ := fun γ' : Nat => ownGhostSlot s γ' x) γ

/-- Lift a slot-level `Update` `x ~~> y` to `ownGhostSlot s γ x ⊢ |==> ownGhostSlot s γ y`. -/
theorem ownGhostSlot_bupd_update {s : GhostSchemaRaw} {γ : Nat} {x y : GhostSlotCMRA s}
    (hupd : x ~~> y) :
    ownGhostSlot s γ x ⊢ |==> ownGhostSlot s γ y := by
  apply UPred.bupd_ownM_update
  refine Iris.Update.prod _ Iris.Update.id (Iris.Update.prod _ Iris.Update.id ?_)
  refine Iris.Update.total.mpr fun n gf hgf s' => ?_
  have hvalid : ✓{n} (ghostSingleton s γ x s' • gf s') := hgf s'
  change ✓{n} (ghostSingleton s γ y s' • gf s')
  unfold ghostSingleton at hvalid ⊢
  by_cases hs : s = s'
  · subst hs
    rw [Iris.discreteFunSingleton_self] at hvalid ⊢
    intro k
    have hvk : ✓{n} (((Iris.GenMap.singleton γ x).car k) • ((gf s).car k)) := hvalid k
    change ✓{n} (((Iris.GenMap.singleton γ y).car k) • ((gf s).car k))
    by_cases hk : γ = k
    · subst hk
      rw [Iris.GenMap.singleton_map_in] at hvk ⊢
      revert hvk
      cases (gf s).car γ with
      | none => exact hupd n none
      | some z => exact hupd n (some z)
    · rw [Iris.GenMap.singleton_map_none (Ne.symm hk)] at hvk ⊢
      exact hvk
  · rw [Iris.discreteFunSingleton_of_ne _ hs] at hvalid ⊢
    exact hvalid

theorem ownGhostSlot_op (s : GhostSchemaRaw) (γ : Nat) (x y : GhostSlotCMRA s) :
    ownGhostSlot s γ (x • y) = iprop(ownGhostSlot s γ x ∗ ownGhostSlot s γ y) := by
  unfold ownGhostSlot ghostWorld
  rw [← (UPred.ownM_op _ _).to_eq]
  congr 1
  refine Prod.ext (Iris.UCMRA.unit_left_id.symm)
    (Prod.ext (Iris.UCMRA.unit_left_id.symm) ?_)
  funext s'
  show ghostSingleton s γ (x • y) s' =
    Iris.CMRA.op (ghostSingleton s γ x s') (ghostSingleton s γ y s')
  unfold ghostSingleton
  by_cases hs : s = s'
  · subst hs
    rw [Iris.discreteFunSingleton_self, Iris.discreteFunSingleton_self,
      Iris.discreteFunSingleton_self]
    exact (Iris.GenMap.singleton_map_op (GhostSlotCMRA s) γ x y).symm
  · rw [Iris.discreteFunSingleton_of_ne _ hs, Iris.discreteFunSingleton_of_ne _ hs,
      Iris.discreteFunSingleton_of_ne _ hs]
    exact Iris.UCMRA.unit_left_id.symm

theorem ownGhostSlot_validN_zero {s : GhostSchemaRaw} {γ : Nat} {x : GhostSlotCMRA s} :
    ownGhostSlot s γ x ⊢ ⌜✓{0} x⌝ := by
  intro n w hw
  rcases hw with ⟨z, hz⟩
  have hvn : ✓{n} w.val := w.property
  have hinc0 : ghostWorld (ghostSingleton s γ x) ≼{0} w.val :=
    ⟨z, hz.le (Nat.zero_le n)⟩
  have hv0 := Iris.CMRA.validN_of_incN hinc0 (Iris.CMRA.validN_of_le (Nat.zero_le n) hvn)
  have hslot : ✓{0} ((ghostSingleton s γ x s).car γ) := hv0.2.2 s γ
  unfold ghostSingleton at hslot
  rw [Iris.discreteFunSingleton_self] at hslot
  exact Iris.GenMap.validN_singleton_map_in (GhostSlotCMRA s) γ x 0 hslot

theorem coreId_ownGhostSlot {s : GhostSchemaRaw} {γ : Nat} {x : GhostSlotCMRA s}
    [hx : Iris.CMRA.CoreId x] :
    Iris.CMRA.CoreId (ghostWorld (ghostSingleton s γ x)) where
  core_id := by
    refine Iris.Prod.pcore_eq_some.mpr ⟨Iris.UCMRA.pcore_unit,
      Iris.Prod.pcore_eq_some.mpr ⟨Iris.UCMRA.pcore_unit, ?_⟩⟩
    refine congrArg some ?_
    funext s'
    change Iris.CMRA.core (ghostSingleton s γ x s') = ghostSingleton s γ x s'
    unfold ghostSingleton
    by_cases hs : s = s'
    · subst hs
      rw [Iris.discreteFunSingleton_self]
      apply Iris.GenMap.ext
      funext k
      change Iris.CMRA.core ((Iris.GenMap.singleton γ x).car k) = (Iris.GenMap.singleton γ x).car k
      by_cases hk : γ = k
      · subst hk
        rw [Iris.GenMap.singleton_map_in]
        exact hx.core_id
      · rw [Iris.GenMap.singleton_map_none (Ne.symm hk)]
        rfl
    · rw [Iris.discreteFunSingleton_of_ne _ hs]
      exact Iris.CMRA.core_eqv_self (Iris.UCMRA.unit : Iris.GenMap (GhostSlotCMRA s'))

/-! ## `StopTraceUR` Updates, Persistence, Agreement, & `NoStopUPred` -/

/-- Separating composition homomorphism for `stopTraceWorld`. -/
theorem stopTraceWorld_op (x y : StopTraceUR) :
    stopTraceWorld (x • y) = stopTraceWorld x • stopTraceWorld y := by
  refine Prod.ext Iris.UCMRA.unit_left_id.symm (Prod.ext rfl Iris.UCMRA.unit_left_id.symm)

private instance instCoreIdOptionAgree {α : Type} (mx : Option (Iris.Agree (DiscreteVal α))) :
    Iris.CMRA.CoreId mx where
  core_id := by
    cases mx with
    | none => exact Iris.UCMRA.pcore_unit
    | some ag => exact congrArg (some ∘ some) (Iris.CMRA.core_eqv_self ag)

private instance instCoreIdTraceMap
    (m : Nat → Option (Iris.Agree (DiscreteVal State))) :
    Iris.CMRA.CoreId m where
  core_id := by
    refine congrArg some (funext fun idx => ?_)
    cases m idx with
    | none => rfl
    | some ag => exact congrArg some (Iris.CMRA.core_eqv_self ag)

/-- `CoreId` persistence witness for `fragStopTrace`. -/
theorem coreId_stopTraceWorld_fragStopTrace (onStop : StopPred) :
    Iris.CMRA.CoreId (stopTraceWorld (fragStopTrace onStop)) := by
  unfold stopTraceWorld fragStopTrace
  infer_instance

/-- `CoreId` persistence witness for `fragStopAllowed`. -/
theorem coreId_stopTraceWorld_fragStopAllowed (onStop : State → Prop) :
    Iris.CMRA.CoreId (stopTraceWorld (fragStopAllowed onStop)) :=
  coreId_stopTraceWorld_fragStopTrace _

/-- `CoreId` persistence witness for `fragTraceAt`. -/
theorem coreId_stopTraceWorld_fragTraceAt (idx : Nat) (st : State) :
    Iris.CMRA.CoreId (stopTraceWorld (fragTraceAt idx st)) := by
  unfold stopTraceWorld fragTraceAt
  infer_instance

private theorem authStopTrace_op_unit (onStop : StopPred) (tr : List State) :
    Iris.CMRA.op (authStopTrace onStop tr) (◯V (Iris.UCMRA.unit : StopTraceFragUR)) =
      authStopTrace onStop tr := by
  show View.mk _ _ = View.mk _ _
  congr 1

/-- Advance the authoritative trace `tr` by one state `s'`, preserving all `StopTraceUR`
    fragments in the frame. -/
theorem stopTraceInterp_step_update (onStop : StopPred) (tr : List State) (s' : State) :
    StopTraceInterp onStop tr ⊢ |==> StopTraceInterp onStop (tr ++ [s']) := by
  have hop_in :
      StopTraceInterp onStop tr =
        UPred.ownM (stopTraceWorld
          (Iris.CMRA.op (authStopTrace onStop tr) (◯V (Iris.UCMRA.unit : StopTraceFragUR)))) := by
    unfold StopTraceInterp
    exact congrArg (fun x => UPred.ownM (stopTraceWorld x)) (authStopTrace_op_unit onStop tr).symm
  have hop_out :
      StopTraceInterp onStop (tr ++ [s']) =
        UPred.ownM (stopTraceWorld
          (Iris.CMRA.op (authStopTrace onStop (tr ++ [s']))
            (◯V (Iris.UCMRA.unit : StopTraceFragUR)))) := by
    unfold StopTraceInterp
    exact congrArg (fun x => UPred.ownM (stopTraceWorld x))
      (authStopTrace_op_unit onStop (tr ++ [s'])).symm
  rw [hop_in, hop_out]
  apply UPred.bupd_ownM_update
  refine Iris.Update.prod _ Iris.Update.id (Iris.Update.prod _ ?_ Iris.Update.id)
  refine View.auth_one_op_frag_update (R := StopTraceViewRel) fun _ bf hr => ?_
  refine ⟨hr.1, fun idx ag hbf => ?_⟩
  obtain ⟨st, hdist, hget⟩ := hr.2 idx ag hbf
  have hget' : tr[idx]? = some st := hget
  have hlt : idx < tr.length := (List.getElem?_eq_some_iff.mp hget').1
  refine ⟨st, hdist, ?_⟩
  show (tr ++ [s'])[idx]? = some st
  rw [List.getElem?_append_left hlt]
  exact hget'

/-- Materialize `ownTraceAt idx st` on demand whenever `tr[idx]? = some st`. -/
theorem stopTraceInterp_alloc_traceAt {onStop : StopPred} {tr : List State}
    {idx : Nat} {st : State} (hget : tr[idx]? = some st) :
    StopTraceInterp onStop tr ⊢ |==> iprop(StopTraceInterp onStop tr ∗ ownTraceAt idx st) := by
  have hop_in :
      StopTraceInterp onStop tr =
        UPred.ownM (stopTraceWorld
          (Iris.CMRA.op (authStopTrace onStop tr) (◯V (Iris.UCMRA.unit : StopTraceFragUR)))) := by
    unfold StopTraceInterp
    exact congrArg (fun x => UPred.ownM (stopTraceWorld x)) (authStopTrace_op_unit onStop tr).symm
  have hop_out :
      iprop(StopTraceInterp onStop tr ∗ ownTraceAt idx st) =
        UPred.ownM (stopTraceWorld
          (Iris.CMRA.op (authStopTrace onStop tr) (fragTraceAt idx st))) := by
    unfold StopTraceInterp ownTraceAt
    rw [← (UPred.ownM_op _ _).to_eq, ← stopTraceWorld_op]
  rw [hop_out, hop_in]
  apply UPred.bupd_ownM_update
  refine Iris.Update.prod _ Iris.Update.id (Iris.Update.prod _ ?_ Iris.Update.id)
  refine View.auth_one_op_frag_update (R := StopTraceViewRel) fun _ bf hr => ?_
  refine ⟨?_, ?_⟩
  · intro ag hbf1
    have hbf1' : ((Iris.UCMRA.unit : StopTraceFragUR) • bf).1 = some ag := hbf1
    exact hr.1 ag hbf1'
  · intro k ag hk
    change ((if k == idx then some (Iris.toAgree (DiscreteVal.mk st)) else none) • bf.2 k) =
      some ag at hk
    by_cases hki : k = idx
    · subst hki
      simp only [beq_self_eq_true, ↓reduceIte] at hk
      cases hbfk : bf.2 k with
      | none =>
        rw [hbfk] at hk
        injection hk with hk_eq
        subst hk_eq
        exact ⟨st, .rfl, hget⟩
      | some agf =>
        rw [hbfk] at hk
        injection hk with hk_eq
        subst hk_eq
        have hbfk' : ((Iris.UCMRA.unit : StopTraceFragUR) • bf).2 k = some agf := hbfk
        obtain ⟨st', hdist', hget'⟩ := hr.2 k agf hbfk'
        have hst_eq : st' = st := by
          rw [hget] at hget'
          injection hget' with heq
          exact heq.symm
        subst st'
        refine ⟨st, ?_, hget⟩
        have hagf_eq : agf = Iris.toAgree (DiscreteVal.mk st) :=
          Iris.OFE.Discrete.discrete_0 hdist'
        rw [hagf_eq, Iris.Agree.idemp]
    · have hb : (k == idx) = false := beq_false_of_ne hki
      rw [hb] at hk
      have hk' : ((Iris.UCMRA.unit : StopTraceFragUR) • bf).2 k = some ag := hk
      exact hr.2 k ag hk'

/-- Extract `onStop1 = onStop2` from `StopTraceInterp onStop1 tr ∗ ownStopTrace onStop2`. -/
theorem stopTraceInterp_ownStopTrace_agree (onStop1 onStop2 : StopPred) (tr : List State) :
    iprop(StopTraceInterp onStop1 tr ∗ ownStopTrace onStop2) ⊢ ⌜onStop1 = onStop2⌝ := by
  have hop :
      iprop(StopTraceInterp onStop1 tr ∗ ownStopTrace onStop2) =
        UPred.ownM (stopTraceWorld (Iris.CMRA.op (authStopTrace onStop1 tr)
          (fragStopTrace onStop2))) := by
    unfold StopTraceInterp ownStopTrace
    rw [← (UPred.ownM_op _ _).to_eq, ← stopTraceWorld_op]
  rw [hop]
  intro n x hx
  rcases hx with ⟨z, hz⟩
  have hv0 : ✓{0} stopTraceWorld
      (Iris.CMRA.op (authStopTrace onStop1 tr) (fragStopTrace onStop2)) := by
    have hvn : ✓{n} x.val := x.property
    have hinc0 : stopTraceWorld
        (Iris.CMRA.op (authStopTrace onStop1 tr) (fragStopTrace onStop2)) ≼{0} x.val :=
      ⟨z, hz.le (Nat.zero_le n)⟩
    exact Iris.CMRA.validN_of_incN hinc0 (Iris.CMRA.validN_of_le (Nat.zero_le n) hvn)
  have hrel :=
    (View.auth_one_op_frag_validN_iff (R := StopTraceViewRel) (n := 0)).mp hv0.2.1
  have hdist := hrel.1 (Iris.toAgree ⟨onStop2⟩) rfl
  have heq : DiscreteVal.mk onStop2 = DiscreteVal.mk onStop1 :=
    Iris.Agree.toAgree_injN hdist
  injection heq with h
  exact h.symm

/-- Extract `tr[idx]? = some st` from `StopTraceInterp onStop tr ∗ ownTraceAt idx st`. -/
theorem stopTraceInterp_ownTraceAt_lookup (onStop : StopPred) (tr : List State)
    (idx : Nat) (st : State) :
    iprop(StopTraceInterp onStop tr ∗ ownTraceAt idx st) ⊢ ⌜tr[idx]? = some st⌝ := by
  have hop :
      iprop(StopTraceInterp onStop tr ∗ ownTraceAt idx st) =
        UPred.ownM (stopTraceWorld (Iris.CMRA.op (authStopTrace onStop tr)
          (fragTraceAt idx st))) := by
    unfold StopTraceInterp ownTraceAt
    rw [← (UPred.ownM_op _ _).to_eq, ← stopTraceWorld_op]
  rw [hop]
  intro n x hx
  rcases hx with ⟨z, hz⟩
  have hv0 : ✓{0} stopTraceWorld
      (Iris.CMRA.op (authStopTrace onStop tr) (fragTraceAt idx st)) := by
    have hvn : ✓{n} x.val := x.property
    have hinc0 : stopTraceWorld
        (Iris.CMRA.op (authStopTrace onStop tr) (fragTraceAt idx st)) ≼{0} x.val :=
      ⟨z, hz.le (Nat.zero_le n)⟩
    exact Iris.CMRA.validN_of_incN hinc0 (Iris.CMRA.validN_of_le (Nat.zero_le n) hvn)
  have hrel :=
    (View.auth_one_op_frag_validN_iff (R := StopTraceViewRel) (n := 0)).mp hv0.2.1
  obtain ⟨st', hdist, hget⟩ := hrel.2 idx (Iris.toAgree ⟨st⟩) (by simp)
  have heq : DiscreteVal.mk st = DiscreteVal.mk st' := Iris.Agree.toAgree_injN hdist
  injection heq with h
  subst h
  exact hget

/-- `stripStop` preserves `n`-validity in `WorldUR`. -/
theorem stripStop_validN {n : Nat} {w : WorldUR} (hv : ✓{n} w) : ✓{n} (stripStop w) :=
  ⟨hv.1, ⟨Iris.UCMRA.unit_valid.validN, hv.2.2⟩⟩

/-- `stripStop` commutes with camera composition `•`. -/
theorem stripStop_op (w1 w2 : WorldUR) :
    stripStop (w1 • w2) = stripStop w1 • stripStop w2 :=
  Prod.ext rfl (Prod.ext Iris.UCMRA.unit_left_id.symm rfl)

/-- `stripStop` is non-expansive (`Dist n`). -/
theorem stripStop_dist {n : Nat} {w1 w2 : WorldUR} (h : Iris.OFE.Dist n w1 w2) :
    Iris.OFE.Dist n (stripStop w1) (stripStop w2) :=
  ⟨h.1, ⟨.rfl, h.2.2⟩⟩

/-- `stripStop` commutes with `CMRA.core`. -/
theorem stripStop_core (w : WorldUR) :
    stripStop (Iris.CMRA.core w) = Iris.CMRA.core (stripStop w) :=
  rfl

/-- `UPred WorldUR` assertion that holds independently of the `StopTraceUR` component. -/
def NoStopUPred (P : Iris.UPred WorldUR) : Prop :=
  ∀ (n : Nat) (w : WorldUR) (hv : ✓{n} w),
    P n ⟨w, hv⟩ → P n ⟨stripStop w, stripStop_validN hv⟩

/-- Any `UPred.ownM a` whose resource `a` has `stripStop a = a` satisfies `NoStopUPred`. -/
theorem noStopUPred_ownM_of_strip_self {a : WorldUR} (ha : stripStop a = a) :
    NoStopUPred (UPred.ownM a) := by
  intro n w hv ⟨z, hz⟩
  refine ⟨stripStop z, ?_⟩
  have h1 := stripStop_dist hz
  rwa [stripStop_op, ha] at h1

/-- `StateInterp` is independent of `StopTraceUR`. -/
theorem noStopUPred_stateInterp (s : State) : NoStopUPred (StateInterp s) :=
  noStopUPred_ownM_of_strip_self rfl

/-- `ownFrag` is independent of `StopTraceUR`. -/
theorem noStopUPred_ownFrag (f : MachineFrag) : NoStopUPred (ownFrag f) :=
  noStopUPred_ownM_of_strip_self rfl

/-- `ownGhostSlot` is independent of `StopTraceUR`. -/
theorem noStopUPred_ownGhostSlot (s : GhostSchemaRaw) (γ : Nat) (x : GhostSlotCMRA s) :
    NoStopUPred (ownGhostSlot s γ x) :=
  noStopUPred_ownM_of_strip_self rfl

/-- `emp` satisfies `NoStopUPred`. -/
theorem noStopUPred_emp : NoStopUPred (iprop(emp) : Iris.UPred WorldUR) :=
  fun _ _ _ h => h

/-- `⌜φ⌝` satisfies `NoStopUPred`. -/
theorem noStopUPred_pure (φ : Prop) : NoStopUPred (iprop(⌜φ⌝) : Iris.UPred WorldUR) :=
  fun _ _ _ h => h

/-- `NoStopUPred` is closed under separating conjunction `∗`. -/
theorem noStopUPred_sep {P Q : Iris.UPred WorldUR}
    (hP : NoStopUPred P) (hQ : NoStopUPred Q) :
    NoStopUPred iprop(P ∗ Q) := by
  intro n w hv ⟨w1, w2, hw, hp, hq⟩
  have hv_op : ✓{n} (w1 • w2) := (Iris.CMRA.validN_ne hw) hv
  have hv1 : ✓{n} w1 := Iris.CMRA.validN_op_left hv_op
  have hv2 : ✓{n} w2 := Iris.CMRA.validN_op_right hv_op
  refine ⟨stripStop w1, stripStop w2, ?_, hP n w1 hv1 hp, hQ n w2 hv2 hq⟩
  rw [← stripStop_op]
  exact stripStop_dist hw

/-- `NoStopUPred` is closed under conjunction `∧`. -/
theorem noStopUPred_and {P Q : Iris.UPred WorldUR}
    (hP : NoStopUPred P) (hQ : NoStopUPred Q) :
    NoStopUPred iprop(P ∧ Q) :=
  fun n w hv ⟨hp, hq⟩ => ⟨hP n w hv hp, hQ n w hv hq⟩

/-- `NoStopUPred` is closed under disjunction `∨`. -/
theorem noStopUPred_or {P Q : Iris.UPred WorldUR}
    (hP : NoStopUPred P) (hQ : NoStopUPred Q) :
    NoStopUPred iprop(P ∨ Q) := by
  intro n w hv h
  rcases h with hp | hq
  · exact .inl (hP n w hv hp)
  · exact .inr (hQ n w hv hq)

/-- `NoStopUPred` is closed under existential quantification `∃`. -/
theorem noStopUPred_exist {α : Sort _} {Φ : α → Iris.UPred WorldUR}
    (hΦ : ∀ x, NoStopUPred (Φ x)) :
    NoStopUPred (Iris.BI.BIBase.exists Φ) := by
  intro n w hv ⟨P, ⟨x, hx⟩, hp⟩
  refine ⟨P, ⟨x, hx⟩, ?_⟩
  cases hx
  exact hΦ x n w hv hp

/-- `NoStopUPred` is closed under universal quantification `∀`. -/
theorem noStopUPred_forall {α : Sort _} {Φ : α → Iris.UPred WorldUR}
    (hΦ : ∀ x, NoStopUPred (Φ x)) :
    NoStopUPred (Iris.BI.BIBase.forall Φ) := by
  intro n w hv h P ⟨x, hx⟩
  have hp := h P ⟨x, hx⟩
  cases hx
  exact hΦ x n w hv hp

/-- `NoStopUPred` is closed under the persistence modality `□`. -/
theorem noStopUPred_pers {P : Iris.UPred WorldUR} (hP : NoStopUPred P) :
    NoStopUPred (Iris.BI.BIBase.persistently P) := by
  intro n w hv hp
  exact hP n (Iris.CMRA.core w) _ hp

/-! ## Cell/Slot Frame Helpers & Machine Fragment Algebra -/

theorem badAgreeByte_idem : badAgreeByte • badAgreeByte = badAgreeByte := by
  unfold badAgreeByte
  calc
    (Iris.toAgree (DiscreteVal.mk 0#8) • Iris.toAgree (DiscreteVal.mk 1#8)) •
        (Iris.toAgree (DiscreteVal.mk 0#8) • Iris.toAgree (DiscreteVal.mk 1#8))
      = (Iris.toAgree (DiscreteVal.mk 0#8) • Iris.toAgree (DiscreteVal.mk 0#8)) •
          (Iris.toAgree (DiscreteVal.mk 1#8) • Iris.toAgree (DiscreteVal.mk 1#8)) := by
        rw [← Iris.CMRA.assoc, Iris.CMRA.assoc (x := Iris.toAgree (DiscreteVal.mk 1#8)),
            Iris.CMRA.comm (x := Iris.toAgree (DiscreteVal.mk 1#8))
              (y := Iris.toAgree (DiscreteVal.mk 0#8)),
            ← Iris.CMRA.assoc, Iris.CMRA.assoc]
    _ = Iris.toAgree (DiscreteVal.mk 0#8) • Iris.toAgree (DiscreteVal.mk 1#8) := by
        rw [Iris.Agree.idemp, Iris.Agree.idemp]

theorem badAgreeFd_idem : badAgreeFd • badAgreeFd = badAgreeFd := by
  unfold badAgreeFd
  calc
    (Iris.toAgree (DiscreteVal.mk (stdioStdinFd 0)) • Iris.toAgree (DiscreteVal.mk stdioOutFd)) •
        (Iris.toAgree (DiscreteVal.mk (stdioStdinFd 0)) • Iris.toAgree (DiscreteVal.mk stdioOutFd))
      = (Iris.toAgree (DiscreteVal.mk (stdioStdinFd 0)) •
          Iris.toAgree (DiscreteVal.mk (stdioStdinFd 0))) •
          (Iris.toAgree (DiscreteVal.mk stdioOutFd) • Iris.toAgree (DiscreteVal.mk stdioOutFd)) := by
        rw [← Iris.CMRA.assoc, Iris.CMRA.assoc (x := Iris.toAgree (DiscreteVal.mk stdioOutFd)),
            Iris.CMRA.comm (x := Iris.toAgree (DiscreteVal.mk stdioOutFd))
              (y := Iris.toAgree (DiscreteVal.mk (stdioStdinFd 0))),
            ← Iris.CMRA.assoc, Iris.CMRA.assoc]
    _ = Iris.toAgree (DiscreteVal.mk (stdioStdinFd 0)) • Iris.toAgree (DiscreteVal.mk stdioOutFd) := by
        rw [Iris.Agree.idemp, Iris.Agree.idemp]

theorem exclOptRel_op_some_frame_none {α : Type} {P : α → Prop} {v : α}
    {fo : Option (Iris.Excl (DiscreteVal α))}
    (h : ExclOptRel P (Iris.CMRA.op (some (Iris.Excl.excl (DiscreteVal.mk v))) fo)) :
    fo = none ∧ P v := by
  cases fo with
  | none => exact ⟨rfl, h⟩
  | some z => cases z <;> exact False.elim h

theorem dfracAgreeOptRel_op_own_one_frame_none {α : Type} {target v : α}
    {fo : Option (Iris.DFrac × Iris.Agree (DiscreteVal α))}
    (h : DfracAgreeOptRel target
      (Iris.CMRA.op (some (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v))) fo)) :
    fo = none ∧ target = v := by
  cases fo with
  | none =>
    have heq : (⟨v⟩ : DiscreteVal α) = ⟨target⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) h.2)
    cases heq
    exact ⟨rfl, rfl⟩
  | some p =>
    rcases p with ⟨dq2, ag2⟩
    exact False.elim (Iris.DFrac.own_whole_exclusive.exclusive0_l dq2 h.1.validN)

theorem dfracAgreeOptRel_op_persist {α : Type} {target v : α} {dq : Iris.DFrac}
    {fo : Option (Iris.DFrac × Iris.Agree (DiscreteVal α))}
    (h : DfracAgreeOptRel target
      (Iris.CMRA.op (some (dq, Iris.toAgree (DiscreteVal.mk v))) fo)) :
    target = v ∧
      DfracAgreeOptRel target
        (Iris.CMRA.op (some (Iris.DFrac.discard, Iris.toAgree (DiscreteVal.mk v))) fo) := by
  cases fo with
  | none =>
    have heq : (⟨v⟩ : DiscreteVal α) = ⟨target⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) h.2)
    cases heq
    exact ⟨rfl, Iris.DFrac.valid_discard, rfl⟩
  | some p =>
    rcases p with ⟨dq2, ag2⟩
    have hag1 : Iris.toAgree (DiscreteVal.mk v) = Iris.toAgree (DiscreteVal.mk target) :=
      agree_eq_of_op_eq_toAgree h.2
    have heq : (⟨v⟩ : DiscreteVal α) = ⟨target⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hag1)
    cases heq
    have hdq' : ✓ (Iris.DFrac.discard • dq2) :=
      Iris.CMRA.Discrete.discrete_valid (Iris.DFrac.update_discard 0 (some dq2) h.1.validN)
    exact ⟨rfl, hdq', h.2⟩

theorem dataCellRel_op_own_one_frame_none {m : Memory} {a : BitVec 64} {b : BitVec 8}
    {fc : Option DataCellUR}
    (h : ∀ c,
      Iris.CMRA.op (some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk b)) : DataCellUR)) fc = some c →
        DataCellRel m a c) :
    fc = none ∧ m.perm a = some Perm.rw ∧ m.isLazyFree a = false ∧ m.read8 a = b := by
  cases fc with
  | none =>
    obtain ⟨_, b', hb', hnlf, hr8, hperm⟩ := h _ rfl
    have heq : (⟨b⟩ : DiscreteVal (BitVec 8)) = ⟨b'⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hb')
    cases heq
    exact ⟨rfl, hperm, hnlf, hr8⟩
  | some c2 =>
    cases c2 with
    | inl _ => exact False.elim (h _ rfl)
    | invalid => exact False.elim (h _ rfl)
    | inr p =>
      rcases p with ⟨dq2, _⟩
      obtain ⟨hdq, _⟩ := h _ rfl
      exact False.elim (Iris.DFrac.own_whole_exclusive.exclusive0_l dq2 hdq.validN)

theorem dataCellRel_op_uninit_frame_none {m : Memory} {a : BitVec 64}
    {fc : Option DataCellUR}
    (h : ∀ c,
      Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk .uninit)) : DataCellUR)) fc = some c →
        DataCellRel m a c) :
    fc = none ∧ m.perm a = some Perm.rw ∧ m.isLazyFree a = false := by
  cases fc with
  | none =>
    obtain ⟨hp, hnlf⟩ := h _ rfl
    exact ⟨rfl, hp, hnlf⟩
  | some c2 =>
    cases c2 with
    | inl z => cases z <;> exact False.elim (h _ rfl)
    | inr _ => exact False.elim (h _ rfl)
    | invalid => exact False.elim (h _ rfl)

theorem dataCellRel_op_protNone_frame_none {m : Memory} {a : BitVec 64}
    {fc : Option DataCellUR}
    (h : ∀ c,
      Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk .protNone)) : DataCellUR)) fc = some c →
        DataCellRel m a c) :
    fc = none ∧ m.perm a = some Perm.protNone ∧ m.isLazyFree a = false := by
  cases fc with
  | none =>
    obtain ⟨hp, hnlf⟩ := h _ rfl
    exact ⟨rfl, hp, hnlf⟩
  | some c2 =>
    cases c2 with
    | inl z => cases z <;> exact False.elim (h _ rfl)
    | inr _ => exact False.elim (h _ rfl)
    | invalid => exact False.elim (h _ rfl)

theorem dataCellRel_op_lazyFree_frame_none {m : Memory} {a : BitVec 64}
    {fc : Option DataCellUR}
    (h : ∀ c,
      Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk .lazyFree)) : DataCellUR)) fc = some c →
        DataCellRel m a c) :
    fc = none ∧ m.perm a = some Perm.rw := by
  cases fc with
  | none =>
    exact ⟨rfl, h _ rfl⟩
  | some c2 =>
    cases c2 with
    | inl z => cases z <;> exact False.elim (h _ rfl)
    | inr _ => exact False.elim (h _ rfl)
    | invalid => exact False.elim (h _ rfl)

theorem anonMem_op_some_agree {m : Memory} {a : BitVec 64}
    {fc : Option (Iris.Agree (DiscreteVal Bool))}
    (h : ∀ ag,
      Iris.CMRA.op (some (Iris.toAgree (DiscreteVal.mk true)) : Option (Iris.Agree (DiscreteVal Bool))) fc = some ag →
        ag = Iris.toAgree (DiscreteVal.mk true) ∧ ((m.perm a).mapped = true → m.isAnon a = true)) :
    (∀ ag2, fc = some ag2 → ag2 = Iris.toAgree (DiscreteVal.mk true)) ∧
    ((m.perm a).mapped = true → m.isAnon a = true) := by
  cases fc with
  | none =>
    exact ⟨(fun _ hc => nomatch hc), (h (Iris.toAgree (DiscreteVal.mk true)) rfl).2⟩
  | some ag2 =>
    let t : Iris.Agree (DiscreteVal Bool) := Iris.toAgree (DiscreteVal.mk true)
    obtain ⟨hag, han⟩ := h (t • ag2) rfl
    have hag2 : ag2 = t := by
      have hcomm : ag2 • t = t := by
        rw [Iris.CMRA.comm]; exact hag
      exact agree_eq_of_op_eq_toAgree hcomm
    exact ⟨fun _ hc => Option.some.inj hc ▸ hag2, han⟩

theorem bitvec_sub_add_eq_sub_sub {w : Nat} (a b c : BitVec w) :
    a - (b + c) = a - b - c := by
  have h1 : (a - b - c) + (b + c) = a := by
    rw [BitVec.add_comm b c, ← BitVec.add_assoc, BitVec.sub_add_cancel, BitVec.sub_add_cancel]
  have h2 := congrArg (· - (b + c)) h1
  simpa only [BitVec.add_sub_cancel] using h2.symm

theorem sub_add_ofNat_toNat_lt_iff {a addr : BitVec 64} {m n : Nat}
    (hmn : m + n ≤ 2 ^ 64) :
    ((a - (addr + BitVec.ofNat 64 m)).toNat < n ↔
      (m ≤ (a - addr).toNat ∧ (a - addr).toNat < m + n)) ∧
    (m ≤ (a - addr).toNat → (a - addr).toNat < m + n →
      (a - (addr + BitVec.ofNat 64 m)).toNat = (a - addr).toNat - m) := by
  rw [bitvec_sub_add_eq_sub_sub]
  have hd : (a - addr).toNat < 2 ^ 64 := (a - addr).isLt
  by_cases hn : n = 0
  · subst hn
    exact ⟨by omega, fun _ h2 => by omega⟩
  · have hm_lt : m < 2 ^ 64 := by omega
    have hm_toNat : (BitVec.ofNat 64 m).toNat = m := Nat.mod_eq_of_lt hm_lt
    have hdiff : ((a - addr) - BitVec.ofNat 64 m).toNat = (2 ^ 64 - m + (a - addr).toNat) % 2 ^ 64 := by
      rw [BitVec.toNat_sub, hm_toNat]
    rw [hdiff]
    by_cases hmd : m ≤ (a - addr).toNat
    · have hmod : (2 ^ 64 - m + (a - addr).toNat) % 2 ^ 64 = (a - addr).toNat - m := by
        have heq : 2 ^ 64 - m + (a - addr).toNat = ((a - addr).toNat - m) + 1 * 2 ^ 64 := by omega
        rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]
      rw [hmod]
      exact ⟨by omega, fun _ _ => rfl⟩
    · have hmod : (2 ^ 64 - m + (a - addr).toNat) % 2 ^ 64 = 2 ^ 64 - m + (a - addr).toNat :=
        Nat.mod_eq_of_lt (by omega)
      rw [hmod]
      exact ⟨by omega, fun h1 _ => absurd h1 hmd⟩

@[simp] theorem fragPtsTo_nil (addr : BitVec 64) (dq : Iris.DFrac) :
    fragPtsTo addr dq [] = {} := rfl

@[simp] theorem fragPtsToUninit_zero (addr : BitVec 64) :
    fragPtsToUninit addr 0 = {} := rfl

@[simp] theorem fragProtNone_zero (addr : BitVec 64) :
    fragProtNone addr 0 = {} := rfl

@[simp] theorem fragLazyFree_zero (addr : BitVec 64) :
    fragLazyFree addr 0 = {} := rfl

@[simp] theorem fragCodeAt_nil (addr : BitVec 64) :
    fragCodeAt addr [] = {} := rfl

@[simp] theorem fragAnonRange_zero (addr : BitVec 64) :
    fragAnonRange addr 0 = {} := rfl

@[simp] theorem fragPhysMem_zero : fragPhysMem 0 = {} := rfl

@[simp] theorem fragVaSlotsAt_zero (g : VaGranularity) : fragVaSlotsAt g 0 = {} := by
  cases g <;> rfl

@[simp] theorem fragVaSlots_zero : fragVaSlots 0 = {} := rfl

@[simp] theorem fragVmaTokenAt_zero (g : VaGranularity) (addr : BitVec 64) :
    fragVmaTokenAt g addr 0 = {} := by
  cases g <;> rfl

@[simp] theorem fragVmaToken_zero (addr : BitVec 64) : fragVmaToken addr 0 = {} := rfl

@[simp] theorem fragFdCredit_zero : fragFdCredit 0 = {} := rfl

theorem fragPhysMem_add (m n : Nat) :
    fragPhysMem (m + n) = fragPhysMem m • fragPhysMem n := by
  apply MachineFrag.ext <;> rfl

theorem fragVaSlotsAt_add (g : VaGranularity) (m n : Nat) :
    fragVaSlotsAt g (m + n) = fragVaSlotsAt g m • fragVaSlotsAt g n := by
  cases g <;> (apply MachineFrag.ext <;> rfl)

theorem fragVaSlots_add (m n : Nat) :
    fragVaSlots (m + n) = fragVaSlots m • fragVaSlots n :=
  fragVaSlotsAt_add .gib64 m n

theorem fragFdCredit_add (m n : Nat) :
    fragFdCredit (m + n) = fragFdCredit m • fragFdCredit n := by
  apply MachineFrag.ext <;> rfl

theorem fragPtsTo_append {addr : BitVec 64} {dq : Iris.DFrac} {bs1 bs2 : List (BitVec 8)}
    (h : bs1.length + bs2.length ≤ 2 ^ 64) :
    fragPtsTo addr dq (bs1 ++ bs2) =
      fragPtsTo addr dq bs1 • fragPtsTo (addr + BitVec.ofNat 64 bs1.length) dq bs2 := by
  have h1 : bs1.length ≤ 2 ^ 64 := by omega
  have h2 : bs2.length ≤ 2 ^ 64 := by omega
  apply MachineFrag.ext <;> try rfl
  funext a
  change (fragPtsTo addr dq (bs1 ++ bs2)).dataMem a =
    (fragPtsTo addr dq bs1).dataMem a • (fragPtsTo (addr + BitVec.ofNat 64 bs1.length) dq bs2).dataMem a
  simp only [fragPtsTo, List.length_append, h, h1, h2, ↓reduceIte]
  obtain ⟨hiff, hidx_eq⟩ := sub_add_ofNat_toNat_lt_iff (a := a) (addr := addr) h
  by_cases hd1 : (a - addr).toNat < bs1.length
  · have hd12 : (a - addr).toNat < bs1.length + bs2.length := by omega
    have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 bs1.length)).toNat < bs2.length := by
      intro hlt; obtain ⟨hge, _⟩ := hiff.mp hlt; omega
    simp only [hd1, hd12, hnot2, ↓reduceDIte]
    rw [List.getElem_append_left hd1]
    rfl
  · by_cases hd12 : (a - addr).toNat < bs1.length + bs2.length
    · have hge : bs1.length ≤ (a - addr).toNat := by omega
      have hd2 : (a - (addr + BitVec.ofNat 64 bs1.length)).toNat < bs2.length :=
        hiff.mpr ⟨hge, hd12⟩
      simp only [hd1, hd12, hd2, ↓reduceDIte]
      rw [List.getElem_append_right hge]
      have heq := hidx_eq hge hd12
      simp only [heq]
      rfl
    · have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 bs1.length)).toNat < bs2.length := by
        intro hlt; obtain ⟨_, hlt12⟩ := hiff.mp hlt; exact hd12 hlt12
      simp only [hd1, hd12, hnot2, ↓reduceDIte]
      rfl

theorem fragPtsToUninit_add {addr : BitVec 64} {m n : Nat}
    (h : m + n ≤ 2 ^ 64) :
    fragPtsToUninit addr (m + n) =
      fragPtsToUninit addr m • fragPtsToUninit (addr + BitVec.ofNat 64 m) n := by
  have hm : m ≤ 2 ^ 64 := by omega
  have hn : n ≤ 2 ^ 64 := by omega
  apply MachineFrag.ext <;> try rfl
  funext a
  change (fragPtsToUninit addr (m + n)).dataMem a =
    (fragPtsToUninit addr m).dataMem a • (fragPtsToUninit (addr + BitVec.ofNat 64 m) n).dataMem a
  simp only [fragPtsToUninit, h, hm, hn, ↓reduceIte]
  obtain ⟨hiff, _⟩ := sub_add_ofNat_toNat_lt_iff (a := a) (addr := addr) h
  by_cases hd1 : (a - addr).toNat < m
  · have hd12 : (a - addr).toNat < m + n := by omega
    have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 m)).toNat < n := by
      intro hlt; obtain ⟨hge, _⟩ := hiff.mp hlt; omega
    simp only [hd1, hd12, hnot2, ↓reduceIte]
    rfl
  · by_cases hd12 : (a - addr).toNat < m + n
    · have hd2 : (a - (addr + BitVec.ofNat 64 m)).toNat < n := hiff.mpr ⟨by omega, hd12⟩
      simp only [hd1, hd12, hd2, ↓reduceIte]
      rfl
    · have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 m)).toNat < n := by
        intro hlt; exact hd12 (hiff.mp hlt).2
      simp only [hd1, hd12, hnot2, ↓reduceIte]
      rfl

theorem fragCodeAt_append {addr : BitVec 64} {bs1 bs2 : List (BitVec 8)}
    (h : bs1.length + bs2.length ≤ 2 ^ 64) :
    fragCodeAt addr (bs1 ++ bs2) =
      fragCodeAt addr bs1 • fragCodeAt (addr + BitVec.ofNat 64 bs1.length) bs2 := by
  have h1 : bs1.length ≤ 2 ^ 64 := by omega
  have h2 : bs2.length ≤ 2 ^ 64 := by omega
  apply MachineFrag.ext <;> try rfl
  funext a
  change (fragCodeAt addr (bs1 ++ bs2)).codeMem a =
    (fragCodeAt addr bs1).codeMem a • (fragCodeAt (addr + BitVec.ofNat 64 bs1.length) bs2).codeMem a
  simp only [fragCodeAt, List.length_append, h, h1, h2, ↓reduceIte]
  obtain ⟨hiff, hidx_eq⟩ := sub_add_ofNat_toNat_lt_iff (a := a) (addr := addr) h
  by_cases hd1 : (a - addr).toNat < bs1.length
  · have hd12 : (a - addr).toNat < bs1.length + bs2.length := by omega
    have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 bs1.length)).toNat < bs2.length := by
      intro hlt; obtain ⟨hge, _⟩ := hiff.mp hlt; omega
    simp only [hd1, hd12, hnot2, ↓reduceDIte]
    rw [List.getElem_append_left hd1]
    rfl
  · by_cases hd12 : (a - addr).toNat < bs1.length + bs2.length
    · have hge : bs1.length ≤ (a - addr).toNat := by omega
      have hd2 : (a - (addr + BitVec.ofNat 64 bs1.length)).toNat < bs2.length :=
        hiff.mpr ⟨hge, hd12⟩
      simp only [hd1, hd12, hd2, ↓reduceDIte]
      rw [List.getElem_append_right hge]
      have heq := hidx_eq hge hd12
      simp only [heq]
      rfl
    · have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 bs1.length)).toNat < bs2.length := by
        intro hlt; obtain ⟨_, hlt12⟩ := hiff.mp hlt; exact hd12 hlt12
      simp only [hd1, hd12, hnot2, ↓reduceDIte]
      rfl

theorem fragProtNone_add {addr : BitVec 64} {m n : Nat}
    (h : m + n ≤ 2 ^ 64) :
    fragProtNone addr (m + n) =
      fragProtNone addr m • fragProtNone (addr + BitVec.ofNat 64 m) n := by
  have hm : m ≤ 2 ^ 64 := by omega
  have hn : n ≤ 2 ^ 64 := by omega
  apply MachineFrag.ext <;> try rfl
  funext a
  change (fragProtNone addr (m + n)).dataMem a =
    (fragProtNone addr m).dataMem a • (fragProtNone (addr + BitVec.ofNat 64 m) n).dataMem a
  simp only [fragProtNone, h, hm, hn, ↓reduceIte]
  obtain ⟨hiff, _⟩ := sub_add_ofNat_toNat_lt_iff (a := a) (addr := addr) h
  by_cases hd1 : (a - addr).toNat < m
  · have hd12 : (a - addr).toNat < m + n := by omega
    have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 m)).toNat < n := by
      intro hlt; obtain ⟨hge, _⟩ := hiff.mp hlt; omega
    simp only [hd1, hd12, hnot2, ↓reduceIte]
    rfl
  · by_cases hd12 : (a - addr).toNat < m + n
    · have hd2 : (a - (addr + BitVec.ofNat 64 m)).toNat < n := hiff.mpr ⟨by omega, hd12⟩
      simp only [hd1, hd12, hd2, ↓reduceIte]
      rfl
    · have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 m)).toNat < n := by
        intro hlt; exact hd12 (hiff.mp hlt).2
      simp only [hd1, hd12, hnot2, ↓reduceIte]
      rfl

theorem fragLazyFree_add {addr : BitVec 64} {m n : Nat}
    (h : m + n ≤ 2 ^ 64) :
    fragLazyFree addr (m + n) =
      fragLazyFree addr m • fragLazyFree (addr + BitVec.ofNat 64 m) n := by
  have hm : m ≤ 2 ^ 64 := by omega
  have hn : n ≤ 2 ^ 64 := by omega
  apply MachineFrag.ext <;> try rfl
  funext a
  change (fragLazyFree addr (m + n)).dataMem a =
    (fragLazyFree addr m).dataMem a • (fragLazyFree (addr + BitVec.ofNat 64 m) n).dataMem a
  simp only [fragLazyFree, h, hm, hn, ↓reduceIte]
  obtain ⟨hiff, _⟩ := sub_add_ofNat_toNat_lt_iff (a := a) (addr := addr) h
  by_cases hd1 : (a - addr).toNat < m
  · have hd12 : (a - addr).toNat < m + n := by omega
    have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 m)).toNat < n := by
      intro hlt; obtain ⟨hge, _⟩ := hiff.mp hlt; omega
    simp only [hd1, hd12, hnot2, ↓reduceIte]
    rfl
  · by_cases hd12 : (a - addr).toNat < m + n
    · have hd2 : (a - (addr + BitVec.ofNat 64 m)).toNat < n := hiff.mpr ⟨by omega, hd12⟩
      simp only [hd1, hd12, hd2, ↓reduceIte]
      rfl
    · have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 m)).toNat < n := by
        intro hlt; exact hd12 (hiff.mp hlt).2
      simp only [hd1, hd12, hnot2, ↓reduceIte]
      rfl

theorem fragAnonRange_add {addr : BitVec 64} {m n : Nat}
    (h : m + n ≤ 2 ^ 64) :
    fragAnonRange addr (m + n) =
      fragAnonRange addr m • fragAnonRange (addr + BitVec.ofNat 64 m) n := by
  have hm : m ≤ 2 ^ 64 := by omega
  have hn : n ≤ 2 ^ 64 := by omega
  apply MachineFrag.ext <;> try rfl
  funext a
  change (fragAnonRange addr (m + n)).anonMem a =
    (fragAnonRange addr m).anonMem a • (fragAnonRange (addr + BitVec.ofNat 64 m) n).anonMem a
  simp only [fragAnonRange, MachineFragFor.anonMem, h, hm, hn, ↓reduceIte]
  obtain ⟨hiff, _⟩ := sub_add_ofNat_toNat_lt_iff (a := a) (addr := addr) h
  by_cases hd1 : (a - addr).toNat < m
  · have hd12 : (a - addr).toNat < m + n := by omega
    have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 m)).toNat < n := by
      intro hlt; obtain ⟨hge, _⟩ := hiff.mp hlt; omega
    simp only [hd1, hd12, hnot2, ↓reduceIte]
    rfl
  · by_cases hd12 : (a - addr).toNat < m + n
    · have hd2 : (a - (addr + BitVec.ofNat 64 m)).toNat < n := hiff.mpr ⟨by omega, hd12⟩
      simp only [hd1, hd12, hd2, ↓reduceIte]
      rfl
    · have hnot2 : ¬ (a - (addr + BitVec.ofNat 64 m)).toNat < n := by
        intro hlt; exact hd12 (hiff.mp hlt).2
      simp only [hd1, hd12, hnot2, ↓reduceIte]
      rfl

theorem fragPtsTo_op_dfrac (addr : BitVec 64) (dq1 dq2 : Iris.DFrac) (bs : List (BitVec 8)) :
    fragPtsTo addr (dq1 • dq2) bs = fragPtsTo addr dq1 bs • fragPtsTo addr dq2 bs := by
  apply MachineFrag.ext <;> try rfl
  funext a
  change (fragPtsTo addr (dq1 • dq2) bs).dataMem a =
    (fragPtsTo addr dq1 bs).dataMem a • (fragPtsTo addr dq2 bs).dataMem a
  simp only [fragPtsTo]
  by_cases hlen : bs.length ≤ 2 ^ 64
  · simp only [hlen, ↓reduceIte]
    by_cases hidx : (a - addr).toNat < bs.length
    · simp only [hidx, ↓reduceDIte]
      let b : DiscreteVal (BitVec 8) := ⟨bs[(a - addr).toNat]'hidx⟩
      change some (Iris.Csum.inr (dq1 • dq2, Iris.toAgree b) : DataCellUR) =
        some (Iris.Csum.inr (dq1 • dq2, Iris.CMRA.op (Iris.toAgree b) (Iris.toAgree b)) : DataCellUR)
      rw [Iris.Agree.idemp]
    · simp only [hidx, ↓reduceDIte]
      rfl
  · simp only [hlen, ↓reduceIte]
    by_cases ha : (a == 0#64) = true
    · simp only [ha, ↓reduceIte]
      change some (Iris.Csum.inr (.discard, badAgreeByte) : DataCellUR) =
        some (Iris.Csum.inr (Iris.DFrac.discard • Iris.DFrac.discard, badAgreeByte • badAgreeByte) : DataCellUR)
      rw [Iris.DFrac.op_discard, badAgreeByte_idem]
    · simp only [ha, Bool.false_eq_true, ↓reduceIte]
      rfl

theorem fragTpidr_op_dfrac (dq1 dq2 : Iris.DFrac) (tp : BitVec 64) :
    fragTpidr (dq1 • dq2) tp = fragTpidr dq1 tp • fragTpidr dq2 tp := by
  apply MachineFrag.ext <;> try rfl
  let v : DiscreteVal (BitVec 64) := ⟨tp⟩
  change some (dq1 • dq2, Iris.toAgree v) =
    some (dq1 • dq2, Iris.CMRA.op (Iris.toAgree v) (Iris.toAgree v))
  rw [Iris.Agree.idemp]

theorem fragFdOwn_op_dfrac (fd : BitVec 64) (dq1 dq2 : Iris.DFrac) (entry : FdEntry) :
    fragFdOwn fd (dq1 • dq2) entry = fragFdOwn fd dq1 entry • fragFdOwn fd dq2 entry := by
  apply MachineFrag.ext <;> try rfl
  funext k
  change (fragFdOwn fd (dq1 • dq2) entry).fds k =
    (fragFdOwn fd dq1 entry).fds k • (fragFdOwn fd dq2 entry).fds k
  simp only [fragFdOwn, MachineFragFor.fds]
  by_cases h0 : (fd == 0#64) = true
  · simp only [h0, ↓reduceIte]
    by_cases hk : (k == 0#64) = true
    · simp only [hk, ↓reduceIte]
      change some (Iris.DFrac.discard, badAgreeFd) =
        some (Iris.DFrac.discard • Iris.DFrac.discard, badAgreeFd • badAgreeFd)
      rw [Iris.DFrac.op_discard, badAgreeFd_idem]
    · simp only [hk, Bool.false_eq_true, ↓reduceIte]
      rfl
  · simp only [h0, Bool.false_eq_true, ↓reduceIte]
    by_cases hk : (k == fd) = true
    · simp only [hk, ↓reduceIte]
      let v : DiscreteVal FdEntry := ⟨entry⟩
      change some (dq1 • dq2, Iris.toAgree v) =
        some (dq1 • dq2, Iris.CMRA.op (Iris.toAgree v) (Iris.toAgree v))
      rw [Iris.Agree.idemp]
    · simp only [hk, Bool.false_eq_true, ↓reduceIte]
      rfl

theorem fragFsEntries_op_dfrac (dq1 dq2 : Iris.DFrac) (entries : FsPath → Option FsEntry) :
    fragFsEntries (dq1 • dq2) entries =
      fragFsEntries dq1 entries • fragFsEntries dq2 entries := by
  apply MachineFrag.ext <;> try rfl
  let v : DiscreteVal (FsPath → Option FsEntry) := ⟨entries⟩
  change some (dq1 • dq2, Iris.toAgree v) =
    some (dq1 • dq2, Iris.CMRA.op (Iris.toAgree v) (Iris.toAgree v))
  rw [Iris.Agree.idemp]

theorem fragOracle_op_dfrac (dq1 dq2 : Iris.DFrac) (o : Arm64.Oracle) :
    fragOracle (dq1 • dq2) o = fragOracle dq1 o • fragOracle dq2 o := by
  apply MachineFrag.ext <;> try rfl
  let v : DiscreteVal Arm64.Oracle := ⟨o⟩
  change some (dq1 • dq2, Iris.toAgree v) =
    some (dq1 • dq2, Iris.CMRA.op (Iris.toAgree v) (Iris.toAgree v))
  rw [Iris.Agree.idemp]

/-! ## `ownFrag` Pure Extraction, Persistence Updates, Agreement, & Disjointness -/

theorem ownFrag_pure_of_rel_va {b : MachineFrag} {P : Prop}
    (h : ∀ s : State, UserVaMapped s.mem → MachineRelProp s b → P) :
    ownFrag b ⊢ ⌜P⌝ := by
  intro n x hx
  rcases hx with ⟨z, hz⟩
  have hv0 : ✓{0} machineFragWorld b :=
    Iris.CMRA.validN_of_incN ⟨z, hz.le (Nat.zero_le n)⟩
      (Iris.CMRA.validN_of_le (Nat.zero_le n) x.property)
  rcases hv0.1 with ⟨⟨s⟩, hs⟩
  exact h s hs.1 hs.2.2

theorem ownFrag_pure_of_rel {b : MachineFrag} {P : Prop}
    (h : ∀ s : State, MachineRelProp s b → P) :
    ownFrag b ⊢ ⌜P⌝ :=
  ownFrag_pure_of_rel_va fun s _ hr => h s hr

theorem ownFrag_fragPtsTo_persist (addr : BitVec 64) (dq : Iris.DFrac) (bs : List (BitVec 8)) :
    ownFrag (fragPtsTo addr dq bs) ⊢ |==> ownFrag (fragPtsTo addr .discard bs) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
  refine ⟨hregs, htpidr, ?_, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
  intro a c hc
  change ((fragPtsTo addr .discard bs).dataMem a) • (bf.dataMem a) = some c at hc
  by_cases hlen : bs.length ≤ 2 ^ 64
  · by_cases hidx : (a - addr).toNat < bs.length
    · let b : DiscreteVal (BitVec 8) := ⟨bs[(a - addr).toNat]'hidx⟩
      have hfrag_d : (fragPtsTo addr .discard bs).dataMem a =
          some (.inr (.discard, Iris.toAgree b)) := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte, b]
      have hfrag_q : (fragPtsTo addr dq bs).dataMem a =
          some (.inr (dq, Iris.toAgree b)) := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte, b]
      rw [hfrag_d] at hc
      cases hbfa : bf.dataMem a with
      | none =>
        rw [hbfa] at hc
        injection hc with hc_eq
        subst hc_eq
        have hold : ((fragPtsTo addr dq bs) • bf).dataMem a =
            some (.inr (dq, Iris.toAgree b)) := by
          change (fragPtsTo addr dq bs).dataMem a • bf.dataMem a = _
          rw [hfrag_q, hbfa]; rfl
        obtain ⟨_, b', hb', hnlf, hr8, hperm⟩ := hdata a _ hold
        refine ⟨Iris.DFrac.valid_discard, b', hb', hnlf, hr8, ?_⟩
        cases dq with
        | discard => exact hperm
        | own _ | ownDiscard _ => rw [hperm]; rfl
      | some c2 =>
        rw [hbfa] at hc
        have hold_cell : ((fragPtsTo addr dq bs) • bf).dataMem a =
            Iris.CMRA.op (some (.inr (dq, Iris.toAgree b) : DataCellUR)) (some c2) := by
          change (fragPtsTo addr dq bs).dataMem a • bf.dataMem a = _
          rw [hfrag_q, hbfa]
        cases c2 with
        | inl _ =>
          exact False.elim (hdata a .invalid hold_cell)
        | invalid =>
          exact False.elim (hdata a .invalid hold_cell)
        | inr p2 =>
          rcases p2 with ⟨dq2, ag2⟩
          injection hc with hc_eq
          subst hc_eq
          obtain ⟨hdq_op, b', hb', hnlf, hr8, hperm⟩ := hdata a _ hold_cell
          have hdq' : ✓ (Iris.DFrac.discard • dq2) :=
            Iris.CMRA.Discrete.discrete_valid
              (Iris.DFrac.update_discard 0 (some dq2) hdq_op.validN)
          refine ⟨hdq', b', hb', hnlf, hr8, ?_⟩
          cases dq2 with
          | discard =>
            change (s.mem.perm a).r = true
            cases dq with
            | discard => exact hperm
            | own _ | ownDiscard _ =>
              change s.mem.perm a = some Perm.rw at hperm
              rw [hperm]; rfl
          | own _ | ownDiscard _ =>
            change s.mem.perm a = some Perm.rw
            cases dq <;> exact hperm
    · have hfrag_d : (fragPtsTo addr .discard bs).dataMem a = none := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      have hfrag_q : (fragPtsTo addr dq bs).dataMem a = none := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      have heq : ((fragPtsTo addr dq bs) • bf).dataMem a = some c := by
        change (fragPtsTo addr dq bs).dataMem a • bf.dataMem a = some c
        rw [hfrag_q]; rw [hfrag_d] at hc; exact hc
      exact hdata a c heq
  · have heq_fn : (fragPtsTo addr .discard bs).dataMem a = (fragPtsTo addr dq bs).dataMem a := by
      simp only [fragPtsTo, hlen, ↓reduceIte]
    have heq : ((fragPtsTo addr dq bs) • bf).dataMem a = some c := by
      change (fragPtsTo addr dq bs).dataMem a • bf.dataMem a = some c
      rw [← heq_fn]; exact hc
    exact hdata a c heq

theorem ownFrag_fragPtsTo_uninit_of_full (addr : BitVec 64) (bs : List (BitVec 8)) :
    ownFrag (fragPtsTo addr (.own 1) bs) ⊢ |==> ownFrag (fragPtsToUninit addr bs.length) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  by_cases hlen : bs.length ≤ 2 ^ 64
  · rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
    refine ⟨hregs, htpidr, ?_, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
    intro a c hc
    change ((fragPtsToUninit addr bs.length).dataMem a) • (bf.dataMem a) = some c at hc
    by_cases hidx : (a - addr).toNat < bs.length
    · let b := bs[(a - addr).toNat]'hidx
      have hfrag_q : (fragPtsTo addr (.own 1) bs).dataMem a =
          some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk b))) := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte, b]
      have hcell : ∀ c0,
          Iris.CMRA.op (some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk b)) : DataCellUR))
            (bf.dataMem a) = some c0 → DataCellRel s.mem a c0 := by
        intro c0 hc0
        apply hdata a c0
        change (fragPtsTo addr (.own 1) bs).dataMem a • bf.dataMem a = some c0
        rw [hfrag_q]; exact hc0
      obtain ⟨hbfa, hperm, hnlf, _⟩ := dataCellRel_op_own_one_frame_none hcell
      have hfrag_u : (fragPtsToUninit addr bs.length).dataMem a =
          some (.inl (.excl (DiscreteVal.mk .uninit))) := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      rw [hfrag_u, hbfa] at hc
      injection hc with hc_eq
      subst hc_eq
      exact ⟨hperm, hnlf⟩
    · have hfrag_u : (fragPtsToUninit addr bs.length).dataMem a = none := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      have hfrag_q : (fragPtsTo addr (.own 1) bs).dataMem a = none := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      apply hdata a c
      change (fragPtsTo addr (.own 1) bs).dataMem a • bf.dataMem a = some c
      rw [hfrag_q]; rw [hfrag_u] at hc; exact hc
  · exfalso
    have hvf : ✓ (fragPtsTo addr (.own 1) bs • bf) := machineRelProp_valid hrel
    have hv1 : ✓ (fragPtsTo addr (.own 1) bs) := Iris.CMRA.valid_op_left hvf
    have hv0 : ✓ ((fragPtsTo addr (.own 1) bs).dataMem 0#64) := hv1.2.2.1 0#64
    have hfrag0 : (fragPtsTo addr (.own 1) bs).dataMem 0#64 =
        some (.inr (.discard, badAgreeByte)) := by
      simp [fragPtsTo, hlen]
    rw [hfrag0] at hv0
    have hv_ag : ✓ badAgreeByte := by
      have hv0n : ✓{0} (some (Iris.Csum.inr (Iris.DFrac.discard, badAgreeByte) : DataCellUR)) :=
        hv0.validN
      exact Iris.CMRA.Discrete.discrete_valid hv0n.2
    exact badAgreeByte_not_valid hv_ag

theorem ownFrag_fragAnonRange_drop (addr : BitVec 64) (len : Nat) :
    ownFrag (fragAnonRange addr len) ⊢ |==> ownFrag {} := by
  apply ownFrag_bupd_update
  intro s bf hrel
  have hbf : MachineRelProp s bf :=
    machineRelProp_mono hrel ⟨fragAnonRange addr len, Iris.CMRA.comm⟩
  have hunit : ({} : MachineFrag) = Iris.UCMRA.unit := rfl
  rw [hunit, Iris.UCMRA.unit_left_id]
  exact hbf

theorem ownFrag_fragPtsToUninit_lazyFree (addr : BitVec 64) (len : Nat) :
    ownFrag (fragPtsToUninit addr len) ⊢ |==> ownFrag (fragLazyFree addr len) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  by_cases hlen : len ≤ 2 ^ 64
  · rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl⟩
    refine ⟨hregs, htpidr, ?_, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl⟩
    intro a c hc
    change ((fragLazyFree addr len).dataMem a) • (bf.dataMem a) = some c at hc
    by_cases hidx : (a - addr).toNat < len
    · have hfu : (fragPtsToUninit addr len).dataMem a =
          some (.inl (.excl (DiscreteVal.mk .uninit))) := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      have hcell : ∀ c0,
          Iris.CMRA.op (some (.inl (.excl (DiscreteVal.mk .uninit)) : DataCellUR))
            (bf.dataMem a) = some c0 → DataCellRel s.mem a c0 := by
        intro c0 hc0
        apply hdata a c0
        change (fragPtsToUninit addr len).dataMem a • bf.dataMem a = some c0
        rw [hfu]; exact hc0
      obtain ⟨hbfa, hperm, _⟩ := dataCellRel_op_uninit_frame_none hcell
      have hfl : (fragLazyFree addr len).dataMem a =
          some (.inl (.excl (DiscreteVal.mk .lazyFree))) := by
        simp only [fragLazyFree, hlen, hidx, ↓reduceIte]
      rw [hfl, hbfa] at hc
      injection hc with hc_eq; subst hc_eq
      exact hperm
    · have hfu : (fragPtsToUninit addr len).dataMem a = none := by
        simp only [fragPtsToUninit, hlen, hidx, ↓reduceIte]
      have hfl : (fragLazyFree addr len).dataMem a = none := by
        simp only [fragLazyFree, hlen, hidx, ↓reduceIte]
      apply hdata a c
      change (fragPtsToUninit addr len).dataMem a • bf.dataMem a = some c
      rw [hfu]; rw [hfl] at hc; exact hc
  · exfalso
    have hr1 : MachineRelProp s (fragPtsToUninit addr len) := machineRelProp_mono hrel ⟨bf, rfl⟩
    have hd0 : (fragPtsToUninit addr len).dataMem 0#64 = some .invalid := by
      simp [fragPtsToUninit, hlen]
    exact hr1.2.2.1 0#64 .invalid hd0

theorem ownFrag_fragPtsTo_lazyFree_of_full (addr : BitVec 64) (bs : List (BitVec 8)) :
    ownFrag (fragPtsTo addr (.own 1) bs) ⊢ |==> ownFrag (fragLazyFree addr bs.length) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  by_cases hlen : bs.length ≤ 2 ^ 64
  · rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl⟩
    refine ⟨hregs, htpidr, ?_, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl⟩
    intro a c hc
    change ((fragLazyFree addr bs.length).dataMem a) • (bf.dataMem a) = some c at hc
    by_cases hidx : (a - addr).toNat < bs.length
    · let b := bs[(a - addr).toNat]'hidx
      have hfrag_q : (fragPtsTo addr (.own 1) bs).dataMem a =
          some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk b))) := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte, b]
      have hcell : ∀ c0,
          Iris.CMRA.op (some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk b)) : DataCellUR))
            (bf.dataMem a) = some c0 → DataCellRel s.mem a c0 := by
        intro c0 hc0
        apply hdata a c0
        change (fragPtsTo addr (.own 1) bs).dataMem a • bf.dataMem a = some c0
        rw [hfrag_q]; exact hc0
      obtain ⟨hbfa, hperm, _, _⟩ := dataCellRel_op_own_one_frame_none hcell
      have hfl : (fragLazyFree addr bs.length).dataMem a =
          some (.inl (.excl (DiscreteVal.mk .lazyFree))) := by
        simp only [fragLazyFree, hlen, hidx, ↓reduceIte]
      rw [hfl, hbfa] at hc
      injection hc with hc_eq; subst hc_eq
      exact hperm
    · have hfl : (fragLazyFree addr bs.length).dataMem a = none := by
        simp only [fragLazyFree, hlen, hidx, ↓reduceIte]
      have hfrag_q : (fragPtsTo addr (.own 1) bs).dataMem a = none := by
        simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
      apply hdata a c
      change (fragPtsTo addr (.own 1) bs).dataMem a • bf.dataMem a = some c
      rw [hfrag_q]; rw [hfl] at hc; exact hc
  · exfalso
    have hvf : ✓ (fragPtsTo addr (.own 1) bs • bf) := machineRelProp_valid hrel
    have hv1 : ✓ (fragPtsTo addr (.own 1) bs) := Iris.CMRA.valid_op_left hvf
    have hv0 : ✓ ((fragPtsTo addr (.own 1) bs).dataMem 0#64) := hv1.2.2.1 0#64
    have hfrag0 : (fragPtsTo addr (.own 1) bs).dataMem 0#64 =
        some (.inr (.discard, badAgreeByte)) := by
      simp [fragPtsTo, hlen]
    rw [hfrag0] at hv0
    have hv_ag : ✓ badAgreeByte := by
      have hv0n : ✓{0} (some (Iris.Csum.inr (Iris.DFrac.discard, badAgreeByte) : DataCellUR)) :=
        hv0.validN
      exact Iris.CMRA.Discrete.discrete_valid hv0n.2
    exact badAgreeByte_not_valid hv_ag

theorem ownFrag_fragBrkUnmapped_shrink {lo hi lo' hi' : Nat}
    (hlo : lo ≤ lo') (hmid : lo' ≤ hi') (hhi : hi' ≤ hi) :
    ownFrag (fragBrkUnmapped lo hi) ⊢ |==> ownFrag (fragBrkUnmapped lo' hi') := by
  apply ownFrag_bupd_update
  intro s bf hrel
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl⟩
  refine ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, ?_, hsa, hsas, hexcl⟩
  unfold VaSlotsRel at hva ⊢
  dsimp only [MachineFragFor.vaSlots] at hva ⊢
  rcases bf with ⟨_, _, _, _, _, ⟨_, _, _, _, _, _, _, _, _, ⟨g64, g2, g1, m512, m256, m64, _ | _⟩, _, _, _, _, _, _⟩⟩
  · obtain ⟨he_all, _, hhi_lim, hun⟩ := hva
    exact ⟨he_all, hmid, Nat.le_trans hhi hhi_lim,
      fun a ha_lo ha_hi => hun a (Nat.le_trans hlo ha_lo) (Nat.lt_of_lt_of_le ha_hi hhi)⟩
  · exact False.elim hva

theorem ownFrag_fragTpidr_persist (dq : Iris.DFrac) (tp : BitVec 64) :
    ownFrag (fragTpidr dq tp) ⊢ |==> ownFrag (fragTpidr .discard tp) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
  exact ⟨hregs, (dfracAgreeOptRel_op_persist htpidr).2, hdata, hcode, hanon, hbrk, hphys,
    hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩

theorem ownFrag_fragFsEntries_persist (dq : Iris.DFrac) (entries : FsPath → Option FsEntry) :
    ownFrag (fragFsEntries dq entries) ⊢ |==> ownFrag (fragFsEntries .discard entries) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
  exact ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys,
    hfds, hfdc, hstdin, hstdout, hstderr, (dfracAgreeOptRel_op_persist hfs).2, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩

theorem ownFrag_fragOracle_persist (dq : Iris.DFrac) (o : Arm64.Oracle) :
    ownFrag (fragOracle dq o) ⊢ |==> ownFrag (fragOracle .discard o) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
  exact ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys,
    hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, (dfracAgreeOptRel_op_persist horacle).2, horacleIdx⟩

theorem ownFrag_fragOracleIdx_mono {lb1 lb2 : Nat} (hle : lb2 ≤ lb1) :
    ownFrag (fragOracleIdx lb1) ⊢ |==> ownFrag (fragOracleIdx lb2) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx, hsm, hsp⟩
  obtain ⟨hbf_none, hlb1⟩ := exclOptRel_op_some_frame_none horacleIdx
  refine ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys,
    hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, ?_, hsm, hsp⟩
  change ExclOptRel (fun lb => lb ≤ s.oracleIdx)
    (Iris.CMRA.op (some (Iris.Excl.excl (DiscreteVal.mk lb2))) bf.os.oracleIdx)
  rw [hbf_none]
  exact Nat.le_trans hle hlb1

theorem ownFrag_fragFdOwn_persist (fd : BitVec 64) (dq : Iris.DFrac) (entry : FdEntry) :
    ownFrag (fragFdOwn fd dq entry) ⊢ |==> ownFrag (fragFdOwn fd .discard entry) := by
  apply ownFrag_bupd_update
  intro s bf hrel
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
  refine ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, ?_, hfdc, hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, horacle, horacleIdx⟩
  intro k x hx
  change ((fragFdOwn fd .discard entry).fds k) • (bf.fds k) = some x at hx
  by_cases h0 : (fd == 0#64) = true
  · have heq_fn : (fragFdOwn fd .discard entry).fds k = (fragFdOwn fd dq entry).fds k := by
      simp [fragFdOwn, h0]
    apply hfds k x
    change (fragFdOwn fd dq entry).fds k • bf.fds k = some x
    rw [← heq_fn]; exact hx
  · by_cases hk : k = fd
    · have hfrag_d : (fragFdOwn fd .discard entry).fds k =
          some (.discard, Iris.toAgree (DiscreteVal.mk entry)) := by
        simp [fragFdOwn, h0, hk]
      have hfrag_q : (fragFdOwn fd dq entry).fds k =
          some (dq, Iris.toAgree (DiscreteVal.mk entry)) := by
        simp [fragFdOwn, h0, hk]
      rw [hfrag_d] at hx
      cases hbfk : bf.fds k with
      | none =>
        rw [hbfk] at hx
        injection hx with hx_eq
        subst hx_eq
        have hold : ((fragFdOwn fd dq entry) • bf).fds k =
            some (dq, Iris.toAgree (DiscreteVal.mk entry)) := by
          change (fragFdOwn fd dq entry).fds k • bf.fds k = _
          rw [hfrag_q, hbfk]; rfl
        obtain ⟨hne, _, e', he', hsfd⟩ := hfds k _ hold
        exact ⟨hne, Iris.DFrac.valid_discard, e', he', hsfd⟩
      | some p2 =>
        rcases p2 with ⟨dq2, ag2⟩
        rw [hbfk] at hx
        injection hx with hx_eq
        subst hx_eq
        have hold : ((fragFdOwn fd dq entry) • bf).fds k =
            some (dq • dq2, Iris.CMRA.op (Iris.toAgree (DiscreteVal.mk entry)) ag2) := by
          change (fragFdOwn fd dq entry).fds k • bf.fds k = _
          rw [hfrag_q, hbfk]; rfl
        obtain ⟨hne, hdq_op, e', he', hsfd⟩ := hfds k _ hold
        have hdq' : ✓ (Iris.DFrac.discard • dq2) :=
          Iris.CMRA.Discrete.discrete_valid
            (Iris.DFrac.update_discard 0 (some dq2) hdq_op.validN)
        exact ⟨hne, hdq', e', he', hsfd⟩
    · have hfrag_d : (fragFdOwn fd .discard entry).fds k = none := by
        simp [fragFdOwn, h0, hk]
      have hfrag_q : (fragFdOwn fd dq entry).fds k = none := by
        simp [fragFdOwn, h0, hk]
      apply hfds k x
      change (fragFdOwn fd dq entry).fds k • bf.fds k = some x
      rw [hfrag_q]; rw [hfrag_d] at hx; exact hx

theorem machineRelProp_fragPtsTo_read8 {s : State} {addr : BitVec 64} {dq : Iris.DFrac}
    {bs : List (BitVec 8)} (hrel : MachineRelProp s (fragPtsTo addr dq bs)) :
    bs.length ≤ 2 ^ 64 ∧
      ∀ (i : Nat) (hi : i < bs.length),
        s.mem.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi := by
  by_cases hlen : bs.length ≤ 2 ^ 64
  · refine ⟨hlen, fun i hi => ?_⟩
    have hi_lt : i < 2 ^ 64 := Nat.lt_of_lt_of_le hi hlen
    let a := addr + BitVec.ofNat 64 i
    have hsub : (a - addr).toNat = i := by
      have ha : a - addr = BitVec.ofNat 64 i := by
        dsimp only [a]
        rw [BitVec.add_comm addr, BitVec.add_sub_cancel]
      rw [ha, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hi_lt]
    have hidx : (a - addr).toNat < bs.length := by rw [hsub]; exact hi
    have hfrag : (fragPtsTo addr dq bs).dataMem a =
        some (.inr (dq, Iris.toAgree (DiscreteVal.mk (bs[(a - addr).toNat]'hidx)))) := by
      simp only [fragPtsTo, hlen, hidx, ↓reduceIte, ↓reduceDIte]
    obtain ⟨_, b', hb', _, hr8, _⟩ := hrel.2.2.1 a _ hfrag
    have heq : (⟨bs[(a - addr).toNat]'hidx⟩ : DiscreteVal (BitVec 8)) = ⟨b'⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hb')
    cases heq
    rw [hr8]
    congr 1
  · exfalso
    have hv1 : ✓ (fragPtsTo addr dq bs) := machineRelProp_valid hrel
    have hv0 : ✓ ((fragPtsTo addr dq bs).dataMem 0#64) := hv1.2.2.1 0#64
    have hfrag0 : (fragPtsTo addr dq bs).dataMem 0#64 =
        some (.inr (.discard, badAgreeByte)) := by
      simp [fragPtsTo, hlen]
    rw [hfrag0] at hv0
    have hv_ag : ✓ badAgreeByte :=
      Iris.CMRA.Discrete.discrete_valid (hv0.validN).2
    exact badAgreeByte_not_valid hv_ag

theorem ownFrag_fragPtsTo_agree {addr : BitVec 64} {dq1 dq2 : Iris.DFrac}
    {bs1 bs2 : List (BitVec 8)} (hlen_eq : bs1.length = bs2.length) :
    iprop(ownFrag (fragPtsTo addr dq1 bs1) ∗ ownFrag (fragPtsTo addr dq2 bs2)) ⊢
      ⌜bs1 = bs2⌝ := by
  rw [← ownFrag_op]
  apply ownFrag_pure_of_rel
  intro s hrel
  have h1 : MachineRelProp s (fragPtsTo addr dq1 bs1) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have h2 : MachineRelProp s (fragPtsTo addr dq2 bs2) :=
    machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  obtain ⟨_, hr1⟩ := machineRelProp_fragPtsTo_read8 h1
  obtain ⟨_, hr2⟩ := machineRelProp_fragPtsTo_read8 h2
  exact List.ext_getElem hlen_eq fun i hi1 hi2 => (hr1 i hi1).symm.trans (hr2 i hi2)

theorem ownFrag_fragPtsTo_disjoint_full {addr : BitVec 64} {dq : Iris.DFrac}
    {bs1 bs2 : List (BitVec 8)} (h1 : 0 < bs1.length) (h2 : 0 < bs2.length) :
    iprop(ownFrag (fragPtsTo addr (.own 1) bs1) ∗ ownFrag (fragPtsTo addr dq bs2)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  have hr1 : MachineRelProp s (fragPtsTo addr (.own 1) bs1) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have hr2 : MachineRelProp s (fragPtsTo addr dq bs2) :=
    machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  obtain ⟨hlen1, _⟩ := machineRelProp_fragPtsTo_read8 hr1
  obtain ⟨hlen2, _⟩ := machineRelProp_fragPtsTo_read8 hr2
  have hidx1 : (addr - addr).toNat < bs1.length := by simp [BitVec.sub_self, h1]
  have hidx2 : (addr - addr).toNat < bs2.length := by simp [BitVec.sub_self, h2]
  have hf1 : (fragPtsTo addr (.own 1) bs1).dataMem addr =
      some (.inr (.own 1, Iris.toAgree (DiscreteVal.mk (bs1[(addr - addr).toNat]'hidx1)))) := by
    simp only [fragPtsTo, hlen1, hidx1, ↓reduceIte, ↓reduceDIte]
  have hf2 : (fragPtsTo addr dq bs2).dataMem addr =
      some (.inr (dq, Iris.toAgree (DiscreteVal.mk (bs2[(addr - addr).toNat]'hidx2)))) := by
    simp only [fragPtsTo, hlen2, hidx2, ↓reduceIte, ↓reduceDIte]
  have hv : ✓ ((fragPtsTo addr (.own 1) bs1 • fragPtsTo addr dq bs2).dataMem addr) :=
    (machineRelProp_valid hrel).2.2.1 addr
  change ✓ ((fragPtsTo addr (.own 1) bs1).dataMem addr • (fragPtsTo addr dq bs2).dataMem addr) at hv
  rw [hf1, hf2] at hv
  exact Iris.DFrac.own_whole_exclusive.exclusive0_l dq (hv.validN).1

private theorem bv64_toNat_sub_of_le {x y : BitVec 64} (h : y.toNat ≤ x.toNat) :
    (x - y).toNat = x.toNat - y.toNat := by
  have hx := x.isLt
  have hy := y.isLt
  rw [BitVec.toNat_sub]
  have heq : 2 ^ 64 - y.toNat + x.toNat = (x.toNat - y.toNat) + 1 * 2 ^ 64 := by omega
  rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]

theorem ownFrag_fragPtsToUninit_disjoint_ptsTo {a1 a2 : BitVec 64} {n1 : Nat}
    {dq : Iris.DFrac} {bs : List (BitVec 8)} :
    iprop(ownFrag (fragPtsToUninit a1 n1) ∗ ownFrag (fragPtsTo a2 dq bs)) ⊢
      ⌜n1 = 0 ∨ bs.length = 0 ∨ a1.toNat + n1 ≤ a2.toNat ∨ a2.toNat + bs.length ≤ a1.toNat⌝ := by
  rw [← ownFrag_op]
  apply ownFrag_pure_of_rel
  intro s hrel
  by_cases hn1 : n1 = 0
  · exact Or.inl hn1
  · by_cases hbs : bs.length = 0
    · exact Or.inr (Or.inl hbs)
    · by_cases h12 : a1.toNat + n1 ≤ a2.toNat
      · exact Or.inr (Or.inr (Or.inl h12))
      · by_cases h21 : a2.toNat + bs.length ≤ a1.toNat
        · exact Or.inr (Or.inr (Or.inr h21))
        · exfalso
          have hr1 : MachineRelProp s (fragPtsToUninit a1 n1) :=
            machineRelProp_mono hrel ⟨_, rfl⟩
          have hr2 : MachineRelProp s (fragPtsTo a2 dq bs) :=
            machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
          obtain ⟨hlen2, _⟩ := machineRelProp_fragPtsTo_read8 hr2
          by_cases hlen1 : n1 ≤ 2 ^ 64
          · let a : BitVec 64 := if a1.toNat ≤ a2.toNat then a2 else a1
            have hidx1 : (a - a1).toNat < n1 := by
              dsimp only [a]
              by_cases hle : a1.toNat ≤ a2.toNat
              · simp only [hle, ↓reduceIte]
                rw [bv64_toNat_sub_of_le hle]
                omega
              · simp only [hle, ↓reduceIte, BitVec.sub_self]
                change 0 < n1
                omega
            have hidx2 : (a - a2).toNat < bs.length := by
              dsimp only [a]
              by_cases hle : a1.toNat ≤ a2.toNat
              · simp only [hle, ↓reduceIte, BitVec.sub_self]
                change 0 < bs.length
                omega
              · simp only [hle, ↓reduceIte]
                have hle2 : a2.toNat ≤ a1.toNat := by omega
                rw [bv64_toNat_sub_of_le hle2]
                omega
            have hf1 : (fragPtsToUninit a1 n1).dataMem a =
                some (.inl (.excl (DiscreteVal.mk .uninit))) := by
              simp only [fragPtsToUninit, hlen1, hidx1, ↓reduceIte]
            have hf2 : (fragPtsTo a2 dq bs).dataMem a =
                some (.inr (dq, Iris.toAgree (DiscreteVal.mk (bs[(a - a2).toNat]'hidx2)))) := by
              simp only [fragPtsTo, hlen2, hidx2, ↓reduceIte, ↓reduceDIte]
            have hv : ✓ ((fragPtsToUninit a1 n1 • fragPtsTo a2 dq bs).dataMem a) :=
              (machineRelProp_valid hrel).2.2.1 a
            change ✓ ((fragPtsToUninit a1 n1).dataMem a • (fragPtsTo a2 dq bs).dataMem a) at hv
            rw [hf1, hf2] at hv
            exact hv
          · have hd0 : (fragPtsToUninit a1 n1).dataMem 0#64 = some .invalid := by
              simp [fragPtsToUninit, hlen1]
            exact hr1.2.2.1 0#64 .invalid hd0

theorem ownFrag_fragCodeAt_disjoint_ptsTo_own {addr : BitVec 64} {q : Iris.Qp}
    {bs1 bs2 : List (BitVec 8)} (h1 : 0 < bs1.length) (h2 : 0 < bs2.length) :
    iprop(ownFrag (fragCodeAt addr bs1) ∗ ownFrag (fragPtsTo addr (.own q) bs2)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  have hr1 : MachineRelProp s (fragCodeAt addr bs1) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have hr2 : MachineRelProp s (fragPtsTo addr (.own q) bs2) :=
    machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  obtain ⟨hlen2, _⟩ := machineRelProp_fragPtsTo_read8 hr2
  by_cases hlen1 : bs1.length ≤ 2 ^ 64
  · have hidx1 : (addr - addr).toNat < bs1.length := by simp [BitVec.sub_self, h1]
    have hidx2 : (addr - addr).toNat < bs2.length := by simp [BitVec.sub_self, h2]
    have hc1 : (fragCodeAt addr bs1).codeMem addr =
        some (Iris.toAgree (DiscreteVal.mk (bs1[(addr - addr).toNat]'hidx1))) := by
      simp only [fragCodeAt, hlen1, hidx1, ↓reduceIte, ↓reduceDIte]
    have hd2 : (fragPtsTo addr (.own q) bs2).dataMem addr =
        some (.inr (.own q, Iris.toAgree (DiscreteVal.mk (bs2[(addr - addr).toNat]'hidx2)))) := by
      simp only [fragPtsTo, hlen2, hidx2, ↓reduceIte, ↓reduceDIte]
    obtain ⟨_, _, hperm_rx, _, _⟩ := hr1.2.2.2.1 addr _ hc1
    obtain ⟨_, _, _, _, _, hperm_rw⟩ := hr2.2.2.1 addr _ hd2
    change s.mem.perm addr = some Perm.rw at hperm_rw
    rw [hperm_rx] at hperm_rw
    cases hperm_rw
  · have hv1 : ✓ ((fragCodeAt addr bs1).codeMem 0#64) :=
      (machineRelProp_valid hr1).2.2.2.1 0#64
    have hc0 : (fragCodeAt addr bs1).codeMem 0#64 = some badAgreeByte := by
      simp [fragCodeAt, hlen1]
    rw [hc0] at hv1
    exact badAgreeByte_not_valid (Iris.CMRA.Discrete.discrete_valid hv1.validN)

theorem ownFrag_fragCodeAt_disjoint_uninit {addr : BitVec 64}
    {bs : List (BitVec 8)} {n : Nat} (h1 : 0 < bs.length) (h2 : 0 < n) :
    iprop(ownFrag (fragCodeAt addr bs) ∗ ownFrag (fragPtsToUninit addr n)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  have hr1 : MachineRelProp s (fragCodeAt addr bs) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have hr2 : MachineRelProp s (fragPtsToUninit addr n) :=
    machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  by_cases hlen1 : bs.length ≤ 2 ^ 64
  · by_cases hlen2 : n ≤ 2 ^ 64
    · have hidx1 : (addr - addr).toNat < bs.length := by simp [BitVec.sub_self, h1]
      have hidx2 : (addr - addr).toNat < n := by simp [BitVec.sub_self, h2]
      have hc1 : (fragCodeAt addr bs).codeMem addr =
          some (Iris.toAgree (DiscreteVal.mk (bs[(addr - addr).toNat]'hidx1))) := by
        simp only [fragCodeAt, hlen1, hidx1, ↓reduceIte, ↓reduceDIte]
      have hd2 : (fragPtsToUninit addr n).dataMem addr =
          some (.inl (.excl (DiscreteVal.mk .uninit))) := by
        simp only [fragPtsToUninit, hlen2, hidx2, ↓reduceIte]
      obtain ⟨_, _, hperm_rx, _, _⟩ := hr1.2.2.2.1 addr _ hc1
      have hperm_rw : s.mem.perm addr = some Perm.rw := (hr2.2.2.1 addr _ hd2).1
      rw [hperm_rx] at hperm_rw
      cases hperm_rw
    · have hd0 : (fragPtsToUninit addr n).dataMem 0#64 = some .invalid := by
        simp [fragPtsToUninit, hlen2]
      exact hr2.2.2.1 0#64 .invalid hd0
  · have hv1 : ✓ ((fragCodeAt addr bs).codeMem 0#64) :=
      (machineRelProp_valid hr1).2.2.2.1 0#64
    have hc0 : (fragCodeAt addr bs).codeMem 0#64 = some badAgreeByte := by
      simp [fragCodeAt, hlen1]
    rw [hc0] at hv1
    exact badAgreeByte_not_valid (Iris.CMRA.Discrete.discrete_valid hv1.validN)

theorem ownFrag_fragCodeAt_disjoint_protNone {addr : BitVec 64}
    {bs : List (BitVec 8)} {n : Nat} (h1 : 0 < bs.length) (h2 : 0 < n) :
    iprop(ownFrag (fragCodeAt addr bs) ∗ ownFrag (fragProtNone addr n)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  have hr1 : MachineRelProp s (fragCodeAt addr bs) :=
    machineRelProp_mono hrel ⟨_, rfl⟩
  have hr2 : MachineRelProp s (fragProtNone addr n) :=
    machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  by_cases hlen1 : bs.length ≤ 2 ^ 64
  · by_cases hlen2 : n ≤ 2 ^ 64
    · have hidx1 : (addr - addr).toNat < bs.length := by simp [BitVec.sub_self, h1]
      have hidx2 : (addr - addr).toNat < n := by simp [BitVec.sub_self, h2]
      have hc1 : (fragCodeAt addr bs).codeMem addr =
          some (Iris.toAgree (DiscreteVal.mk (bs[(addr - addr).toNat]'hidx1))) := by
        simp only [fragCodeAt, hlen1, hidx1, ↓reduceIte, ↓reduceDIte]
      have hd2 : (fragProtNone addr n).dataMem addr =
          some (.inl (.excl (DiscreteVal.mk .protNone))) := by
        simp only [fragProtNone, hlen2, hidx2, ↓reduceIte]
      obtain ⟨_, _, hperm_rx, _, _⟩ := hr1.2.2.2.1 addr _ hc1
      have hperm_pn : s.mem.perm addr = some Perm.protNone := (hr2.2.2.1 addr _ hd2).1
      rw [hperm_rx] at hperm_pn
      cases hperm_pn
    · have hd0 : (fragProtNone addr n).dataMem 0#64 = some .invalid := by
        simp [fragProtNone, hlen2]
      exact hr2.2.2.1 0#64 .invalid hd0
  · have hv1 : ✓ ((fragCodeAt addr bs).codeMem 0#64) :=
      (machineRelProp_valid hr1).2.2.2.1 0#64
    have hc0 : (fragCodeAt addr bs).codeMem 0#64 = some badAgreeByte := by
      simp [fragCodeAt, hlen1]
    rw [hc0] at hv1
    exact badAgreeByte_not_valid (Iris.CMRA.Discrete.discrete_valid hv1.validN)

theorem ownFrag_fragTpidr_agree {dq1 dq2 : Iris.DFrac} {tp1 tp2 : BitVec 64} :
    iprop(ownFrag (fragTpidr dq1 tp1) ∗ ownFrag (fragTpidr dq2 tp2)) ⊢ ⌜tp1 = tp2⌝ := by
  rw [← ownFrag_op]
  apply ownFrag_pure_of_rel
  intro s hrel
  have hr1 : MachineRelProp s (fragTpidr dq1 tp1) := machineRelProp_mono hrel ⟨_, rfl⟩
  have hr2 : MachineRelProp s (fragTpidr dq2 tp2) := machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  have heq1 : (⟨tp1⟩ : DiscreteVal (BitVec 64)) = ⟨s.tpidrEl0⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hr1.2.1.2)
  have heq2 : (⟨tp2⟩ : DiscreteVal (BitVec 64)) = ⟨s.tpidrEl0⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hr2.2.1.2)
  cases heq1; cases heq2; rfl

theorem ownFrag_fragFsEntries_agree {dq1 dq2 : Iris.DFrac}
    {e1 e2 : FsPath → Option FsEntry} :
    iprop(ownFrag (fragFsEntries dq1 e1) ∗ ownFrag (fragFsEntries dq2 e2)) ⊢ ⌜e1 = e2⌝ := by
  rw [← ownFrag_op]
  apply ownFrag_pure_of_rel
  intro s hrel
  have hr1 : MachineRelProp s (fragFsEntries dq1 e1) := machineRelProp_mono hrel ⟨_, rfl⟩
  have hr2 : MachineRelProp s (fragFsEntries dq2 e2) := machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, hfs1, _, _, _, _, _, _⟩ := hr1
  obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, hfs2, _, _, _, _, _, _⟩ := hr2
  have heq1 : (⟨e1⟩ : DiscreteVal (FsPath → Option FsEntry)) = ⟨s.fs.entries⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hfs1.2)
  have heq2 : (⟨e2⟩ : DiscreteVal (FsPath → Option FsEntry)) = ⟨s.fs.entries⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hfs2.2)
  cases heq1; cases heq2; rfl

theorem ownFrag_fragOracle_agree {dq1 dq2 : Iris.DFrac}
    {o1 o2 : Arm64.Oracle} :
    iprop(ownFrag (fragOracle dq1 o1) ∗ ownFrag (fragOracle dq2 o2)) ⊢ ⌜o1 = o2⌝ := by
  rw [← ownFrag_op]
  apply ownFrag_pure_of_rel
  intro s hrel
  have hr1 : MachineRelProp s (fragOracle dq1 o1) := machineRelProp_mono hrel ⟨_, rfl⟩
  have hr2 : MachineRelProp s (fragOracle dq2 o2) := machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, ho1, _⟩ := hr1
  obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, ho2, _⟩ := hr2
  have heq1 : (⟨o1⟩ : DiscreteVal Arm64.Oracle) = ⟨s.oracle⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) ho1.2)
  have heq2 : (⟨o2⟩ : DiscreteVal Arm64.Oracle) = ⟨s.oracle⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) ho2.2)
  cases heq1; cases heq2; rfl

theorem ownFrag_fragOracleIdx_disjoint {i1 i2 : Nat} :
    iprop(ownFrag (fragOracleIdx i1) ∗ ownFrag (fragOracleIdx i2)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, hidx, _, _⟩ := hrel
  exact hidx

theorem ownFrag_fragSigActions_disjoint {a1 a2 : BitVec 32 → SigAction} :
    iprop(ownFrag (fragSigActions a1) ∗ ownFrag (fragSigActions a2)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  exact hrel.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1

theorem ownFrag_fragSigAltStack_disjoint {s1 s2 : SigAltStack} :
    iprop(ownFrag (fragSigAltStack s1) ∗ ownFrag (fragSigAltStack s2)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  exact hrel.2.2.2.2.2.2.2.2.2.2.2.2.2.2.2.1

theorem ownFrag_fragSigMask_disjoint {m1 m2 : BitVec 64} :
    iprop(ownFrag (fragSigMask m1) ∗ ownFrag (fragSigMask m2)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, hsm, _⟩ := hrel
  exact hsm

theorem ownFrag_fragSigPending_disjoint {p1 p2 : BitVec 64} :
    iprop(ownFrag (fragSigPending p1) ∗ ownFrag (fragSigPending p2)) ⊢ False := by
  rw [← ownFrag_op]
  apply ownFrag_invalid
  intro s hrel
  obtain ⟨_, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, _, hsp⟩ := hrel
  exact hsp

theorem ownFrag_fragFdOwn_agree {fd : BitVec 64} {dq1 dq2 : Iris.DFrac}
    {e1 e2 : FdEntry} :
    iprop(ownFrag (fragFdOwn fd dq1 e1) ∗ ownFrag (fragFdOwn fd dq2 e2)) ⊢ ⌜e1 = e2⌝ := by
  rw [← ownFrag_op]
  apply ownFrag_pure_of_rel
  intro s hrel
  have hr1 : MachineRelProp s (fragFdOwn fd dq1 e1) := machineRelProp_mono hrel ⟨_, rfl⟩
  have hr2 : MachineRelProp s (fragFdOwn fd dq2 e2) := machineRelProp_mono hrel ⟨_, Iris.CMRA.comm⟩
  by_cases h0 : (fd == 0#64) = true
  · exfalso
    have hfd0 : (fragFdOwn fd dq1 e1).fds 0#64 = some (.discard, badAgreeFd) := by
      simp [fragFdOwn, h0]
    obtain ⟨hne, _⟩ := hr1.2.2.2.2.2.2.2.1 0#64 _ hfd0
    exact hne rfl
  · have hfd1 : (fragFdOwn fd dq1 e1).fds fd =
        some (dq1, Iris.toAgree (DiscreteVal.mk e1)) := by
      simp [fragFdOwn, h0]
    have hfd2 : (fragFdOwn fd dq2 e2).fds fd =
        some (dq2, Iris.toAgree (DiscreteVal.mk e2)) := by
      simp [fragFdOwn, h0]
    obtain ⟨_, _, x1, hx1, hs1⟩ := hr1.2.2.2.2.2.2.2.1 fd _ hfd1
    obtain ⟨_, _, x2, hx2, hs2⟩ := hr2.2.2.2.2.2.2.2.1 fd _ hfd2
    have heq1 : (⟨e1⟩ : DiscreteVal FdEntry) = ⟨x1⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hx1)
    have heq2 : (⟨e2⟩ : DiscreteVal FdEntry) = ⟨x2⟩ :=
      Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hx2)
    cases heq1; cases heq2
    rw [hs1] at hs2
    injection hs2

/-! ## Concrete Ghost Camera Updates (`GhostSchemaRaw`) -/

theorem excl_update {α : Type} (v v' : α) :
    (Iris.Excl.excl (DiscreteVal.mk v)) ~~> (Iris.Excl.excl (DiscreteVal.mk v')) := by
  intro n mz h
  cases mz with
  | none => trivial
  | some z => cases z <;> exact False.elim h

theorem dfrac_agree_persist_update {α : Type} (dq : Iris.DFrac) (v : α) :
    ((dq, Iris.toAgree (DiscreteVal.mk v)) : Iris.DFrac × Iris.Agree (DiscreteVal α)) ~~>
      (Iris.DFrac.discard, Iris.toAgree (DiscreteVal.mk v)) := by
  intro n mz h
  cases mz with
  | none => exact ⟨Iris.DFrac.valid_discard.validN, Iris.Agree.toAgree_validN⟩
  | some p =>
    rcases p with ⟨dq2, ag2⟩
    exact ⟨Iris.DFrac.update_discard n (some dq2) h.1, h.2⟩

theorem dfrac_agree_own_one_update {α : Type} (v v' : α) :
    ((Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v)) :
      Iris.DFrac × Iris.Agree (DiscreteVal α)) ~~>
      (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v')) := by
  intro n mz h
  cases mz with
  | none => exact ⟨Iris.DFrac.valid_own_one.validN, Iris.Agree.toAgree_validN⟩
  | some p =>
    rcases p with ⟨dq2, _⟩
    exact False.elim (Iris.DFrac.own_whole_exclusive.exclusive0_l dq2 (Iris.CMRA.validN_of_le (Nat.zero_le n) h.1))

theorem natMap_auth_empty_valid :
    ✓ (●V (DiscreteVal.mk (fun _ : Nat => (none : Option (List (BitVec 8))))) :
        View NatMapViewRel) := by
  refine ⟨Iris.DFrac.valid_own_one, fun _ => ⟨⟨fun _ => none⟩, .rfl, ?_⟩⟩
  intro _ _ h
  cases h

theorem natMap_insert_update (m : Nat → Option (List (BitVec 8))) (k : Nat)
    (v : List (BitVec 8)) (hfresh : m k = none) :
    (●V (DiscreteVal.mk m) : View NatMapViewRel) ~~>
      Iris.CMRA.op
        (●V (DiscreteVal.mk (fun k' => if k' = k then some v else m k')) : View NatMapViewRel)
        (◯V (Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v)))) := by
  have hunit : (●V (DiscreteVal.mk m) : View NatMapViewRel) =
      Iris.CMRA.op (●V (DiscreteVal.mk m)) (◯V (Iris.UCMRA.unit : NatMapFragUR)) := by
    rfl
  rw [hunit]
  refine View.auth_one_op_frag_update (R := NatMapViewRel) fun _ bf hrel k' x hx => ?_
  have hbfk : bf.car k = none := by
    cases hc : bf.car k with
    | none => rfl
    | some y =>
      have hl : ((Iris.UCMRA.unit : NatMapFragUR) • bf).car k = some y := by
        rw [Iris.UCMRA.unit_left_id]; exact hc
      obtain ⟨_, v0, _, hm0⟩ := hrel k y hl
      change m k = some v0 at hm0
      rw [hfresh] at hm0
      cases hm0
  change (((Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v))).car k') •
    (bf.car k')) = some x at hx
  by_cases heq : k = k'
  · subst heq
    rw [Iris.GenMap.singleton_map_in, hbfk] at hx
    injection hx with hx_eq
    subst hx_eq
    exact ⟨Iris.DFrac.valid_own_one, v, rfl, by simp⟩
  · have hne : k' ≠ k := Ne.symm heq
    rw [Iris.GenMap.singleton_map_none hne] at hx
    have hl : ((Iris.UCMRA.unit : NatMapFragUR) • bf).car k' = some x := by
      rw [Iris.UCMRA.unit_left_id]
      cases hbfk' : bf.car k' with
      | none => rw [hbfk'] at hx; cases hx
      | some y => rw [hbfk'] at hx; exact hx
    obtain ⟨hdq, v0, hag, hm0⟩ := hrel k' x hl
    change m k' = some v0 at hm0
    exact ⟨hdq, v0, hag, by simp [hne, hm0]⟩

theorem natMap_update_key (m : Nat → Option (List (BitVec 8))) (k : Nat)
    (v v' : List (BitVec 8)) :
    Iris.CMRA.op (●V (DiscreteVal.mk m) : View NatMapViewRel)
      (◯V (Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v)))) ~~>
      Iris.CMRA.op
        (●V (DiscreteVal.mk (fun k' => if k' = k then some v' else m k')) : View NatMapViewRel)
        (◯V (Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v')))) := by
  refine View.auth_one_op_frag_update (R := NatMapViewRel) fun _ bf hrel k' x hx => ?_
  have hbfk : bf.car k = none := by
    cases hc : bf.car k with
    | none => rfl
    | some p2 =>
      rcases p2 with ⟨dq2, ag2⟩
      have hl : ((Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v))) • bf).car k =
          some (Iris.DFrac.own 1 • dq2, Iris.CMRA.op (Iris.toAgree (DiscreteVal.mk v)) ag2) := by
        change (Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v))).car k •
          bf.car k = _
        rw [Iris.GenMap.singleton_map_in, hc]; rfl
      obtain ⟨hdq, _⟩ := hrel k _ hl
      exact False.elim (Iris.DFrac.own_whole_exclusive.exclusive0_l dq2 hdq.validN)
  change (((Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v'))).car k') •
    (bf.car k')) = some x at hx
  by_cases heq : k = k'
  · subst heq
    rw [Iris.GenMap.singleton_map_in, hbfk] at hx
    injection hx with hx_eq
    subst hx_eq
    exact ⟨Iris.DFrac.valid_own_one, v', rfl, by simp⟩
  · have hne : k' ≠ k := Ne.symm heq
    rw [Iris.GenMap.singleton_map_none hne] at hx
    have hl : ((Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v))) • bf).car k' =
        some x := by
      change (Iris.GenMap.singleton k (Iris.DFrac.own 1, Iris.toAgree (DiscreteVal.mk v))).car k' •
        bf.car k' = some x
      rw [Iris.GenMap.singleton_map_none hne]
      exact hx
    obtain ⟨hdq, v0, hag, hm0⟩ := hrel k' x hl
    change m k' = some v0 at hm0
    exact ⟨hdq, v0, hag, by simp [hne, hm0]⟩

theorem natMap_lookup_validN_zero {dqa dqf : Iris.DFrac}
    {m : Nat → Option (List (BitVec 8))} {k : Nat} {v : List (BitVec 8)}
    (hv : ✓{0} (Iris.CMRA.op (View.Auth dqa (DiscreteVal.mk m) : View NatMapViewRel)
      (◯V (Iris.GenMap.singleton k (dqf, Iris.toAgree (DiscreteVal.mk v)))))) :
    m k = some v := by
  obtain ⟨_, a', ha', hrel⟩ := hv
  have hm_eq : (⟨m⟩ : NatMapAuthCarrier) = a' := Iris.toAgree.inj ha'
  subst hm_eq
  have hl : ((Iris.UCMRA.unit : NatMapFragUR) •
      Iris.GenMap.singleton k (dqf, Iris.toAgree (DiscreteVal.mk v))).car k =
      some (dqf, Iris.toAgree (DiscreteVal.mk v)) := by
    rw [Iris.UCMRA.unit_left_id, Iris.GenMap.singleton_map_in]
  obtain ⟨_, v', hv', hmk⟩ := hrel k _ hl
  have hveq : (⟨v⟩ : DiscreteVal (List (BitVec 8))) = ⟨v'⟩ :=
    Iris.toAgree.inj (Iris.OFE.Dist.of_eq (n := 0) hv')
  cases hveq
  exact hmk

theorem natMap_frag_persist_update (k : Nat) (dq : Iris.DFrac) (v : List (BitVec 8)) :
    (◯V (Iris.GenMap.singleton k (dq, Iris.toAgree (DiscreteVal.mk v))) : View NatMapViewRel) ~~>
      ◯V (Iris.GenMap.singleton k (Iris.DFrac.discard, Iris.toAgree (DiscreteVal.mk v))) := by
  refine View.frag_update fun a _ bf hrel k' x hx => ?_
  change (((Iris.GenMap.singleton k (Iris.DFrac.discard, Iris.toAgree (DiscreteVal.mk v))).car k') •
    (bf.car k')) = some x at hx
  by_cases heq : k = k'
  · subst heq
    rw [Iris.GenMap.singleton_map_in] at hx
    cases hbfk : bf.car k with
    | none =>
      rw [hbfk] at hx
      injection hx with hx_eq
      subst hx_eq
      have hl : ((Iris.GenMap.singleton k (dq, Iris.toAgree (DiscreteVal.mk v))) • bf).car k =
          some (dq, Iris.toAgree (DiscreteVal.mk v)) := by
        change (Iris.GenMap.singleton k (dq, Iris.toAgree (DiscreteVal.mk v))).car k •
          bf.car k = _
        rw [Iris.GenMap.singleton_map_in, hbfk]; rfl
      obtain ⟨_, v0, hag, hm0⟩ := hrel k _ hl
      exact ⟨Iris.DFrac.valid_discard, v0, hag, hm0⟩
    | some p2 =>
      rcases p2 with ⟨dq2, ag2⟩
      rw [hbfk] at hx
      injection hx with hx_eq
      subst hx_eq
      have hl : ((Iris.GenMap.singleton k (dq, Iris.toAgree (DiscreteVal.mk v))) • bf).car k =
          some (dq • dq2, Iris.CMRA.op (Iris.toAgree (DiscreteVal.mk v)) ag2) := by
        change (Iris.GenMap.singleton k (dq, Iris.toAgree (DiscreteVal.mk v))).car k •
          bf.car k = _
        rw [Iris.GenMap.singleton_map_in, hbfk]; rfl
      obtain ⟨hdq_op, v0, hag, hm0⟩ := hrel k _ hl
      have hdq' : ✓ (Iris.DFrac.discard • dq2) :=
        Iris.CMRA.Discrete.discrete_valid (Iris.DFrac.update_discard 0 (some dq2) hdq_op.validN)
      exact ⟨hdq', v0, hag, hm0⟩
  · have hne : k' ≠ k := Ne.symm heq
    rw [Iris.GenMap.singleton_map_none hne] at hx
    have hl : ((Iris.GenMap.singleton k (dq, Iris.toAgree (DiscreteVal.mk v))) • bf).car k' =
        some x := by
      change (Iris.GenMap.singleton k (dq, Iris.toAgree (DiscreteVal.mk v))).car k' •
        bf.car k' = some x
      rw [Iris.GenMap.singleton_map_none hne]
      exact hx
    exact hrel k' x hl

/-! ## Generic Pluggable OS Resource Algebra (`CpuRelProp`, `WorldURFor`, `linuxWorld`) -/

/-- For Linux `Memory`, `Mem.metaReadable` is definitionally the negation of `Mem.isLazyFree`. -/
theorem mem_metaReadable_iff_not_isLazyFree (m : Memory) (a : BitVec 64) :
    m.metaReadable a = true ↔ m.isLazyFree a = false := by
  unfold Mem.metaReadable Mem.isLazyFree
  cases h : m.cells a with
  | none => simp
  | some p =>
    rcases p with ⟨pv, b⟩
    cases pv with
    | none => simp
    | some pv' =>
      rcases pv' with ⟨perm, vm⟩
      simp [VmMeta.readable]

/-- OS-independent per-byte tie between `DataCellUR` and `Arm64.Mem V` at address `a`. -/
def CpuDataCellRel {V : Type} [VmMeta V] (m : Mem V) (a : BitVec 64) (c : DataCellUR) : Prop :=
  match c with
  | .inl (.excl ⟨.uninit⟩) =>
    m.perm a = some Perm.rw ∧ m.metaReadable a = true
  | .inl (.excl ⟨.protNone⟩) =>
    m.perm a = some Perm.protNone ∧ m.metaReadable a = true
  | .inl (.excl ⟨.lazyFree⟩) =>
    m.perm a = some Perm.rw
  | .inl .invalid =>
    False
  | .invalid =>
    False
  | .inr (dq, ag) =>
    ✓ dq ∧
    ∃ b : BitVec 8,
      ag = Iris.toAgree ⟨b⟩ ∧
      m.metaReadable a = true ∧
      m.read8 a = b ∧
      match dq with
      | .discard => (m.perm a).r = true
      | .own _ | .ownDiscard _ => m.perm a = some Perm.rw

theorem cpuDataCellRel_linux_iff (m : Memory) (a : BitVec 64) (c : DataCellUR) :
    CpuDataCellRel m a c ↔ DataCellRel m a c := by
  have hmr := mem_metaReadable_iff_not_isLazyFree m a
  rcases c with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq, ag⟩ | _
  all_goals simp [CpuDataCellRel, DataCellRel, hmr]

private theorem cpuDataCellRel_valid {V : Type} [VmMeta V] {m : Mem V} {a : BitVec 64}
    {c : DataCellUR} (h : CpuDataCellRel m a c) : ✓ c := by
  rcases c with (_ | _) | ⟨dq, ag⟩ | _
  · trivial
  · exact h.elim
  · obtain ⟨hdq, b, rfl, _⟩ := h
    exact ⟨hdq, Iris.Agree.toAgree_valid⟩
  · exact h.elim

private theorem cpuDataCellRel_mono_left {V : Type} [VmMeta V] {m : Mem V} {a : BitVec 64}
    {c1 c2 : DataCellUR} (h : CpuDataCellRel m a (c1 • c2)) : CpuDataCellRel m a c1 := by
  rcases c1 with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq1, ag1⟩ | _ <;>
    rcases c2 with (⟨⟨_ | _ | _⟩⟩ | _) | ⟨dq2, ag2⟩ | _
  all_goals try exact False.elim h
  obtain ⟨hdq, b, hag, hmr, hr8, hperm⟩ := h
  have hdq1 : ✓ dq1 := Iris.CMRA.valid_op_left hdq
  have hag1 : ag1 = Iris.toAgree ⟨b⟩ := agree_eq_of_op_eq_toAgree hag
  refine ⟨hdq1, b, hag1, hmr, hr8, ?_⟩
  cases dq1 with
  | discard =>
    cases dq2 with
    | discard => exact hperm
    | own _ | ownDiscard _ =>
      change m.perm a = some Perm.rw at hperm
      rw [hperm]; rfl
  | own _ | ownDiscard _ =>
    cases dq2 <;> exact hperm

/-- Universal architectural CPU authoritative-fragment relation (5 fields, OS-independent). -/
def CpuRelProp {V : Type} [VmMeta V] (c : CpuView V) (f : CpuFrag) : Prop :=
  ExclOptRel (fun rb => c.regs = rb) f.regs ∧
  DfracAgreeOptRel c.tpidrEl0 f.tpidr ∧
  (∀ a cell, f.dataMem a = some cell → CpuDataCellRel c.mem a cell) ∧
  (∀ a ag, f.codeMem a = some ag →
    ∃ b : BitVec 8,
      ag = Iris.toAgree ⟨b⟩ ∧
      c.mem.perm a = some Perm.rx ∧
      c.mem.metaReadable a = true ∧
      c.mem.read8 a = b) ∧
  (∀ k, f.exclBound.bound = some k → c.exclFails.length ≤ k)

/-- Linux-specific authoritative-fragment relation (16 OS fields). -/
def LinuxRelProp (s : State) (os : LinuxUR) : Prop :=
  (∀ a ag, os.anonMem a = some ag →
    ag = Iris.toAgree ⟨true⟩ ∧ ((s.mem.perm a).mapped = true → s.mem.isAnon a = true)) ∧
  ExclOptRel (fun p => s.brkStart = p.1 ∧ s.brk = p.2) os.brk ∧
  (os.physBudget.val ≤ s.physMemAvail) ∧
  (∀ fd x, os.fds fd = some x →
    fd ≠ 0#64 ∧ ✓ x.1 ∧ ∃ entry : FdEntry, x.2 = Iris.toAgree ⟨entry⟩ ∧ s.fs.fds fd = some entry) ∧
  (os.fdCredit.val ≤ freeDynamicFds s.fs) ∧
  ExclOptRel (fun rem => ∃ pos : Nat, s.fs.fds 0#64 = some (stdioStdinFd pos) ∧ s.fs.stdin.drop pos = rem) os.stdin ∧
  ExclOptRel (fun bs => ProcessOutcome.traceStreamBytes .stdout s.trace = bs) os.stdout ∧
  ExclOptRel (fun bs => ProcessOutcome.traceStreamBytes .stderr s.trace = bs) os.stderr ∧
  DfracAgreeOptRel s.fs.entries os.fsEntries ∧
  VaSlotsRel s.mem os.vaSlots ∧
  ExclOptRel (fun acts => s.sigActions = acts) os.sigActions ∧
  ExclOptRel (fun sas => s.sigAltStack = sas) os.sigAltStack ∧
  DfracAgreeOptRel s.oracle os.oracle ∧
  ExclOptRel (fun lb => lb ≤ s.oracleIdx) os.oracleIdx ∧
  ExclOptRel (fun mask => s.sigMask = mask) os.sigMask ∧
  ExclOptRel (fun pend => s.sigPending = pend) os.sigPending

/-- Architectural `CpuView` projection of a Linux user-space `Arm64.State`. -/
def linuxCpuView (s : State) : CpuView LinuxVmMeta where
  pc        := s.pc
  regs      := MachineRegs.ofState s
  tpidrEl0  := s.tpidrEl0
  mem       := s.mem
  exclFails := s.exclFails

/-- `MachineRelProp s f` decomposes cleanly into universal `CpuRelProp` plus `LinuxRelProp`. -/
theorem machineRelProp_iff_cpu_linux (s : State) (f : MachineFrag) :
    MachineRelProp s f ↔ CpuRelProp (linuxCpuView s) f.cpu ∧ LinuxRelProp s f.os := by
  unfold MachineRelProp CpuRelProp LinuxRelProp linuxCpuView
  constructor
  · rintro ⟨h1, h2, h3, h4, h5, h6, h7, h8, h9, h10, h11, h12, h13, h14, h15, h16, h17, h18, h19, h20, h21⟩
    refine ⟨⟨h1, h2, ?_, ?_, h17⟩, ⟨h5, h6, h7, h8, h9, h10, h11, h12, h13, h14, h15, h16, h18, h19, h20, h21⟩⟩
    · intro a cell hc
      exact (cpuDataCellRel_linux_iff s.mem a cell).mpr (h3 a cell hc)
    · intro a ag hc
      obtain ⟨b, hag, hperm, hnlf, hr8⟩ := h4 a ag hc
      exact ⟨b, hag, hperm, (mem_metaReadable_iff_not_isLazyFree s.mem a).mpr hnlf, hr8⟩
  · rintro ⟨⟨h1, h2, h3, h4, h17⟩, ⟨h5, h6, h7, h8, h9, h10, h11, h12, h13, h14, h15, h16, h18, h19, h20, h21⟩⟩
    refine ⟨h1, h2, ?_, ?_, h5, h6, h7, h8, h9, h10, h11, h12, h13, h14, h15, h16, h17, h18, h19, h20, h21⟩
    · intro a cell hc
      exact (cpuDataCellRel_linux_iff s.mem a cell).mp (h3 a cell hc)
    · intro a ag hc
      obtain ⟨b, hag, hperm, hmr, hr8⟩ := h4 a ag hc
      exact ⟨b, hag, hperm, (mem_metaReadable_iff_not_isLazyFree s.mem a).mp hmr, hr8⟩

theorem cpuRelProp_unit {V : Type} [VmMeta V] (c : CpuView V) : CpuRelProp c {} :=
  ⟨trivial, trivial, (fun _ _ h => nomatch h), (fun _ _ h => nomatch h), (fun _ h => nomatch h)⟩

theorem cpuRelProp_valid {V : Type} [VmMeta V] {c : CpuView V} {f : CpuFrag} (h : CpuRelProp c f) : ✓ f := by
  rcases h with ⟨hregs, htpidr, hdata, hcode, hexcl⟩
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · cases hr : f.regs with
    | none => trivial
    | some e =>
      rw [hr] at hregs
      cases e with
      | excl _ => trivial
      | invalid => exact hregs.elim
  · cases ht : f.tpidr with
    | none => trivial
    | some p => rw [ht] at htpidr; exact ⟨htpidr.1, htpidr.2 ▸ Iris.Agree.toAgree_valid⟩
  · intro a
    cases hd : f.dataMem a with
    | none => trivial
    | some cell => exact cpuDataCellRel_valid (hdata a cell hd)
  · intro a
    cases hc : f.codeMem a with
    | none => trivial
    | some ag =>
      obtain ⟨b, rfl, _⟩ := hcode a ag hc
      exact Iris.Agree.toAgree_valid
  · trivial

theorem cpuRelProp_mono_left {V : Type} [VmMeta V] {c : CpuView V} {f1 f2 : CpuFrag}
    (h : CpuRelProp c (f1 • f2)) : CpuRelProp c f1 := by
  rcases h with ⟨hregs, htpidr, hdata, hcode, hexcl⟩
  refine ⟨?_, ?_, ?_, ?_, ?_⟩
  · exact exclOptRel_mono_left hregs
  · exact dfracAgreeOptRel_mono_left htpidr
  · intro a cell hc1
    cases hc2 : f2.dataMem a with
    | none =>
      have hsum : (f1 • f2).dataMem a = some cell := by
        change f1.dataMem a • f2.dataMem a = some cell; rw [hc1, hc2]; rfl
      exact hdata a cell hsum
    | some cell2 =>
      have hsum : (f1 • f2).dataMem a = some (cell • cell2) := by
        change f1.dataMem a • f2.dataMem a = some (cell • cell2); rw [hc1, hc2]; rfl
      exact cpuDataCellRel_mono_left (hdata a (cell • cell2) hsum)
  · intro a ag1 hag1
    cases hag2 : f2.codeMem a with
    | none =>
      have hsum : (f1 • f2).codeMem a = some ag1 := by
        change f1.codeMem a • f2.codeMem a = some ag1; rw [hag1, hag2]; rfl
      exact hcode a ag1 hsum
    | some ag2 =>
      have hsum : (f1 • f2).codeMem a = some (ag1 • ag2) := by
        change f1.codeMem a • f2.codeMem a = some (ag1 • ag2); rw [hag1, hag2]; rfl
      obtain ⟨b, hbeq, hperm, hnl, hbyte⟩ := hcode a (ag1 • ag2) hsum
      exact ⟨b, agree_eq_of_op_eq_toAgree hbeq, hperm, hnl, hbyte⟩
  · intro k hk
    cases hb2 : f2.exclBound.bound with
    | none =>
      exact hexcl k (by change ExclBound.opOpt f1.exclBound.bound f2.exclBound.bound = some k; simp [ExclBound.opOpt, hk, hb2])
    | some k2 =>
      have hmin := hexcl (Nat.min k k2) (by
        change ExclBound.opOpt f1.exclBound.bound f2.exclBound.bound = some (Nat.min k k2)
        simp [ExclBound.opOpt, hk, hb2])
      exact Nat.le_trans hmin (Nat.min_le_left k k2)

theorem cpuRelProp_mono {V : Type} [VmMeta V] {c : CpuView V} {f1 f2 : CpuFrag}
    (h : CpuRelProp c f1) (hle : f2 ≼ f1) : CpuRelProp c f2 := by
  rcases hle with ⟨bf, hbf⟩
  rw [hbf] at h
  exact cpuRelProp_mono_left h

/-- Iris `UCMRA` wrapper lifting any Iris-free `DiscreteUCMRA` into a genuine `Iris.UCMRA` +
    `Iris.CMRA.Discrete` instance without exposing `Iris` in `MachineSemantics`. -/
@[ext]
structure DiscreteUCMRA.Wrap (U : DiscreteUCMRA) where
  val : U.Carrier

namespace DiscreteUCMRA.Wrap

instance (U : DiscreteUCMRA) : Inhabited (Wrap U) := ⟨⟨U.unit⟩⟩
instance (U : DiscreteUCMRA) : Iris.COFE (Wrap U) := Iris.COFE.ofDiscrete (Wrap U)
instance (U : DiscreteUCMRA) : Iris.OFE.Discrete (Wrap U) := ⟨fun h => h⟩
instance (U : DiscreteUCMRA) (x : Wrap U) : Iris.OFE.DiscreteE x := ⟨fun h => h⟩

instance (U : DiscreteUCMRA) : Iris.CMRA (Wrap U) where
  pcore x := some ⟨U.core x.val⟩
  op a b := ⟨U.op a.val b.val⟩
  Valid x := U.Valid x.val
  ValidN _ x := U.Valid x.val
  op_ne.ne _ _ _ h := h ▸ rfl
  pcore_ne {_ x y cx} hEq hpc := by subst hEq; exact ⟨cx, hpc, rfl⟩
  validN_ne hEq hv := hEq ▸ hv
  valid_iff_validN := ⟨fun h _ => h, fun h => h 0⟩
  validN_succ h := h
  validN_op_left {_ x y} hv := U.valid_op_l x.val y.val hv
  assoc {x y z} := Wrap.ext (U.assoc x.val y.val z.val).symm
  comm {x y} := Wrap.ext (U.comm x.val y.val)
  pcore_op_left {x cx} h := by
    have hcx : cx = ⟨U.core x.val⟩ := (Option.some.inj h).symm
    subst hcx
    exact Wrap.ext (U.core_op x.val)
  pcore_idem {x cx} h := by
    have hcx : cx = ⟨U.core x.val⟩ := (Option.some.inj h).symm
    subst hcx
    exact congrArg some (Wrap.ext (U.core_idemp x.val))
  pcore_op_mono {x cx} h y := by
    have hcx : cx = ⟨U.core x.val⟩ := (Option.some.inj h).symm
    subst hcx
    obtain ⟨c, hc⟩ := U.core_mono x.val (U.op x.val y.val) ⟨y.val, rfl⟩
    exact ⟨⟨c⟩, congrArg some (Wrap.ext hc)⟩
  extend _ h := ⟨_, _, h, rfl, rfl⟩

instance (U : DiscreteUCMRA) : Iris.CMRA.Discrete (Wrap U) where
  discrete_valid h := h

instance (U : DiscreteUCMRA) : Iris.UCMRA (Wrap U) where
  unit := ⟨U.unit⟩
  unit_valid := U.unit_valid
  unit_left_id {x} := Wrap.ext (U.unit_left_id x.val)
  pcore_unit := congrArg some (Wrap.ext U.core_unit)

@[simp] theorem op_val (U : DiscreteUCMRA) (a b : Wrap U) :
    (a • b).val = U.op a.val b.val := rfl
@[simp] theorem unit_val (U : DiscreteUCMRA) :
    (Iris.UCMRA.unit : Wrap U).val = U.unit := rfl

end DiscreteUCMRA.Wrap

/-- Generic authoritative-fragment view relation for any pluggable `WorldModel`. -/
def MachineViewRelFor (W : WorldModel) :
    ViewRel (DiscreteVal W.State) (MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) :=
  fun _ s f => W.stateInv s.val ∧ CpuRelProp (W.cpuOf s.val) f.cpu ∧ W.osRel s.val f.os.val

instance instIsViewRelMachineFor (W : WorldModel) : IsViewRel (MachineViewRelFor W) where
  mono {_ a1 b1 _ a2 b2} hrel ha hb _ := by
    have ha_eq : a1 = a2 := ha
    subst ha_eq
    rcases hb with ⟨bf, hbf⟩
    have hbf_eq : b1 = b2 • bf := Iris.OFE.Discrete.discrete_0 (hbf.le (Nat.zero_le _))
    rw [hbf_eq] at hrel
    exact ⟨hrel.1, cpuRelProp_mono_left (f1 := b2.cpu) (f2 := bf.cpu) hrel.2.1, W.osRel_mono _ _ _ hrel.2.2⟩
  rel_validN _ a b hrel :=
    MachineFragFor.validProp_of_cpu_os (cpuRelProp_valid hrel.2.1) (W.osRel_valid a.val b.os.val hrel.2.2)
  rel_unit _ := by
    obtain ⟨s0, hinv⟩ := W.stateInv_inhabited
    exact ⟨⟨s0⟩, hinv, cpuRelProp_unit (W.cpuOf s0), W.osRel_unit s0⟩

instance instIsViewRelDiscreteMachineFor (W : WorldModel) :
    IsViewRelDiscrete (MachineViewRelFor W) where
  discrete _ _ _ h := h

/-- OS-parameterized authoritative-fragment machine camera. -/
abbrev MachineURFor (W : WorldModel) : Type := View (MachineViewRelFor W)

/-- OS-parameterized separation-logic world camera (`MachineURFor W × GhostUR`).
    Intentionally excludes `StopTraceUR` so `ReachesFor` lifts unconditionally into
    reactive/non-terminating `ReachesOrRunsForever` and `SafeForever`. -/
abbrev WorldURFor (W : WorldModel) : Type := MachineURFor W × GhostUR

/-- Authoritative machine state interpretation `●V ⟨s⟩` in `UPred (WorldURFor W)`. -/
def StateInterpFor (W : WorldModel) (s : W.State) : Iris.UPred (WorldURFor W) :=
  UPred.ownM (●V (DiscreteVal.mk s), Iris.UCMRA.unit)

/-- Embed a `MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)` into `WorldURFor W`. -/
def machineFragWorldFor (W : WorldModel)
    (f : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) : WorldURFor W :=
  (◯V f, Iris.UCMRA.unit)

/-- Own a combined CPU+OS fragment in `UPred (WorldURFor W)`. -/
def ownFragFor (W : WorldModel)
    (f : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) : Iris.UPred (WorldURFor W) :=
  UPred.ownM (machineFragWorldFor W f)

/-- Own a universal AArch64 `CpuFrag` in `UPred (WorldURFor W)`. -/
def ownCpuFragFor (W : WorldModel) (c : CpuFrag) : Iris.UPred (WorldURFor W) :=
  ownFragFor W (MachineFragFor.ofCpuOs c Iris.UCMRA.unit)

/-- Own a target-specific OS fragment `os : W.OsUR.Carrier` in `UPred (WorldURFor W)`. -/
def ownOsFor (W : WorldModel) (os : W.OsUR.Carrier) : Iris.UPred (WorldURFor W) :=
  ownFragFor W (MachineFragFor.ofCpuOs {} ⟨os⟩)

/-- Own a ghost slot `(s, γ, x)` in `UPred (WorldURFor W)`. -/
def ownGhostSlotFor (W : WorldModel) (s : GhostSchemaRaw) (γ : Nat)
    (x : GhostSlotCMRA s) : Iris.UPred (WorldURFor W) :=
  UPred.ownM (Iris.UCMRA.unit, ghostSingleton s γ x)

theorem ownFragFor_unit (W : WorldModel) :
    ownFragFor W Iris.UCMRA.unit = iprop(emp) := by
  unfold ownFragFor machineFragWorldFor
  have h : ((◯V (Iris.UCMRA.unit : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)),
      (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) = Iris.UCMRA.unit :=
    Prod.ext rfl rfl
  rw [h]
  exact UPred.ownM_unit'.to_eq.trans Iris.BI.true_emp.to_eq

theorem ownFragFor_op (W : WorldModel)
    (f1 f2 : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) :
    ownFragFor W (f1 • f2) = iprop(ownFragFor W f1 ∗ ownFragFor W f2) := by
  unfold ownFragFor machineFragWorldFor
  have h : ((◯V (f1 • f2), (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) =
      ((◯V f1, (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) •
      ((◯V f2, (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) :=
    Prod.ext rfl (Iris.UCMRA.unit_left_id.symm)
  rw [h]
  exact (UPred.ownM_op _ _).to_eq

theorem ownCpuFragFor_op (W : WorldModel) (c1 c2 : CpuFrag) :
    ownCpuFragFor W (c1 • c2) = iprop(ownCpuFragFor W c1 ∗ ownCpuFragFor W c2) := by
  unfold ownCpuFragFor
  have h : (MachineFragFor.ofCpuOs (c1 • c2) Iris.UCMRA.unit : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) =
      (MachineFragFor.ofCpuOs c1 Iris.UCMRA.unit : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) •
      (MachineFragFor.ofCpuOs c2 Iris.UCMRA.unit : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) :=
    MachineFragFor.ext_cpu_os rfl (Iris.UCMRA.unit_left_id.symm)
  rw [h, ownFragFor_op]

theorem ownOsFor_op (W : WorldModel) (o1 o2 : W.OsUR.Carrier) :
    ownOsFor W (W.OsUR.op o1 o2) = iprop(ownOsFor W o1 ∗ ownOsFor W o2) := by
  unfold ownOsFor
  have h : (MachineFragFor.ofCpuOs {} ⟨W.OsUR.op o1 o2⟩ : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) =
      (MachineFragFor.ofCpuOs {} ⟨o1⟩ : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) •
      (MachineFragFor.ofCpuOs {} ⟨o2⟩ : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) :=
    MachineFragFor.ext_cpu_os rfl rfl
  rw [h, ownFragFor_op]

theorem coreId_cpuFragCodeAtFor (W : WorldModel) (addr : BitVec 64) (bs : List (BitVec 8)) :
    Iris.CMRA.CoreId (machineFragWorldFor W (MachineFragFor.ofCpuOs (cpuFragCodeAt addr bs) Iris.UCMRA.unit)) where
  core_id := by
    refine Iris.Prod.pcore_eq_some.mpr ⟨?_, Iris.UCMRA.pcore_unit⟩
    change some (View.mk none (MachineFragFor.coreVal (MachineFragFor.ofCpuOs (cpuFragCodeAt addr bs) Iris.UCMRA.unit)) : MachineURFor W) =
      some (◯V (MachineFragFor.ofCpuOs (cpuFragCodeAt addr bs) Iris.UCMRA.unit))
    congr 1; congr 1
    refine MachineFragFor.ext_cpu_os ?_ (DiscreteUCMRA.Wrap.ext W.OsUR.core_unit)
    refine CpuFrag.ext rfl rfl (funext fun _ => rfl) (funext fun a => ?_) rfl
    change Iris.CMRA.core ((cpuFragCodeAt addr bs).codeMem a) = (cpuFragCodeAt addr bs).codeMem a
    cases (cpuFragCodeAt addr bs).codeMem a <;> rfl

theorem coreId_cpuFragPtsTo_discardFor (W : WorldModel) (addr : BitVec 64) (bs : List (BitVec 8)) :
    Iris.CMRA.CoreId (machineFragWorldFor W (MachineFragFor.ofCpuOs (cpuFragPtsTo addr .discard bs) Iris.UCMRA.unit)) where
  core_id := by
    refine Iris.Prod.pcore_eq_some.mpr ⟨?_, Iris.UCMRA.pcore_unit⟩
    change some (View.mk none (MachineFragFor.coreVal (MachineFragFor.ofCpuOs (cpuFragPtsTo addr .discard bs) Iris.UCMRA.unit)) : MachineURFor W) =
      some (◯V (MachineFragFor.ofCpuOs (cpuFragPtsTo addr .discard bs) Iris.UCMRA.unit))
    congr 1; congr 1
    refine MachineFragFor.ext_cpu_os ?_ (DiscreteUCMRA.Wrap.ext W.OsUR.core_unit)
    refine CpuFrag.ext rfl rfl (funext fun a => ?_) (funext fun _ => rfl) rfl
    change Iris.CMRA.core ((cpuFragPtsTo addr .discard bs).dataMem a) = (cpuFragPtsTo addr .discard bs).dataMem a
    simp only [cpuFragPtsTo]
    split
    · split <;> rfl
    · split <;> rfl

theorem coreId_cpuFragTpidr_discardFor (W : WorldModel) (tp : BitVec 64) :
    Iris.CMRA.CoreId (machineFragWorldFor W (MachineFragFor.ofCpuOs (cpuFragTpidr .discard tp) Iris.UCMRA.unit)) where
  core_id := by
    refine Iris.Prod.pcore_eq_some.mpr ⟨?_, Iris.UCMRA.pcore_unit⟩
    change some (View.mk none (MachineFragFor.coreVal (MachineFragFor.ofCpuOs (cpuFragTpidr .discard tp) Iris.UCMRA.unit)) : MachineURFor W) =
      some (◯V (MachineFragFor.ofCpuOs (cpuFragTpidr .discard tp) Iris.UCMRA.unit))
    congr 1; congr 1
    refine MachineFragFor.ext_cpu_os ?_ (DiscreteUCMRA.Wrap.ext W.OsUR.core_unit)
    exact CpuFrag.ext rfl rfl (funext fun _ => rfl) (funext fun _ => rfl) rfl

/-- Extract the authoritative-fragment relation `W.stateInv s ∧ CpuRelProp ∧ W.osRel` from
    `StateInterpFor W s ∗ ownFragFor W f`. -/
theorem stateInterpFor_ownFragFor_rel (W : WorldModel) (s : W.State)
    (f : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR)) :
    iprop(StateInterpFor W s ∗ ownFragFor W f) ⊢
      ⌜W.stateInv s ∧ CpuRelProp (W.cpuOf s) f.cpu ∧ W.osRel s f.os.val⌝ := by
  have hcomb : iprop(StateInterpFor W s ∗ ownFragFor W f) =
      UPred.ownM ((Iris.CMRA.op (●V (DiscreteVal.mk s) : MachineURFor W) (◯V f),
        (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) := by
    unfold StateInterpFor ownFragFor machineFragWorldFor
    rw [(UPred.ownM_op _ _).to_eq.symm]
    exact congrArg UPred.ownM (Prod.ext rfl Iris.UCMRA.unit_left_id)
  rw [hcomb]
  intro n x hx
  rcases hx with ⟨z, hz⟩
  have hv0 : ✓{0} ((Iris.CMRA.op (●V (DiscreteVal.mk s) : MachineURFor W) (◯V f),
      (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) := by
    have hvn : ✓{n} x.val := x.property
    have hinc0 : ((Iris.CMRA.op (●V (DiscreteVal.mk s) : MachineURFor W) (◯V f),
        (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) ≼{0} x.val :=
      ⟨z, hz.le (Nat.zero_le n)⟩
    exact Iris.CMRA.validN_of_incN hinc0 (Iris.CMRA.validN_of_le (Nat.zero_le n) hvn)
  exact (View.auth_one_op_frag_validN_iff (R := MachineViewRelFor W) (n := 0)).mp hv0.1

/-- Frame-preserving state + fragment update in `UPred (WorldURFor W)`. -/
theorem stateInterpFor_frame_update (W : WorldModel) (s s' : W.State)
    (f f' : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR))
    (hupd : ∀ bf : MachineFragFor (DiscreteUCMRA.Wrap W.OsUR),
      W.stateInv s →
      CpuRelProp (W.cpuOf s) (f.cpu • bf.cpu) →
      W.osRel s (W.OsUR.op f.os.val bf.os.val) →
      W.stateInv s' ∧
      CpuRelProp (W.cpuOf s') (f'.cpu • bf.cpu) ∧
      W.osRel s' (W.OsUR.op f'.os.val bf.os.val)) :
    iprop(StateInterpFor W s ∗ ownFragFor W f) ⊢
      |==> iprop(StateInterpFor W s' ∗ ownFragFor W f') := by
  have h1 : iprop(StateInterpFor W s ∗ ownFragFor W f) =
      UPred.ownM ((Iris.CMRA.op (●V (DiscreteVal.mk s) : MachineURFor W) (◯V f),
        (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) := by
    unfold StateInterpFor ownFragFor machineFragWorldFor
    rw [(UPred.ownM_op _ _).to_eq.symm]
    exact congrArg UPred.ownM (Prod.ext rfl Iris.UCMRA.unit_left_id)
  have h2 : iprop(StateInterpFor W s' ∗ ownFragFor W f') =
      UPred.ownM ((Iris.CMRA.op (●V (DiscreteVal.mk s') : MachineURFor W) (◯V f'),
        (Iris.UCMRA.unit : GhostUR)) : WorldURFor W) := by
    unfold StateInterpFor ownFragFor machineFragWorldFor
    rw [(UPred.ownM_op _ _).to_eq.symm]
    exact congrArg UPred.ownM (Prod.ext rfl Iris.UCMRA.unit_left_id)
  rw [h1, h2]
  apply UPred.bupd_ownM_update
  refine Iris.Update.prod _ ?_ Iris.Update.id
  exact View.auth_one_op_frag_update (R := MachineViewRelFor W) fun _ bf hr =>
    hupd bf hr.1 hr.2.1 hr.2.2

/-- Frame-preserving CPU-only update on `WorldURFor W`: updates `c → c'` while framing EVERY
    untouched `CpuFrag` and `W.OsUR` fragment. -/
theorem stateInterpFor_cpu_update (W : WorldModel) (s s' : W.State)
    (c c' : CpuFrag)
    (hinv : W.stateInv s → W.stateInv s')
    (hos : ∀ os, W.osRel s os → W.osRel s' os)
    (hcpu : ∀ bc : CpuFrag,
      CpuRelProp (W.cpuOf s) (c • bc) →
      CpuRelProp (W.cpuOf s') (c' • bc)) :
    iprop(StateInterpFor W s ∗ ownCpuFragFor W c) ⊢
      |==> iprop(StateInterpFor W s' ∗ ownCpuFragFor W c') := by
  refine stateInterpFor_frame_update W s s'
    (MachineFragFor.ofCpuOs c Iris.UCMRA.unit) (MachineFragFor.ofCpuOs c' Iris.UCMRA.unit) ?_
  intro bf hinv_s hcpu_s hos_s
  refine ⟨hinv hinv_s, hcpu bf.cpu hcpu_s, ?_⟩
  change W.osRel s (W.OsUR.op W.OsUR.unit bf.os.val) at hos_s
  change W.osRel s' (W.OsUR.op W.OsUR.unit bf.os.val)
  rw [W.OsUR.unit_left_id] at hos_s ⊢
  exact hos bf.os.val hos_s

/-- Linux OS resource algebra packaged as an Iris-free `DiscreteUCMRA`. -/
def linuxOsUR : DiscreteUCMRA where
  Carrier := LinuxUR
  Valid := LinuxUR.ValidProp
  op := LinuxUR.opVal
  unit := {}
  core := LinuxUR.coreVal
  assoc _ _ _ := Iris.CMRA.assoc.symm
  comm _ _ := Iris.CMRA.comm
  core_op a := Iris.CMRA.core_op a
  core_idemp a := Iris.CMRA.core_idem a
  core_mono a b h := by
    have hx : Iris.CMRA.pcore a = some (Iris.CMRA.core a) := Iris.CMRA.pcore_eq_core a
    obtain ⟨cy, hcy, hinc⟩ := Iris.CMRA.pcore_mono' (x := a) (y := b) h hx
    have hcy' : cy = Iris.CMRA.core b := by
      rw [Iris.CMRA.pcore_eq_core b] at hcy
      exact (Option.some.inj hcy).symm
    subst hcy'
    exact hinc
  valid_op_l a b hv := Iris.CMRA.valid_op_left (x := a) (y := b) hv
  unit_valid := Iris.UCMRA.unit_valid (α := LinuxUR)
  unit_left_id _ := Iris.UCMRA.unit_left_id
  core_unit := Option.some.inj (Iris.UCMRA.pcore_unit (α := LinuxUR))

/-- Linux user-space `WorldModel` instance (`Arm64.State`, `linuxOsUR`, `UserVaMapped ∧ SigStateInv`,
    and `LinuxRelProp`). -/
def linuxWorld : WorldModel where
  State := State
  VmExt := LinuxVmMeta
  vmMeta := inferInstance
  OsUR := linuxOsUR
  cpuOf := linuxCpuView
  stateInv s := UserVaMapped s.mem ∧ SigStateInv s
  osRel := LinuxRelProp
  osRel_mono s x y h := by
    have hm : MachineRelProp s ((MachineFragFor.ofCpuOs {} x : MachineFrag) • MachineFragFor.ofCpuOs {} y) :=
      (machineRelProp_iff_cpu_linux s ((MachineFragFor.ofCpuOs {} x : MachineFrag) • MachineFragFor.ofCpuOs {} y)).mpr ⟨cpuRelProp_unit _, h⟩
    exact ((machineRelProp_iff_cpu_linux s (MachineFragFor.ofCpuOs {} x)).mp (machineRelProp_mono hm ⟨MachineFragFor.ofCpuOs {} y, rfl⟩)).2
  osRel_valid s x h := by
    have hm : MachineRelProp s (MachineFragFor.ofCpuOs {} x) :=
      (machineRelProp_iff_cpu_linux s (MachineFragFor.ofCpuOs {} x)).mpr ⟨cpuRelProp_unit _, h⟩
    exact (machineRelProp_valid hm).2.2.2.2
  osRel_unit s :=
    ⟨(fun _ _ h => nomatch h), trivial, Nat.zero_le _, (fun _ _ h => nomatch h),
     Nat.zero_le _, trivial, trivial, trivial, trivial, vaSlotsRel_unit s.mem,
     trivial, trivial, trivial, trivial, trivial, trivial⟩
  stateInv_inhabited := ⟨{ os := {} }, (fun _ ha => nomatch ha), ⟨rfl, rfl⟩⟩

end Carbon
