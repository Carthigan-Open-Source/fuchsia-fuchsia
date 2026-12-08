/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.World
public import ProofLib.Core.GroundDefs
public import Iris.BI.DerivedLaws

/-!
# Ground Partial-Heap Bridge & Adequacy (`ProofLib.Core.GroundBridge`)

- **Layer / Role**: Internal engine model (`ProofLib:Proof`, imported **privately** by
  `ProofLib.Logic.Core` and forbidden everywhere else by `tcb-map`).
- **Purpose**: Bridges byte-granular ground partial heaps (`GroundCell`, `GroundHeap`) to the
  step-indexed camera `WorldUR` and operational judgment `ExecAtRaw`:
  1. Exact embedding `groundWorld : GroundHeap → WorldUR` and projection
     `extractGroundHeap : Memory → MachineFrag → GhostUR → GroundHeap` across both physical data
     memory (`DataCellUR`) and authoritative `Nat → Option (List (BitVec 8))` ghost maps
     (`.authNatMap`).
  2. State-independent exact holding predicate `GroundHoldsExactRaw` and state-indexed holding
     predicate `GroundHoldsAtRaw` with introduction, peeling, framing, and sub-heap monotonicity
     rules.
  3. Ground adequacy `adequacy_ground_reaches_raw` discharging continuation-style `ExecAtRaw`
     proofs into existential `Steps Program.pureMem s0 sf` transitions preserving an arbitrary
     ground caller frame `h_frame` (physical memory and ghost tokens).
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64 Arm64.Process

/-! ## Camera Helpers (`agreeValOpt`, `DFrac`, `MachineFrag`, `GhostUR`) -/

local instance instAssocCMRA {M : Type _} [Iris.CMRA M] :
    Std.Associative (Iris.CMRA.op (α := M)) :=
  ⟨fun _ _ _ => Iris.CMRA.assoc.symm⟩

local instance instCommCMRA {M : Type _} [Iris.CMRA M] :
    Std.Commutative (Iris.CMRA.op (α := M)) :=
  ⟨fun _ _ => Iris.CMRA.comm⟩

private theorem ucmra_unit_right_id {M : Type _} [Iris.UCMRA M] {x : M} :
    x • Iris.UCMRA.unit = x :=
  Iris.CMRA.comm.trans Iris.UCMRA.unit_left_id

private theorem dfrac_not_valid_op_own_one (dq : Iris.DFrac) :
    ¬ ✓ (dq • Iris.DFrac.own 1) := by
  cases dq with
  | own q =>
    intro hv
    have hle : q.val + (1 : Iris.Qp).val ≤ 1 := hv
    have hpos : 0 < q.val := q.property
    have h1 : (1 : Iris.Qp).val = 1 := rfl
    grind
  | discard =>
    intro hv
    have hlt : (1 : Iris.Qp).val < 1 := hv
    have h1 : (1 : Iris.Qp).val = 1 := rfl
    grind
  | ownDiscard q =>
    intro hv
    have hlt : q.val + (1 : Iris.Qp).val < 1 := hv
    have hpos : 0 < q.val := q.property
    have h1 : (1 : Iris.Qp).val = 1 := rfl
    grind

private theorem dfrac_not_validN_op_own_one (dq : Iris.DFrac) :
    ¬ ✓{0} (dq • Iris.DFrac.own 1) := fun hv =>
  dfrac_not_valid_op_own_one dq (Iris.CMRA.Discrete.discrete_valid hv)

private theorem dfrac_not_validN_own_one_op (dq : Iris.DFrac) :
    ¬ ✓{0} (Iris.DFrac.own 1 • dq) := fun hv =>
  dfrac_not_validN_op_own_one dq (Iris.CMRA.comm (x := Iris.DFrac.own 1) (y := dq) ▸ hv)

private theorem opt_none_op_id {α : Type} [Iris.CMRA α] (x : Option α) :
    (none : Option α) • x = x := by
  cases x <;> rfl

private theorem opt_op_none_id {α : Type} [Iris.CMRA α] (x : Option α) :
    x • (none : Option α) = x := by
  cases x <;> rfl

private theorem vaAccount_unit_left_id (va : VaAccount) :
    ({} : VaAccount) • va = va :=
  Iris.UCMRA.unit_left_id

private theorem vaAccount_unit_right_id (va : VaAccount) :
    va • ({} : VaAccount) = va :=
  ucmra_unit_right_id

private theorem cmra_validN_op_right {M : Type _} [Iris.CMRA M] {n : Nat} {x y : M}
    (h : ✓{n} (x • y)) : ✓{n} y :=
  Iris.CMRA.validN_op_left (Iris.CMRA.comm (x := x) (y := y) ▸ h)

private theorem ghostUR_op_car (g1 g2 : GhostUR) (s : GhostSchemaRaw) (γ : Nat) :
    ((g1 • g2) s).car γ = (g1 s).car γ • (g2 s).car γ := rfl

private theorem ghostSingleton_authNatMap_car (γ γ' : Nat) (x : GhostSlotCMRA .authNatMap) :
    (ghostSingleton .authNatMap γ x .authNatMap).car γ' =
      (Iris.GenMap.singleton γ x).car γ' := by
  simp [ghostSingleton, Iris.discreteFunSingleton]

/-- Extract the unique agreed value from a valid discrete `Iris.Agree`. -/
noncomputable def agreeValOpt {α : Type} (ag : Iris.Agree (DiscreteVal α)) : Option α :=
  letI := Classical.propDecidable
  if h : ∃ a : α, ag = Iris.toAgree ⟨a⟩ then some (Classical.choose h) else none

theorem agreeValOpt_toAgree {α : Type} (a : α) :
    agreeValOpt (Iris.toAgree (DiscreteVal.mk a)) = some a := by
  classical
  unfold agreeValOpt
  have hex : ∃ a' : α, Iris.toAgree (DiscreteVal.mk a) = Iris.toAgree ⟨a'⟩ := ⟨a, rfl⟩
  simp only [hex, ↓reduceDIte]
  have hspec := Classical.choose_spec hex
  have hinj := Iris.Agree.toAgree_inj hspec
  exact congrArg Option.some (congrArg DiscreteVal.val hinj.symm)

theorem agreeValOpt_eq_some_iff {α : Type} {ag : Iris.Agree (DiscreteVal α)} {a : α} :
    agreeValOpt ag = some a ↔ ag = Iris.toAgree ⟨a⟩ := by
  constructor
  · intro h
    classical
    unfold agreeValOpt at h
    split at h
    · rename_i hex
      injection h with heq
      rw [← heq]
      exact Classical.choose_spec hex
    · nomatch h
  · rintro rfl
    exact agreeValOpt_toAgree a

theorem agreeValOpt_of_validN {α : Type} {ag : Iris.Agree (DiscreteVal α)} (hv : ✓{0} ag) :
    ∃ a : α, agreeValOpt ag = some a ∧ ag = Iris.toAgree ⟨a⟩ := by
  obtain ⟨⟨a⟩, ha⟩ := Iris.Agree.toAgree_uninj (Iris.CMRA.Discrete.discrete_valid hv)
  exact ⟨a, agreeValOpt_eq_some_iff.mpr ha.symm, ha.symm⟩

/-! ## Exact Embedding `GroundHeap → WorldUR` -/

/-- Translate a `GroundCell` into its canonical `DataCellUR` element. -/
def groundCellToDataCell : GroundCell → DataCellUR
  | .rw b => .inr (.own 1, Iris.toAgree ⟨b⟩)
  | .ro b => .inr (.discard, Iris.toAgree ⟨b⟩)
  | .protNone => .inl (.excl ⟨.protNone⟩)
  | .lazy => .inl (.excl ⟨.lazyFree⟩)

/-- Pure-data `MachineFrag` owning only `dataMem` from a ground physical map. -/
def groundPhysFrag (phys : BitVec 64 → Option GroundCell) : MachineFrag :=
  { dataMem := fun a => (phys a).map groundCellToDataCell, os := {} }

theorem groundPhysFrag_empty : groundPhysFrag (fun _ => none) = Iris.UCMRA.unit :=
  MachineFrag.ext rfl rfl (funext fun _ => rfl) (funext fun _ => rfl) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl

theorem machineRelProp_groundPhysFrag {s : State} {phys : BitVec 64 → Option GroundCell}
    (hm : GroundHeap.PhysMatches phys s.mem) :
    MachineRelProp s (groundPhysFrag phys) := by
  refine ⟨trivial, trivial, ?_, (fun _ _ h => nomatch h), (fun _ _ h => nomatch h),
    trivial, Nat.zero_le _, (fun _ _ h => nomatch h), Nat.zero_le _,
    trivial, trivial, trivial, trivial, ?_, trivial, trivial,
    (fun _ h => nomatch h), trivial, trivial, trivial, trivial⟩
  · intro a c hc
    dsimp only [groundPhysFrag] at hc
    cases hpa : phys a with
    | none => rw [hpa] at hc; nomatch hc
    | some gc =>
      rw [hpa] at hc
      injection hc with hceq; subst hceq
      have hg := hm a gc hpa
      cases gc with
      | rw b =>
        obtain ⟨hr, hp, hlf⟩ := hg
        exact ⟨Iris.DFrac.valid_own_one, b, rfl, hlf, hr, hp⟩
      | ro b =>
        obtain ⟨hr, hp, hlf⟩ := hg
        exact ⟨trivial, b, rfl, hlf, hr, hp⟩
      | protNone => exact hg
      | lazy => exact hg
  · exact ⟨.gib64, fun g' _ => by cases g' <;> exact VaPool.empty_unit,
      Or.inl VaPool.empty_unit⟩

theorem groundPhysFrag_op_of_disjoint {h1 h2 : GroundHeap} (hd : h1.Disjoint h2) :
    groundPhysFrag (h1.union h2).phys = groundPhysFrag h1.phys • groundPhysFrag h2.phys := by
  refine MachineFrag.ext rfl rfl ?_ (funext fun _ => rfl) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  funext a
  change ((h1.union h2).phys a).map groundCellToDataCell =
    ((h1.phys a).map groundCellToDataCell) • ((h2.phys a).map groundCellToDataCell)
  dsimp only [GroundHeap.union]
  rcases hd.1 a with h1n | h2n | ⟨b, h1ro, h2ro⟩
  · rw [h1n]; cases h2.phys a <;> rfl
  · rw [h2n]; cases h1.phys a <;> rfl
  · rw [h1ro, h2ro]
    change some (Iris.Csum.inr (Iris.DFrac.discard, Iris.toAgree (DiscreteVal.mk b))) =
      some (Iris.Csum.inr ((Iris.DFrac.discard • Iris.DFrac.discard),
        Iris.toAgree (DiscreteVal.mk b) • Iris.toAgree (DiscreteVal.mk b)))
    rw [Iris.Agree.idemp]
    rfl

/-- Build the `View NatMapViewRel` element for ghost name `γ` from a `GroundHeap`. -/
noncomputable def groundNatMapView (h : GroundHeap) (hv : h.GhostValid) (γ : Nat) :
    View NatMapViewRel where
  auth := (h.auth γ).map fun m => (.own 1, Iris.toAgree ⟨m⟩)
  frag :=
    { car := fun k => (h.frag γ k).map fun bs => (.own 1, Iris.toAgree ⟨bs⟩)
      bound := by
        obtain ⟨BK, hBK⟩ := hv.2.1 γ
        exact ⟨BK, fun k hk => by simp [hBK k hk]⟩ }

theorem groundNatMapView_validN (h : GroundHeap) (hv : h.GhostValid) (γ : Nat) :
    ✓{0} (groundNatMapView h hv γ) := by
  dsimp only [groundNatMapView]
  cases ha : h.auth γ with
  | none =>
    simp only [Option.map_none]
    refine ⟨⟨fun k => h.frag γ k⟩, fun k x hx => ?_⟩
    dsimp only at hx
    cases hfk : h.frag γ k with
    | none => rw [hfk] at hx; nomatch hx
    | some bs =>
      rw [hfk] at hx; injection hx with heq; subst heq
      exact ⟨Iris.DFrac.valid_own_one, bs, rfl, hfk⟩
  | some m =>
    simp only [Option.map_some]
    refine ⟨Iris.DFrac.valid_own_one.validN, ⟨m⟩, .rfl, fun k x hx => ?_⟩
    dsimp only at hx
    cases hfk : h.frag γ k with
    | none => rw [hfk] at hx; nomatch hx
    | some bs =>
      rw [hfk] at hx; injection hx with heq; subst heq
      exact ⟨Iris.DFrac.valid_own_one, bs, rfl, hv.2.2 γ m k bs ha hfk⟩

/-- Embed a `GroundHeap`'s ghost component into `Carbon.GhostUR` (zero on non-`.authNatMap` schemas). -/
noncomputable def groundGhostUR (h : GroundHeap) (hv : h.GhostValid) : GhostUR :=
  letI := Classical.propDecidable
  fun s =>
    match s with
    | .authNatMap =>
      { car := fun γ =>
          if h.auth γ = none ∧ ∀ k, h.frag γ k = none then none
          else some (groundNatMapView h hv γ)
        bound := by
          obtain ⟨B, hB⟩ := hv.1
          exact ⟨B, fun γ hγ => by simp [hB γ hγ]⟩ }
    | .exclNat => Iris.UCMRA.unit
    | .exclBytes => Iris.UCMRA.unit
    | .agreeBytes => Iris.UCMRA.unit
    | .dfracNat => Iris.UCMRA.unit
    | .dfracBytes => Iris.UCMRA.unit

theorem groundGhostUR_authNatMap_car_none {h : GroundHeap} {hv : h.GhostValid} {γ : Nat}
    (he : h.auth γ = none ∧ ∀ k, h.frag γ k = none) :
    (groundGhostUR h hv .authNatMap).car γ = none := by
  dsimp only [groundGhostUR]; split
  · rfl
  · contradiction

theorem groundGhostUR_authNatMap_car_some {h : GroundHeap} {hv : h.GhostValid} {γ : Nat}
    (hne : ¬ (h.auth γ = none ∧ ∀ k, h.frag γ k = none)) :
    (groundGhostUR h hv .authNatMap).car γ = some (groundNatMapView h hv γ) := by
  dsimp only [groundGhostUR]; split
  · contradiction
  · rfl

theorem groundGhostUR_validN (h : GroundHeap) (hv : h.GhostValid) :
    ✓{0} (groundGhostUR h hv) := by
  intro s
  cases s with
  | authNatMap =>
    intro γ
    change ✓{0} ((groundGhostUR h hv .authNatMap).car γ)
    by_cases he : h.auth γ = none ∧ ∀ k, h.frag γ k = none
    · rw [groundGhostUR_authNatMap_car_none he]; trivial
    · rw [groundGhostUR_authNatMap_car_some he]; exact groundNatMapView_validN h hv γ
  | exclNat | exclBytes | agreeBytes | dfracNat | dfracBytes =>
    exact Iris.UCMRA.unit_valid.validN

theorem groundGhostUR_empty :
    groundGhostUR GroundHeap.empty GroundHeap.empty_ghostValid = Iris.UCMRA.unit := by
  funext s
  cases s with
  | authNatMap =>
    apply Iris.GenMap.ext; funext γ
    exact groundGhostUR_authNatMap_car_none ⟨rfl, fun _ => rfl⟩
  | exclNat | exclBytes | agreeBytes | dfracNat | dfracBytes => rfl

theorem groundGhostUR_op_of_disjoint {h1 h2 : GroundHeap}
    (hd : h1.Disjoint h2) (hv1 : h1.GhostValid) (hv2 : h2.GhostValid) :
    groundGhostUR (h1.union h2) (GroundHeap.ghostValid_union hd hv1 hv2) =
      groundGhostUR h1 hv1 • groundGhostUR h2 hv2 := by
  funext s
  cases s with
  | exclNat | exclBytes | agreeBytes | dfracNat | dfracBytes =>
    exact Iris.UCMRA.unit_left_id.symm
  | authNatMap =>
    apply Iris.GenMap.ext; funext γ
    rw [ghostUR_op_car]
    have hunion_empty :
        ((h1.union h2).auth γ = none ∧ ∀ k, (h1.union h2).frag γ k = none) ↔
        ((h1.auth γ = none ∧ ∀ k, h1.frag γ k = none) ∧
         (h2.auth γ = none ∧ ∀ k, h2.frag γ k = none)) := by
      constructor
      · rintro ⟨ha, hf⟩
        dsimp only [GroundHeap.union] at ha hf
        have ha1 : h1.auth γ = none := by cases h : h1.auth γ <;> simp_all
        have ha2 : h2.auth γ = none := by rw [ha1] at ha; exact ha
        refine ⟨⟨ha1, fun k => ?_⟩, ⟨ha2, fun k => ?_⟩⟩
        · have := hf k; cases h : h1.frag γ k <;> simp_all
        · have := hf k; cases h : h1.frag γ k <;> simp_all
      · rintro ⟨⟨ha1, hf1⟩, ⟨ha2, hf2⟩⟩
        exact ⟨by simp [GroundHeap.union, ha1, ha2], fun k => by simp [GroundHeap.union, hf1 k, hf2 k]⟩
    by_cases he1 : h1.auth γ = none ∧ ∀ k, h1.frag γ k = none
    · by_cases he2 : h2.auth γ = none ∧ ∀ k, h2.frag γ k = none
      · have he12 := hunion_empty.mpr ⟨he1, he2⟩
        rw [groundGhostUR_authNatMap_car_none he12,
            groundGhostUR_authNatMap_car_none he1,
            groundGhostUR_authNatMap_car_none he2]; rfl
      · have hne12 : ¬ ((h1.union h2).auth γ = none ∧ ∀ k, (h1.union h2).frag γ k = none) :=
          fun h => he2 (hunion_empty.mp h).2
        rw [groundGhostUR_authNatMap_car_some hne12,
            groundGhostUR_authNatMap_car_none he1,
            groundGhostUR_authNatMap_car_some he2, opt_none_op_id]
        congr 1
        dsimp only [groundNatMapView, GroundHeap.union]
        rw [he1.1]
        congr 1
        apply Iris.GenMap.ext; funext k
        simp [he1.2 k]
    · by_cases he2 : h2.auth γ = none ∧ ∀ k, h2.frag γ k = none
      · have hne12 : ¬ ((h1.union h2).auth γ = none ∧ ∀ k, (h1.union h2).frag γ k = none) :=
          fun h => he1 (hunion_empty.mp h).1
        rw [groundGhostUR_authNatMap_car_some hne12,
            groundGhostUR_authNatMap_car_some he1,
            groundGhostUR_authNatMap_car_none he2, opt_op_none_id]
        congr 1
        dsimp only [groundNatMapView, GroundHeap.union]
        congr 1
        · cases h1.auth γ <;> simp [he2.1]
        · apply Iris.GenMap.ext; funext k
          cases h1f : h1.frag γ k <;> simp [h1f, he2.2 k]
      · have hne12 : ¬ ((h1.union h2).auth γ = none ∧ ∀ k, (h1.union h2).frag γ k = none) :=
          fun h => he1 (hunion_empty.mp h).1
        rw [groundGhostUR_authNatMap_car_some hne12,
            groundGhostUR_authNatMap_car_some he1,
            groundGhostUR_authNatMap_car_some he2]
        change some _ = some (groundNatMapView h1 hv1 γ • groundNatMapView h2 hv2 γ)
        congr 1
        dsimp only [groundNatMapView, View.Op]
        change View.mk _ _ = View.mk _ _
        congr 1
        · dsimp only [GroundHeap.union]
          rcases hd.2.1 γ with h1a | h2a
          · rw [h1a]; cases h2.auth γ <;> rfl
          · rw [h2a]; cases h1.auth γ <;> rfl
        · apply Iris.GenMap.ext; funext k
          change ((h1.union h2).frag γ k).map _ =
            Iris.CMRA.op ((h1.frag γ k).map _) ((h2.frag γ k).map _)
          dsimp only [GroundHeap.union]
          rcases hd.2.2.1 γ k with h1f | h2f
          · rw [h1f]; cases h2.frag γ k <;> rfl
          · rw [h2f]; cases h1.frag γ k <;> rfl

/-- Embed a valid `GroundHeap` into `WorldUR`. -/
noncomputable def groundWorld (h : GroundHeap) (hv : h.GhostValid) : WorldUR :=
  (◯V (groundPhysFrag h.phys), ((Iris.UCMRA.unit : StopTraceUR), groundGhostUR h hv))

theorem groundWorld_empty :
    groundWorld GroundHeap.empty GroundHeap.empty_ghostValid = Iris.UCMRA.unit := by
  refine Prod.ext ?_ (Prod.ext rfl groundGhostUR_empty)
  exact congrArg View.Frag groundPhysFrag_empty

theorem groundWorld_op_of_disjoint {h1 h2 : GroundHeap}
    (hd : h1.Disjoint h2) (hv1 : h1.GhostValid) (hv2 : h2.GhostValid) :
    groundWorld (h1.union h2) (GroundHeap.ghostValid_union hd hv1 hv2) =
      groundWorld h1 hv1 • groundWorld h2 hv2 := by
  refine Prod.ext ?_ (Prod.ext Iris.UCMRA.unit_left_id.symm
    (groundGhostUR_op_of_disjoint hd hv1 hv2))
  exact congrArg View.Frag (groundPhysFrag_op_of_disjoint hd)

theorem worldUR_validN_of_rel_ghost {s : State} {f : MachineFrag} {g : GhostUR}
    (hva : UserVaMapped s.mem) (hsig : SigStateInv s)
    (hrel : MachineRelProp s f) (hg : ✓{0} g) :
    ✓{0} ((◯V f, ((Iris.UCMRA.unit : StopTraceUR), g)) : WorldUR) :=
  ⟨(View.frag_validN_iff (R := MachineViewRel) (n := 0)).mpr ⟨⟨s⟩, hva, hsig, hrel⟩,
   ⟨Iris.UCMRA.unit_valid.validN, hg⟩⟩

theorem groundWorld_validN_of_matches {s : State} {h : GroundHeap}
    (hva : UserVaMapped s.mem) (hsig : SigStateInv s) (hm : h.Matches s.mem) :
    ✓{0} (groundWorld h hm.2) :=
  worldUR_validN_of_rel_ghost hva hsig (machineRelProp_groundPhysFrag hm.1)
    (groundGhostUR_validN h hm.2)

/-! ## Projection `WorldUR → GroundHeap` (`extractGroundHeap`) -/

/-- Project `DataCellUR` data memory at `s.mem` to a ground physical map. -/
def physOfDataMem (m : Memory) (dm : BitVec 64 → Option DataCellUR) :
    BitVec 64 → Option GroundCell := fun a =>
  match dm a with
  | none => none
  | some (.inl (.excl ⟨.uninit⟩)) => some (.rw (m.read8 a))
  | some (.inl (.excl ⟨.protNone⟩)) => some .protNone
  | some (.inl (.excl ⟨.lazyFree⟩)) => some .lazy
  | some (.inr (.own q, _)) => if q.val = 1 then some (.rw (m.read8 a)) else some (.ro (m.read8 a))
  | some (.inr (.discard, _)) => some (.ro (m.read8 a))
  | some (.inr (.ownDiscard _, _)) => some (.ro (m.read8 a))
  | some (.inl .invalid) => none
  | some .invalid => none

/-- Project `.authNatMap` authoritative maps from `GhostUR`. -/
noncomputable def authOfGhost (g : GhostUR) :
    Nat → Option (Nat → Option (List (BitVec 8))) := fun γ =>
  match (g .authNatMap).car γ with
  | some v =>
    match v.auth with
    | some (_, ag) => agreeValOpt ag
    | none => none
  | none => none

/-- Project `.authNatMap` fragment entries from `GhostUR`. -/
noncomputable def fragOfGhost (g : GhostUR) :
    Nat → Nat → Option (List (BitVec 8)) := fun γ k =>
  match (g .authNatMap).car γ with
  | some v =>
    match v.frag.car k with
    | some (_, ag) => agreeValOpt ag
    | none => none
  | none => none

/-- Extract a `GroundHeap` from a concrete `(m, f, g)` triple. -/
noncomputable def extractGroundHeap (m : Memory) (f : MachineFrag) (g : GhostUR) : GroundHeap where
  phys := physOfDataMem m f.dataMem
  auth := authOfGhost g
  frag := fragOfGhost g

theorem physOfDataMem_matches {s : State} {f : MachineFrag} (hrel : MachineRelProp s f) :
    GroundHeap.PhysMatches (physOfDataMem s.mem f.dataMem) s.mem := by
  intro a c hc
  dsimp only [physOfDataMem] at hc
  cases hdm : f.dataMem a with
  | none => rw [hdm] at hc; nomatch hc
  | some cell =>
    rw [hdm] at hc
    have hcell := hrel.2.2.1 a cell hdm
    rcases cell with (⟨⟨tag⟩⟩ | _) | ⟨dq, ag⟩ | _
    · cases tag with
      | uninit =>
        injection hc with heq; subst heq
        exact ⟨rfl, hcell.1, hcell.2⟩
      | protNone =>
        injection hc with heq; subst heq
        exact hcell
      | lazyFree =>
        injection hc with heq; subst heq
        exact hcell
    · nomatch hc
    · obtain ⟨_, b, _, hnlf, hr8, hperm⟩ := hcell
      cases dq with
      | own q =>
        dsimp only at hc
        split at hc
        · injection hc with heq; subst heq
          exact ⟨rfl, hperm, hnlf⟩
        · injection hc with heq; subst heq
          exact ⟨rfl, by rw [hperm]; rfl, hnlf⟩
      | discard =>
        injection hc with heq; subst heq
        exact ⟨rfl, hperm, hnlf⟩
      | ownDiscard q =>
        injection hc with heq; subst heq
        exact ⟨rfl, by rw [hperm]; rfl, hnlf⟩
    · nomatch hc

theorem ghostOf_ghostValid {m : Memory} {f : MachineFrag} {g : GhostUR} (hg : ✓{0} g) :
    (extractGroundHeap m f g).GhostValid := by
  dsimp only [extractGroundHeap, GroundHeap.GhostValid]
  refine ⟨?_, ?_, ?_⟩
  · obtain ⟨B, hB⟩ := (g .authNatMap).bound
    refine ⟨B, fun γ hγ => ⟨?_, fun k => ?_⟩⟩
    · simp [authOfGhost, hB γ hγ]
    · simp [fragOfGhost, hB γ hγ]
  · intro γ
    cases hγ : (g .authNatMap).car γ with
    | none => exact ⟨0, fun k _ => by simp [fragOfGhost, hγ]⟩
    | some v =>
      obtain ⟨BK, hBK⟩ := v.frag.bound
      exact ⟨BK, fun k hk => by simp [fragOfGhost, hγ, hBK k hk]⟩
  · intro γ mp k bs ha hf
    dsimp only [authOfGhost] at ha
    dsimp only [fragOfGhost] at hf
    cases hγ : (g .authNatMap).car γ with
    | none => rw [hγ] at ha; nomatch ha
    | some v =>
      rw [hγ] at ha hf; dsimp only at ha hf
      have hv : ✓{0} v := by
        have := hg .authNatMap γ
        rwa [hγ] at this
      cases hva : v.auth with
      | none => rw [hva] at ha; nomatch ha
      | some pa =>
        rcases pa with ⟨dqa, aga⟩
        rw [hva] at ha; dsimp only at ha
        have haga : aga = Iris.toAgree ⟨mp⟩ := agreeValOpt_eq_some_iff.mp ha
        cases hvf : v.frag.car k with
        | none => rw [hvf] at hf; nomatch hf
        | some pf =>
          rcases pf with ⟨dqf, agf⟩
          rw [hvf] at hf; dsimp only at hf
          have hagf : agf = Iris.toAgree ⟨bs⟩ := agreeValOpt_eq_some_iff.mp hf
          dsimp only [Iris.CMRA.ValidN, View.ValidN] at hv
          rw [hva] at hv
          obtain ⟨_, ⟨mp'⟩, hdist, hrelv⟩ := hv
          have hmp_eq : mp' = mp := by
            have hd := hdist.symm.trans (Iris.OFE.Dist.of_eq haga)
            exact congrArg DiscreteVal.val (Iris.toAgree.inj hd)
          subst hmp_eq
          obtain ⟨_, bs', hagf', hmk⟩ := hrelv k (dqf, agf) hvf
          have hbs_eq : bs' = bs := by
            have := hagf'.symm.trans hagf
            exact congrArg DiscreteVal.val (Iris.Agree.toAgree_inj this)
          subst hbs_eq
          exact hmk

theorem extractGroundHeap_matches {s : State} {f : MachineFrag} {g : GhostUR}
    (hrel : MachineRelProp s f) (hg : ✓{0} g) :
    (extractGroundHeap s.mem f g).Matches s.mem :=
  ⟨physOfDataMem_matches hrel, ghostOf_ghostValid hg⟩

theorem extractGroundHeap_groundWorld {m : Memory} {h : GroundHeap}
    (hm : h.Matches m) :
    extractGroundHeap m (groundPhysFrag h.phys) (groundGhostUR h hm.2) = h := by
  apply GroundHeap.ext
  · funext a
    dsimp only [extractGroundHeap, physOfDataMem, groundPhysFrag]
    cases hpa : h.phys a with
    | none => rfl
    | some gc =>
      have hg := hm.1 a gc hpa
      cases gc with
      | rw b =>
        change (if (1 : Rat) = 1 then some (GroundCell.rw (m.read8 a)) else _) = some (GroundCell.rw b)
        simp [hg.1]
      | ro b =>
        change some (GroundCell.ro (m.read8 a)) = some (GroundCell.ro b)
        rw [hg.1]
      | protNone => rfl
      | lazy => rfl
  · funext γ
    dsimp only [extractGroundHeap, authOfGhost]
    by_cases he : h.auth γ = none ∧ ∀ k, h.frag γ k = none
    · rw [groundGhostUR_authNatMap_car_none he, he.1]
    · rw [groundGhostUR_authNatMap_car_some he]
      dsimp only [groundNatMapView]
      cases ha : h.auth γ with
      | none => rfl
      | some mp => exact agreeValOpt_toAgree mp
  · funext γ k
    dsimp only [extractGroundHeap, fragOfGhost]
    by_cases he : h.auth γ = none ∧ ∀ k, h.frag γ k = none
    · rw [groundGhostUR_authNatMap_car_none he, he.2 k]
    · rw [groundGhostUR_authNatMap_car_some he]
      dsimp only [groundNatMapView]
      cases hf : h.frag γ k with
      | none => rfl
      | some bs => exact agreeValOpt_toAgree bs

/-! ## Composition & Compatibility Lemmas -/

theorem machineRelProp_op_groundPhys {s : State} {f : MachineFrag}
    {phys : BitVec 64 → Option GroundCell}
    (hrel : MachineRelProp s f)
    (hm : GroundHeap.PhysMatches phys s.mem)
    (hdisj : ∀ a, physOfDataMem s.mem f.dataMem a = none ∨ phys a = none ∨
      ∃ b, physOfDataMem s.mem f.dataMem a = some (.ro b) ∧ phys a = some (.ro b)) :
    MachineRelProp s (f • groundPhysFrag phys) := by
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc,
    hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, hor, hori, hsm, hsp⟩
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · simpa [MachineFrag.op_regs, groundPhysFrag, opt_op_none_id] using hregs
  · simpa [MachineFrag.op_tpidr, groundPhysFrag, opt_op_none_id] using htpidr
  · intro a c hc
    change (f.dataMem a • (phys a).map groundCellToDataCell) = some c at hc
    cases hfa : f.dataMem a with
    | none =>
      rw [hfa, opt_none_op_id] at hc
      exact (machineRelProp_groundPhysFrag hm).2.2.1 a c hc
    | some c1 =>
      cases hpa : phys a with
      | none =>
        rw [hfa, hpa, Option.map_none, opt_op_none_id] at hc
        injection hc with heq; subst heq
        exact hdata a c1 hfa
      | some gc =>
        have hcell1 := hdata a c1 hfa
        have hgc := hm a gc hpa
        rcases hdisj a with hfn | hpn | ⟨b, hfro, hpro⟩
        · dsimp only [physOfDataMem] at hfn
          rw [hfa] at hfn
          rcases c1 with (⟨⟨tag⟩⟩ | _) | ⟨dq1, ag1⟩ | _
          · cases tag <;> nomatch hfn
          · exact False.elim hcell1
          · cases dq1 with
            | own q => dsimp only at hfn; split at hfn <;> nomatch hfn
            | discard => nomatch hfn
            | ownDiscard _ => nomatch hfn
          · exact False.elim hcell1
        · rw [hpa] at hpn; nomatch hpn
        · rw [hpa] at hpro; injection hpro with heq; subst heq
          dsimp only [physOfDataMem] at hfro
          rw [hfa] at hfro
          rw [hfa, hpa, Option.map_some] at hc
          change some (c1 • groundCellToDataCell (.ro b)) = some c at hc
          injection hc with hceq; subst hceq
          rcases c1 with (⟨⟨tag⟩⟩ | _) | ⟨dq1, ag1⟩ | _
          · cases tag <;> nomatch hfro
          · exact False.elim hcell1
          · obtain ⟨hdq1, b1, rfl, hnlf, hr8, hperm1⟩ := hcell1
            obtain ⟨hr8', hperm', _⟩ := hgc
            have hb_eq : b1 = b := hr8.symm.trans hr8'
            subst hb_eq
            change DataCellRel s.mem a (.inr (dq1 • .discard,
              Iris.toAgree (DiscreteVal.mk b1) • Iris.toAgree (DiscreteVal.mk b1)))
            rw [Iris.Agree.idemp]
            cases dq1 with
            | own q =>
              dsimp only at hfro
              by_cases hq1 : q.val = 1
              · simp only [hq1, ↓reduceIte] at hfro; nomatch hfro
              · have hqle : q.val ≤ 1 := hdq1
                have hqlt : q.val < 1 := by grind
                exact ⟨hqlt, b1, rfl, hnlf, hr8, hperm1⟩
            | discard =>
              exact ⟨trivial, b1, rfl, hnlf, hr8, hperm1⟩
            | ownDiscard q =>
              exact ⟨hdq1, b1, rfl, hnlf, hr8, hperm1⟩
          · exact False.elim hcell1
  · intro a ag hag
    change Iris.CMRA.op (f.codeMem a) (none : Option CodeCellUR) = some ag at hag
    rw [opt_op_none_id] at hag; exact hcode a ag hag
  · intro a ag hag
    change Iris.CMRA.op (f.anonMem a) (none : Option (Iris.Agree (DiscreteVal Bool))) = some ag at hag
    rw [opt_op_none_id] at hag; exact hanon a ag hag
  · simpa [MachineFrag.op_brk, groundPhysFrag, opt_op_none_id] using hbrk
  · change f.physBudget.val + 0 ≤ s.physMemAvail; simpa using hphys
  · intro fd x hx
    change Iris.CMRA.op (f.fds fd) (none : Option (Iris.DFrac × Iris.Agree (DiscreteVal Arm64.FdEntry))) = some x at hx
    rw [opt_op_none_id] at hx; exact hfds fd x hx
  · change f.fdCredit.val + 0 ≤ freeDynamicFds s.fs; simpa using hfdc
  · simpa [MachineFrag.op_stdin, groundPhysFrag, opt_op_none_id] using hstdin
  · simpa [MachineFrag.op_stdout, groundPhysFrag, opt_op_none_id] using hstdout
  · simpa [MachineFrag.op_stderr, groundPhysFrag, opt_op_none_id] using hstderr
  · simpa [MachineFrag.op_fsEntries, groundPhysFrag, opt_op_none_id] using hfs
  · simpa [MachineFrag.op_vaSlots, groundPhysFrag, vaAccount_unit_right_id] using hva
  · simpa [MachineFrag.op_sigActions, groundPhysFrag, opt_op_none_id] using hsa
  · simpa [MachineFrag.op_sigAltStack, groundPhysFrag, opt_op_none_id] using hsas
  · intro k hk
    change ExclBound.opOpt f.exclBound.bound none = some k at hk
    cases hf_b : f.exclBound.bound
    · rw [hf_b] at hk; nomatch hk
    · rw [hf_b] at hk; exact hexcl k (hf_b.trans hk)
  · simpa [MachineFrag.op_oracle, groundPhysFrag, opt_op_none_id] using hor
  · simpa [MachineFrag.op_oracleIdx, groundPhysFrag, opt_op_none_id] using hori
  · simpa [MachineFrag.op_sigMask, groundPhysFrag, opt_op_none_id] using hsm
  · simpa [MachineFrag.op_sigPending, groundPhysFrag, opt_op_none_id] using hsp

/-- Frozen read-only/read-execute pool fragment over `frozenDom` (identical to `memPoolFrag`
    whenever `frozenDom` contains only non-`lazyFree` `Perm.rx` / `Perm.ro` bytes). -/
def frozenPoolFrag (m : Memory) (frozenDom : BitVec 64 → Bool) : MachineFrag where
  dataMem := fun a =>
    if frozenDom a && (m.perm a == some Perm.ro || m.perm a == some Perm.rx) && !m.isLazyFree a then
      some (.inr (.discard, Iris.toAgree ⟨m.read8 a⟩))
    else
      none
  codeMem := fun a =>
    if frozenDom a && m.perm a == some Perm.rx && !m.isLazyFree a then
      some (Iris.toAgree ⟨m.read8 a⟩)
    else
      none
  os := {}

theorem frozenPoolFrag_idemp (m : Memory) (frozenDom : BitVec 64 → Bool) :
    frozenPoolFrag m frozenDom • frozenPoolFrag m frozenDom = frozenPoolFrag m frozenDom := by
  refine MachineFrag.ext rfl rfl ?_ ?_ (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  · funext a
    change (frozenPoolFrag m frozenDom).dataMem a • (frozenPoolFrag m frozenDom).dataMem a = _
    dsimp only [frozenPoolFrag]
    split
    · change some (Iris.Csum.inr (Iris.DFrac.discard • Iris.DFrac.discard,
        Iris.toAgree (DiscreteVal.mk (m.read8 a)) • Iris.toAgree (DiscreteVal.mk (m.read8 a)))) = _
      rw [Iris.DFrac.op_discard, Iris.Agree.idemp]
    · rfl
  · funext a
    change (frozenPoolFrag m frozenDom).codeMem a • (frozenPoolFrag m frozenDom).codeMem a = _
    dsimp only [frozenPoolFrag]
    split
    · change some (Iris.toAgree (DiscreteVal.mk (m.read8 a)) • Iris.toAgree (DiscreteVal.mk (m.read8 a))) = _
      rw [Iris.Agree.idemp]
    · rfl

theorem machineRelProp_op_frozenPool {s : State} {f : MachineFrag} {frozenDom : BitVec 64 → Bool}
    (hrel : MachineRelProp s f)
    (hfrozen : ∀ a, frozenDom a = true →
      (s.mem.perm a = some Perm.rx ∨ s.mem.perm a = some Perm.ro) ∧ s.mem.isLazyFree a = false) :
    MachineRelProp s (frozenPoolFrag s.mem frozenDom • f) := by
  rcases hrel with ⟨hregs, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc,
    hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, hor, hori, hsm, hsp⟩
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · simpa [MachineFrag.op_regs, frozenPoolFrag, opt_none_op_id] using hregs
  · simpa [MachineFrag.op_tpidr, frozenPoolFrag, opt_none_op_id] using htpidr
  · intro a c hc
    change ((frozenPoolFrag s.mem frozenDom).dataMem a • f.dataMem a) = some c at hc
    by_cases hdom : frozenDom a = true
    · obtain ⟨hperm_rxro, hnlf⟩ := hfrozen a hdom
      have hmp : (frozenPoolFrag s.mem frozenDom).dataMem a =
          some (.inr (.discard, Iris.toAgree ⟨s.mem.read8 a⟩)) := by
        dsimp only [frozenPoolFrag]
        have hro_t : (s.mem.perm a == some Perm.ro || s.mem.perm a == some Perm.rx) = true := by
          rcases hperm_rxro with h | h <;> rw [h] <;> decide
        simp [hdom, hro_t, hnlf]
      rw [hmp] at hc
      cases hfa : f.dataMem a with
      | none =>
        rw [hfa, opt_op_none_id] at hc
        injection hc with heq; subst heq
        refine ⟨trivial, s.mem.read8 a, rfl, hnlf, rfl, ?_⟩
        rcases hperm_rxro with h | h <;> rw [h] <;> decide
      | some c2 =>
        have hcell2 := hdata a c2 hfa
        rcases c2 with (⟨⟨tag⟩⟩ | _) | ⟨dq2, ag2⟩ | _
        · cases tag <;> rcases hperm_rxro with h | h <;>
            (dsimp only [DataCellRel] at hcell2; rw [h] at hcell2;
             first | cases hcell2.1 | cases hcell2)
        · exact False.elim hcell2
        · obtain ⟨_, b2, rfl, _, hr8, hperm2⟩ := hcell2
          cases dq2 with
          | discard =>
            rw [hfa] at hc
            change some (Iris.Csum.inr (Iris.CMRA.op Iris.DFrac.discard Iris.DFrac.discard,
              Iris.CMRA.op (Iris.toAgree (DiscreteVal.mk (s.mem.read8 a)))
                (Iris.toAgree (DiscreteVal.mk b2)))) = some c at hc
            rw [hr8, Iris.Agree.idemp] at hc
            injection hc with heq; subst heq
            exact ⟨trivial, b2, rfl, hnlf, hr8, hperm2⟩
          | own _ | ownDiscard _ =>
            rcases hperm_rxro with h | h <;> (rw [h] at hperm2; nomatch hperm2)
        · exact False.elim hcell2
    · have hdom_f : frozenDom a = false := Bool.eq_false_iff.mpr hdom
      have hmp : (frozenPoolFrag s.mem frozenDom).dataMem a = none := by
        simp [frozenPoolFrag, hdom_f]
      rw [hmp, opt_none_op_id] at hc
      exact hdata a c hc
  · intro a ag hag
    change ((frozenPoolFrag s.mem frozenDom).codeMem a • f.codeMem a) = some ag at hag
    by_cases hrx : (frozenDom a && (s.mem.perm a == some Perm.rx) && !s.mem.isLazyFree a) = true
    · have hmp : (frozenPoolFrag s.mem frozenDom).codeMem a =
          some (Iris.toAgree ⟨s.mem.read8 a⟩) := by
        dsimp only [frozenPoolFrag]; rw [hrx]; rfl
      have hperm_rx : s.mem.perm a = some Perm.rx := by
        have h1 : (s.mem.perm a == some Perm.rx) = true := by
          simp only [Bool.and_eq_true] at hrx; exact hrx.1.2
        exact eq_of_beq h1
      have hnlf : s.mem.isLazyFree a = false := by
        simp only [Bool.and_eq_true, Bool.not_eq_true'] at hrx; exact hrx.2
      rw [hmp] at hag
      cases hfa : f.codeMem a with
      | none =>
        rw [hfa, opt_op_none_id] at hag
        injection hag with heq; subst heq
        exact ⟨s.mem.read8 a, rfl, hperm_rx, hnlf, rfl⟩
      | some ag2 =>
        obtain ⟨b2, rfl, _, _, hr8⟩ := hcode a ag2 hfa
        rw [hfa] at hag
        change some (Iris.CMRA.op (Iris.toAgree (DiscreteVal.mk (s.mem.read8 a)))
          (Iris.toAgree (DiscreteVal.mk b2))) = some ag at hag
        rw [hr8, Iris.Agree.idemp] at hag
        injection hag with heq; subst heq
        exact ⟨b2, rfl, hperm_rx, hnlf, hr8⟩
    · have hrx_f : (frozenDom a && (s.mem.perm a == some Perm.rx) && !s.mem.isLazyFree a) = false :=
        Bool.eq_false_iff.mpr hrx
      have hmp : (frozenPoolFrag s.mem frozenDom).codeMem a = none := by
        dsimp only [frozenPoolFrag]; rw [hrx_f]; rfl
      rw [hmp, opt_none_op_id] at hag
      exact hcode a ag hag
  · intro a ag hag
    change Iris.CMRA.op (none : Option (Iris.Agree (DiscreteVal Bool))) (f.anonMem a) = some ag at hag
    rw [opt_none_op_id] at hag; exact hanon a ag hag
  · simpa [MachineFrag.op_brk, frozenPoolFrag, opt_none_op_id] using hbrk
  · change 0 + f.physBudget.val ≤ s.physMemAvail; simpa using hphys
  · intro fd x hx
    change Iris.CMRA.op (none : Option (Iris.DFrac × Iris.Agree (DiscreteVal Arm64.FdEntry))) (f.fds fd) = some x at hx
    rw [opt_none_op_id] at hx; exact hfds fd x hx
  · change 0 + f.fdCredit.val ≤ freeDynamicFds s.fs; simpa using hfdc
  · simpa [MachineFrag.op_stdin, frozenPoolFrag, opt_none_op_id] using hstdin
  · simpa [MachineFrag.op_stdout, frozenPoolFrag, opt_none_op_id] using hstdout
  · simpa [MachineFrag.op_stderr, frozenPoolFrag, opt_none_op_id] using hstderr
  · simpa [MachineFrag.op_fsEntries, frozenPoolFrag, opt_none_op_id] using hfs
  · simpa [MachineFrag.op_vaSlots, frozenPoolFrag, vaAccount_unit_left_id] using hva
  · simpa [MachineFrag.op_sigActions, frozenPoolFrag, opt_none_op_id] using hsa
  · simpa [MachineFrag.op_sigAltStack, frozenPoolFrag, opt_none_op_id] using hsas
  · intro k hk
    change ExclBound.opOpt none f.exclBound.bound = some k at hk
    exact hexcl k hk
  · simpa [MachineFrag.op_oracle, frozenPoolFrag, opt_none_op_id] using hor
  · simpa [MachineFrag.op_oracleIdx, frozenPoolFrag, opt_none_op_id] using hori
  · simpa [MachineFrag.op_sigMask, frozenPoolFrag, opt_none_op_id] using hsm
  · simpa [MachineFrag.op_sigPending, frozenPoolFrag, opt_none_op_id] using hsp

theorem machineRelProp_op_regs {s : State} {f : MachineFrag}
    (hregs_none : f.regs = none) (hrel : MachineRelProp s f) :
    MachineRelProp s (fragRegs (MachineRegs.ofState s) • f) := by
  rcases hrel with ⟨_, htpidr, hdata, hcode, hanon, hbrk, hphys, hfds, hfdc,
    hstdin, hstdout, hstderr, hfs, hva, hsa, hsas, hexcl, hor, hori, hsm, hsp⟩
  refine ⟨?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_, ?_⟩
  · change ExclOptRel _ (Iris.CMRA.op (some (Iris.Excl.excl ⟨MachineRegs.ofState s⟩)) f.regs)
    rw [hregs_none, opt_op_none_id]; rfl
  · simpa [MachineFrag.op_tpidr, fragRegs, opt_none_op_id] using htpidr
  · intro a c hc; change Iris.CMRA.op (none : Option DataCellUR) (f.dataMem a) = some c at hc
    rw [opt_none_op_id] at hc; exact hdata a c hc
  · intro a ag hag; change Iris.CMRA.op (none : Option CodeCellUR) (f.codeMem a) = some ag at hag
    rw [opt_none_op_id] at hag; exact hcode a ag hag
  · intro a ag hag; change Iris.CMRA.op (none : Option (Iris.Agree (DiscreteVal Bool))) (f.anonMem a) = some ag at hag
    rw [opt_none_op_id] at hag; exact hanon a ag hag
  · simpa [MachineFrag.op_brk, fragRegs, opt_none_op_id] using hbrk
  · change 0 + f.physBudget.val ≤ s.physMemAvail; simpa using hphys
  · intro fd x hx; change Iris.CMRA.op (none : Option (Iris.DFrac × Iris.Agree (DiscreteVal Arm64.FdEntry))) (f.fds fd) = some x at hx
    rw [opt_none_op_id] at hx; exact hfds fd x hx
  · change 0 + f.fdCredit.val ≤ freeDynamicFds s.fs; simpa using hfdc
  · simpa [MachineFrag.op_stdin, fragRegs, opt_none_op_id] using hstdin
  · simpa [MachineFrag.op_stdout, fragRegs, opt_none_op_id] using hstdout
  · simpa [MachineFrag.op_stderr, fragRegs, opt_none_op_id] using hstderr
  · simpa [MachineFrag.op_fsEntries, fragRegs, opt_none_op_id] using hfs
  · simpa [MachineFrag.op_vaSlots, fragRegs, vaAccount_unit_left_id] using hva
  · simpa [MachineFrag.op_sigActions, fragRegs, opt_none_op_id] using hsa
  · simpa [MachineFrag.op_sigAltStack, fragRegs, opt_none_op_id] using hsas
  · intro k hk
    change ExclBound.opOpt none f.exclBound.bound = some k at hk
    exact hexcl k hk
  · simpa [MachineFrag.op_oracle, fragRegs, opt_none_op_id] using hor
  · simpa [MachineFrag.op_oracleIdx, fragRegs, opt_none_op_id] using hori
  · simpa [MachineFrag.op_sigMask, fragRegs, opt_none_op_id] using hsm
  · simpa [MachineFrag.op_sigPending, fragRegs, opt_none_op_id] using hsp

theorem ghostUR_validN_op_groundGhost {g : GhostUR} {h : GroundHeap}
    (hg : ✓{0} g) (hv : h.GhostValid)
    (hdisj_a : ∀ γ, authOfGhost g γ = none ∨ h.auth γ = none)
    (hdisj_f : ∀ γ k, fragOfGhost g γ k = none ∨ h.frag γ k = none)
    (hdisj_af : ∀ γ mp k bs,
      ((authOfGhost g γ = some mp ∧ h.frag γ k = some bs) ∨
       (h.auth γ = some mp ∧ fragOfGhost g γ k = some bs)) → mp k = some bs) :
    ✓{0} (g • groundGhostUR h hv) := by
  intro s
  cases s with
  | exclNat | exclBytes | agreeBytes | dfracNat | dfracBytes =>
    change ✓{0} (Iris.CMRA.op (g _) Iris.UCMRA.unit)
    rw [ucmra_unit_right_id]
    exact hg _
  | authNatMap =>
    intro γ
    change ✓{0} (((g • groundGhostUR h hv) .authNatMap).car γ)
    rw [ghostUR_op_car]
    cases hgγ : (g .authNatMap).car γ with
    | none =>
      rw [opt_none_op_id]
      by_cases he : h.auth γ = none ∧ ∀ k, h.frag γ k = none
      · rw [groundGhostUR_authNatMap_car_none he]; trivial
      · rw [groundGhostUR_authNatMap_car_some he]; exact groundNatMapView_validN h hv γ
    | some v1 =>
      have hv1 : ✓{0} v1 := by
        have := hg .authNatMap γ; rwa [hgγ] at this
      by_cases he : h.auth γ = none ∧ ∀ k, h.frag γ k = none
      · rw [groundGhostUR_authNatMap_car_none he, opt_op_none_id]; exact hv1
      · rw [groundGhostUR_authNatMap_car_some he]
        change ✓{0} (v1 • groundNatMapView h hv γ)
        dsimp only [Iris.CMRA.ValidN, View.ValidN, Iris.CMRA.op, View.Op]
        have hfrag_disj : ∀ k, v1.frag.car k = none ∨ h.frag γ k = none := by
          intro k
          cases hfk : v1.frag.car k with
          | none => exact .inl rfl
          | some pf =>
            rcases pf with ⟨dqf, agf⟩
            have hvf : ✓{0} agf := by
              cases hva : v1.auth with
              | none =>
                dsimp only [Iris.CMRA.ValidN, View.ValidN] at hv1; rw [hva] at hv1
                obtain ⟨_, hrelv⟩ := hv1
                obtain ⟨_, bs', rfl, _⟩ := hrelv k (dqf, agf) hfk
                exact Iris.Agree.toAgree_validN
              | some pa =>
                dsimp only [Iris.CMRA.ValidN, View.ValidN] at hv1; rw [hva] at hv1
                obtain ⟨_, _, _, hrelv⟩ := hv1
                obtain ⟨_, bs', rfl, _⟩ := hrelv k (dqf, agf) hfk
                exact Iris.Agree.toAgree_validN
            obtain ⟨bs1, hbs1, _⟩ := agreeValOpt_of_validN hvf
            have hfg : fragOfGhost g γ k = some bs1 := by
              simp [fragOfGhost, hgγ, hfk, hbs1]
            rcases hdisj_f γ k with h1n | h2n
            · rw [hfg] at h1n; nomatch h1n
            · exact .inr h2n
        cases hv1a : v1.auth with
        | some pa1 =>
          rcases pa1 with ⟨dq1, ag1⟩
          dsimp only [Iris.CMRA.ValidN, View.ValidN] at hv1; rw [hv1a] at hv1
          obtain ⟨hdq1, ⟨mp1⟩, hdist1, hrelv1⟩ := hv1
          have hag1 : ag1 = Iris.toAgree ⟨mp1⟩ := Iris.OFE.Discrete.discrete_0 hdist1
          have hauth1 : authOfGhost g γ = some mp1 := by
            simp [authOfGhost, hgγ, hv1a, hag1, agreeValOpt_toAgree]
          have hha_none : h.auth γ = none := by
            rcases hdisj_a γ with h1n | h2n
            · rw [hauth1] at h1n; nomatch h1n
            · exact h2n
          have hv2a : (groundNatMapView h hv γ).auth = none := by
            simp [groundNatMapView, hha_none]
          rw [hv2a]
          dsimp only [Iris.optionOp]
          refine ⟨hdq1, ⟨mp1⟩, hdist1, fun k x hx => ?_⟩
          change (v1.frag.car k • (groundNatMapView h hv γ).frag.car k) = some x at hx
          rcases hfrag_disj k with h1n | h2n
          · rw [h1n, opt_none_op_id] at hx
            dsimp only [groundNatMapView] at hx
            cases hfk : h.frag γ k with
            | none => rw [hfk] at hx; nomatch hx
            | some bs =>
              rw [hfk] at hx; injection hx with heq; subst heq
              exact ⟨Iris.DFrac.valid_own_one, bs, rfl,
                hdisj_af γ mp1 k bs (.inl ⟨hauth1, hfk⟩)⟩
          · have hv2f : (groundNatMapView h hv γ).frag.car k = none := by
              simp [groundNatMapView, h2n]
            rw [hv2f, opt_op_none_id] at hx
            exact hrelv1 k x hx
        | none =>
          dsimp only [Iris.optionOp]
          dsimp only [Iris.CMRA.ValidN, View.ValidN] at hv1; rw [hv1a] at hv1
          obtain ⟨⟨mp1⟩, hrelv1⟩ := hv1
          cases hha : h.auth γ with
          | some mp2 =>
            have hv2a : (groundNatMapView h hv γ).auth = some (.own 1, Iris.toAgree ⟨mp2⟩) := by
              simp [groundNatMapView, hha]
            rw [hv2a]
            refine ⟨Iris.DFrac.valid_own_one.validN (n := 0), ⟨mp2⟩, .rfl, fun k x hx => ?_⟩
            change (v1.frag.car k • (groundNatMapView h hv γ).frag.car k) = some x at hx
            rcases hfrag_disj k with h1n | h2n
            · rw [h1n, opt_none_op_id] at hx
              dsimp only [groundNatMapView] at hx
              cases hfk : h.frag γ k with
              | none => rw [hfk] at hx; nomatch hx
              | some bs =>
                rw [hfk] at hx; injection hx with heq; subst heq
                exact ⟨Iris.DFrac.valid_own_one, bs, rfl, hv.2.2 γ mp2 k bs hha hfk⟩
            · have hv2f : (groundNatMapView h hv γ).frag.car k = none := by
                simp [groundNatMapView, h2n]
              rw [hv2f, opt_op_none_id] at hx
              obtain ⟨hdqf, bs1, hagf, _⟩ := hrelv1 k x hx
              have hfg : fragOfGhost g γ k = some bs1 := by
                rcases x with ⟨dqx, agx⟩
                dsimp only at hagf
                simp [fragOfGhost, hgγ, hx, hagf, agreeValOpt_toAgree]
              exact ⟨hdqf, bs1, hagf, hdisj_af γ mp2 k bs1 (.inr ⟨hha, hfg⟩)⟩
          | none =>
            have hv2a : (groundNatMapView h hv γ).auth = none := by
              simp [groundNatMapView, hha]
            rw [hv2a]
            let mp_comb : Nat → Option (List (BitVec 8)) := fun k =>
              match v1.frag.car k with
              | some _ => mp1 k
              | none => h.frag γ k
            refine ⟨⟨mp_comb⟩, fun k x hx => ?_⟩
            change (v1.frag.car k • (groundNatMapView h hv γ).frag.car k) = some x at hx
            rcases hfrag_disj k with h1n | h2n
            · rw [h1n, opt_none_op_id] at hx
              dsimp only [groundNatMapView] at hx
              cases hfk : h.frag γ k with
              | none => rw [hfk] at hx; nomatch hx
              | some bs =>
                rw [hfk] at hx; injection hx with heq; subst heq
                exact ⟨Iris.DFrac.valid_own_one, bs, rfl, by simp [mp_comb, h1n, hfk]⟩
            · have hv2f : (groundNatMapView h hv γ).frag.car k = none := by
                simp [groundNatMapView, h2n]
              rw [hv2f, opt_op_none_id] at hx
              obtain ⟨hdqf, bs1, hagf, hmk1⟩ := hrelv1 k x hx
              exact ⟨hdqf, bs1, hagf, by simp only [mp_comb, hx]; exact hmk1⟩

/-! ## Disjointness & Sub-Heap Extraction from Products -/

theorem extractGroundHeap_disjoint_groundWorld {s : State} {f : MachineFrag} {g : GhostUR}
    {hf : GroundHeap} {hfv : hf.GhostValid}
    (hrel : MachineRelProp s (f • groundPhysFrag hf.phys))
    (hg : ✓{0} (g • groundGhostUR hf hfv)) :
    (extractGroundHeap s.mem f g).Disjoint hf := by
  refine ⟨fun a => ?_, fun γ => ?_, fun γ k => ?_, fun γ mp k bs hpair => ?_⟩
  · cases hfa : f.dataMem a with
    | none => exact .inl (by simp [extractGroundHeap, physOfDataMem, hfa])
    | some c1 =>
      cases hpa : hf.phys a with
      | none => exact .inr (.inl rfl)
      | some gc =>
        have hcomb : (f • groundPhysFrag hf.phys).dataMem a =
            some (c1 • groundCellToDataCell gc) := by
          change (f.dataMem a • (hf.phys a).map groundCellToDataCell) = _
          rw [hfa, hpa]; rfl
        have hcell := hrel.2.2.1 a _ hcomb
        rcases c1 with (⟨⟨_⟩⟩ | _) | ⟨dq1, ag1⟩ | _
        · cases gc <;> exact False.elim hcell
        · cases gc <;> exact False.elim hcell
        · cases gc with
          | rw b =>
            obtain ⟨hdq, _⟩ := hcell
            exact False.elim (dfrac_not_valid_op_own_one dq1 hdq)
          | protNone | lazy => exact False.elim hcell
          | ro b =>
            obtain ⟨hdq, b', hag, _, hr8, _⟩ := hcell
            have hb : b' = b :=
              congrArg DiscreteVal.val (Iris.Agree.toAgree_inj
                (agree_eq_of_op_eq_toAgree (Iris.CMRA.comm.trans hag)).symm)
            subst hb
            cases dq1 with
            | own q =>
              have hqlt : q.val < 1 := Iris.CMRA.Valid.validN (n := 0) hdq
              have hne : q.val ≠ 1 := by grind
              exact .inr (.inr ⟨b', by simp [extractGroundHeap, physOfDataMem, hfa, hne, hr8], rfl⟩)
            | discard =>
              exact .inr (.inr ⟨b', by simp [extractGroundHeap, physOfDataMem, hfa, hr8], rfl⟩)
            | ownDiscard _ =>
              exact .inr (.inr ⟨b', by simp [extractGroundHeap, physOfDataMem, hfa, hr8], rfl⟩)
        · cases gc <;> exact False.elim hcell
  · cases ha : authOfGhost g γ with
    | none => exact .inl ha
    | some mp1 =>
      cases hfa : hf.auth γ with
      | none => exact .inr rfl
      | some mp2 =>
        exfalso
        dsimp only [authOfGhost] at ha
        cases hgγ : (g .authNatMap).car γ with
        | none => rw [hgγ] at ha; nomatch ha
        | some v1 =>
          rw [hgγ] at ha; dsimp only at ha
          cases hv1a : v1.auth with
          | none => rw [hv1a] at ha; nomatch ha
          | some pa1 =>
            rcases pa1 with ⟨dq1, ag1⟩
            have hne : ¬ (hf.auth γ = none ∧ ∀ k, hf.frag γ k = none) := fun h => by
              rw [hfa] at h; nomatch h.1
            have hvalid := hg .authNatMap γ
            rw [ghostUR_op_car, hgγ, groundGhostUR_authNatMap_car_some hne] at hvalid
            change ✓{0} (v1 • groundNatMapView hf hfv γ) at hvalid
            dsimp only [Iris.CMRA.ValidN, View.ValidN, Iris.CMRA.op, View.Op] at hvalid
            have hv2a : (groundNatMapView hf hfv γ).auth = some (.own 1, Iris.toAgree ⟨mp2⟩) := by
              simp [groundNatMapView, hfa]
            rw [hv1a, hv2a] at hvalid
            exact dfrac_not_validN_op_own_one dq1 hvalid.1
  · cases hfg : fragOfGhost g γ k with
    | none => exact .inl hfg
    | some bs1 =>
      cases hff : hf.frag γ k with
      | none => exact .inr rfl
      | some bs2 =>
        exfalso
        dsimp only [fragOfGhost] at hfg
        cases hgγ : (g .authNatMap).car γ with
        | none => rw [hgγ] at hfg; nomatch hfg
        | some v1 =>
          rw [hgγ] at hfg; dsimp only at hfg
          cases hv1f : v1.frag.car k with
          | none => rw [hv1f] at hfg; nomatch hfg
          | some pf1 =>
            rcases pf1 with ⟨dq1, ag1⟩
            have hne : ¬ (hf.auth γ = none ∧ ∀ k, hf.frag γ k = none) := fun h => by
              have := h.2 k; rw [hff] at this; nomatch this
            have hvalid := hg .authNatMap γ
            rw [ghostUR_op_car, hgγ, groundGhostUR_authNatMap_car_some hne] at hvalid
            change ✓{0} (v1 • groundNatMapView hf hfv γ) at hvalid
            have hv_frag : ✓{0} ((v1 • groundNatMapView hf hfv γ).frag) := by
              dsimp only [Iris.CMRA.ValidN, View.ValidN] at hvalid
              cases hva : (v1 • groundNatMapView hf hfv γ).auth with
              | none =>
                rw [hva] at hvalid; obtain ⟨a, hrelv⟩ := hvalid
                exact IsViewRel.rel_validN 0 a _ hrelv
              | some _ =>
                rw [hva] at hvalid; obtain ⟨_, a, _, hrelv⟩ := hvalid
                exact IsViewRel.rel_validN 0 a _ hrelv
            have hvk := hv_frag k
            change ✓{0} (v1.frag.car k • (groundNatMapView hf hfv γ).frag.car k) at hvk
            have hv2f : (groundNatMapView hf hfv γ).frag.car k =
                some (.own 1, Iris.toAgree ⟨bs2⟩) := by
              simp [groundNatMapView, hff]
            rw [hv1f, hv2f] at hvk
            exact dfrac_not_validN_op_own_one dq1 hvk.1
  · rcases hpair with ⟨ha1, hff⟩ | ⟨haf, hfg⟩
    · dsimp only [extractGroundHeap, authOfGhost] at ha1
      cases hgγ : (g .authNatMap).car γ with
      | none => rw [hgγ] at ha1; nomatch ha1
      | some v1 =>
        rw [hgγ] at ha1; dsimp only at ha1
        cases hv1a : v1.auth with
        | none => rw [hv1a] at ha1; nomatch ha1
        | some pa1 =>
          rcases pa1 with ⟨dq1, ag1⟩
          rw [hv1a] at ha1; dsimp only at ha1
          have hag1 : ag1 = Iris.toAgree ⟨mp⟩ := agreeValOpt_eq_some_iff.mp ha1
          have hne : ¬ (hf.auth γ = none ∧ ∀ k, hf.frag γ k = none) := fun h => by
            have := h.2 k; rw [hff] at this; nomatch this
          have hvalid := hg .authNatMap γ
          rw [ghostUR_op_car, hgγ, groundGhostUR_authNatMap_car_some hne] at hvalid
          change ✓{0} (v1 • groundNatMapView hf hfv γ) at hvalid
          dsimp only [Iris.CMRA.ValidN, View.ValidN, Iris.CMRA.op, View.Op] at hvalid
          have hfa_none : hf.auth γ = none := by
            cases hfa : hf.auth γ with
            | none => rfl
            | some mp2 =>
              have hv2a : (groundNatMapView hf hfv γ).auth = some (.own 1, Iris.toAgree ⟨mp2⟩) := by
                simp [groundNatMapView, hfa]
              rw [hv1a, hv2a] at hvalid
              exact False.elim (dfrac_not_validN_op_own_one dq1 hvalid.1)
          have hv2a : (groundNatMapView hf hfv γ).auth = none := by
            simp [groundNatMapView, hfa_none]
          rw [hv1a, hv2a] at hvalid
          dsimp only [Iris.optionOp] at hvalid
          obtain ⟨_, ⟨mp'⟩, hdist, hrelv⟩ := hvalid
          have hmp_eq : mp' = mp :=
            congrArg DiscreteVal.val (Iris.toAgree.inj (hdist.symm.trans (Iris.OFE.Dist.of_eq hag1)))
          subst hmp_eq
          have hv1f_none : v1.frag.car k = none := by
            cases hvf : v1.frag.car k with
            | none => rfl
            | some pf1 =>
              rcases pf1 with ⟨dqf1, agf1⟩
              have hv_frag := (IsViewRel.rel_validN 0 (⟨mp'⟩ : NatMapAuthCarrier) _ hrelv) k
              change ✓{0} (v1.frag.car k • (groundNatMapView hf hfv γ).frag.car k) at hv_frag
              have hv2f : (groundNatMapView hf hfv γ).frag.car k =
                  some (.own 1, Iris.toAgree ⟨bs⟩) := by
                simp [groundNatMapView, hff]
              rw [hvf, hv2f] at hv_frag
              exact False.elim (dfrac_not_validN_op_own_one dqf1 hv_frag.1)
          have hfk_comb : (v1.frag • (groundNatMapView hf hfv γ).frag).car k =
              some (.own 1, Iris.toAgree ⟨bs⟩) := by
            change v1.frag.car k • (groundNatMapView hf hfv γ).frag.car k = _
            rw [hv1f_none, opt_none_op_id]; simp [groundNatMapView, hff]
          obtain ⟨_, bs', hag', hmk⟩ := hrelv k _ hfk_comb
          have hbs_eq : bs' = bs :=
            congrArg DiscreteVal.val (Iris.Agree.toAgree_inj hag'.symm)
          subst hbs_eq
          exact hmk
    · dsimp only [extractGroundHeap, fragOfGhost] at hfg
      cases hgγ : (g .authNatMap).car γ with
      | none => rw [hgγ] at hfg; nomatch hfg
      | some v1 =>
        rw [hgγ] at hfg; dsimp only at hfg
        cases hv1f : v1.frag.car k with
        | none => rw [hv1f] at hfg; nomatch hfg
        | some pf1 =>
          rcases pf1 with ⟨dqf1, agf1⟩
          rw [hv1f] at hfg; dsimp only at hfg
          have hagf1 : agf1 = Iris.toAgree ⟨bs⟩ := agreeValOpt_eq_some_iff.mp hfg
          have hne : ¬ (hf.auth γ = none ∧ ∀ k, hf.frag γ k = none) := fun h => by
            rw [haf] at h; nomatch h.1
          have hvalid := hg .authNatMap γ
          rw [ghostUR_op_car, hgγ, groundGhostUR_authNatMap_car_some hne] at hvalid
          change ✓{0} (v1 • groundNatMapView hf hfv γ) at hvalid
          dsimp only [Iris.CMRA.ValidN, View.ValidN, Iris.CMRA.op, View.Op] at hvalid
          have hv2a : (groundNatMapView hf hfv γ).auth = some (.own 1, Iris.toAgree ⟨mp⟩) := by
            simp [groundNatMapView, haf]
          have hv1a_none : v1.auth = none := by
            cases hva : v1.auth with
            | none => rfl
            | some pa1 =>
              rcases pa1 with ⟨dq1, ag1⟩
              rw [hva, hv2a] at hvalid
              exact False.elim (dfrac_not_validN_op_own_one dq1 hvalid.1)
          rw [hv1a_none, hv2a] at hvalid
          dsimp only [Iris.optionOp] at hvalid
          obtain ⟨_, ⟨mp'⟩, hdist, hrelv⟩ := hvalid
          have hmp_eq : mp' = mp :=
            congrArg DiscreteVal.val (Iris.toAgree.inj hdist.symm)
          subst hmp_eq
          have hff_none : hf.frag γ k = none := by
            cases hff : hf.frag γ k with
            | none => rfl
            | some bs2 =>
              have hv_frag := (IsViewRel.rel_validN 0 (⟨mp'⟩ : NatMapAuthCarrier) _ hrelv) k
              change ✓{0} (v1.frag.car k • (groundNatMapView hf hfv γ).frag.car k) at hv_frag
              have hv2f : (groundNatMapView hf hfv γ).frag.car k =
                  some (.own 1, Iris.toAgree ⟨bs2⟩) := by
                simp [groundNatMapView, hff]
              rw [hv1f, hv2f] at hv_frag
              exact False.elim (dfrac_not_validN_op_own_one dqf1 hv_frag.1)
          have hfk_comb : (v1.frag • (groundNatMapView hf hfv γ).frag).car k =
              some (dqf1, agf1) := by
            change v1.frag.car k • (groundNatMapView hf hfv γ).frag.car k = _
            have hv2f : (groundNatMapView hf hfv γ).frag.car k = none := by
              simp [groundNatMapView, hff_none]
            rw [hv1f, hv2f, opt_op_none_id]
          obtain ⟨_, bs', hag', hmk⟩ := hrelv k _ hfk_comb
          have hbs_eq : bs' = bs :=
            congrArg DiscreteVal.val (Iris.Agree.toAgree_inj (hag'.symm.trans hagf1))
          subst hbs_eq
          exact hmk

theorem extractGroundHeap_sub_op_groundWorld {s : State} {f : MachineFrag} {g : GhostUR}
    {h1 : GroundHeap} {hv1 : h1.GhostValid}
    (hrel : MachineRelProp s (groundPhysFrag h1.phys • f))
    (hg : ✓{0} (groundGhostUR h1 hv1 • g)) :
    (h1.union (extractGroundHeap s.mem f g)).Sub
      (extractGroundHeap s.mem (groundPhysFrag h1.phys • f) (groundGhostUR h1 hv1 • g)) := by
  refine ⟨fun a c hc => ?_, fun γ mp ha => ?_, fun γ k bs hf => ?_⟩
  · dsimp only [GroundHeap.union] at hc
    dsimp only [extractGroundHeap, physOfDataMem]
    have hdm : (groundPhysFrag h1.phys • f).dataMem a =
        (h1.phys a).map groundCellToDataCell • f.dataMem a := rfl
    rw [hdm]
    cases h1a : h1.phys a with
    | none =>
      rw [h1a] at hc; dsimp only at hc
      rw [Option.map_none, opt_none_op_id]
      exact .inl hc
    | some gc =>
      rw [h1a] at hc; dsimp only at hc; injection hc with heq; subst heq
      cases hfa : f.dataMem a with
      | none =>
        rw [Option.map_some, opt_op_none_id]
        have hcell := hrel.2.2.1 a (groundCellToDataCell gc) (by
          rw [hdm, h1a, hfa]; rfl)
        cases gc with
        | rw b =>
          obtain ⟨_, b', hag, _, hr8, _⟩ := hcell
          have : b' = b := congrArg DiscreteVal.val (Iris.Agree.toAgree_inj hag.symm)
          subst this
          exact .inl (by
            change (if (1 : Rat) = 1 then some (GroundCell.rw (s.mem.read8 a)) else _) = _
            simp [hr8])
        | ro b =>
          obtain ⟨_, b', hag, _, hr8, _⟩ := hcell
          have : b' = b := congrArg DiscreteVal.val (Iris.Agree.toAgree_inj hag.symm)
          subst this; exact .inl (by dsimp only [groundCellToDataCell]; rw [hr8])
        | protNone => exact .inl rfl
        | lazy => exact .inl rfl
      | some c2 =>
        have hcomb : (groundPhysFrag h1.phys • f).dataMem a =
            some (groundCellToDataCell gc • c2) := by
          rw [hdm, h1a, hfa]; rfl
        have hcell := hrel.2.2.1 a _ hcomb
        cases gc with
        | rw b =>
          rcases c2 with (⟨⟨_⟩⟩ | _) | ⟨dq2, ag2⟩ | _
          · exact False.elim hcell
          · exact False.elim hcell
          · exact False.elim (dfrac_not_valid_op_own_one dq2 (Iris.CMRA.comm (x := Iris.DFrac.own 1) (y := dq2) ▸ hcell.1))
          · exact False.elim hcell
        | protNone | lazy =>
          rcases c2 with (⟨⟨_⟩⟩ | _) | ⟨_, _⟩ | _ <;> exact False.elim hcell
        | ro b =>
          rcases c2 with (⟨⟨_⟩⟩ | _) | ⟨dq2, ag2⟩ | _
          · exact False.elim hcell
          · exact False.elim hcell
          · obtain ⟨_, b', hag, _, hr8, _⟩ := hcell
            have hb : b' = b := congrArg DiscreteVal.val (Iris.Agree.toAgree_inj
              (agree_eq_of_op_eq_toAgree hag).symm)
            subst hb
            cases dq2 with
            | own _ => exact .inl (by change some (GroundCell.ro (s.mem.read8 a)) = some (GroundCell.ro b'); rw [hr8])
            | discard => exact .inl (by change some (GroundCell.ro (s.mem.read8 a)) = some (GroundCell.ro b'); rw [hr8])
            | ownDiscard _ => exact .inl (by change some (GroundCell.ro (s.mem.read8 a)) = some (GroundCell.ro b'); rw [hr8])
          · exact False.elim hcell
  · dsimp only [GroundHeap.union] at ha
    dsimp only [extractGroundHeap, authOfGhost]
    rw [ghostUR_op_car]
    cases h1a : h1.auth γ with
    | some mp1 =>
      rw [h1a] at ha; dsimp only at ha; injection ha with heq; subst heq
      have hne : ¬ (h1.auth γ = none ∧ ∀ k, h1.frag γ k = none) := fun h => by
        rw [h1a] at h; nomatch h.1
      have h1g := groundGhostUR_authNatMap_car_some (hv := hv1) hne
      rw [h1g]
      cases hgγ : (g .authNatMap).car γ with
      | none =>
        rw [opt_op_none_id]; dsimp only
        simp [groundNatMapView, h1a, agreeValOpt_toAgree]
      | some v2 =>
        have hv2a_none : v2.auth = none := by
          cases hva : v2.auth with
          | none => rfl
          | some pa2 =>
            rcases pa2 with ⟨dq2, ag2⟩
            have hvalid := hg .authNatMap γ
            rw [ghostUR_op_car, h1g, hgγ] at hvalid
            change ✓{0} (groundNatMapView h1 hv1 γ • v2) at hvalid
            dsimp only [Iris.CMRA.ValidN, View.ValidN, Iris.CMRA.op, View.Op] at hvalid
            have hv1a : (groundNatMapView h1 hv1 γ).auth = some (.own 1, Iris.toAgree ⟨mp1⟩) := by
              simp [groundNatMapView, h1a]
            rw [hv1a, hva] at hvalid
            exact False.elim (dfrac_not_validN_own_one_op dq2 hvalid.1)
        change (match (groundNatMapView h1 hv1 γ • v2).auth with
          | some (_, ag) => agreeValOpt ag | none => none) = _
        have hop_a : (groundNatMapView h1 hv1 γ • v2).auth = (groundNatMapView h1 hv1 γ).auth • v2.auth := rfl
        rw [hop_a, hv2a_none, opt_op_none_id]
        simp [groundNatMapView, h1a, agreeValOpt_toAgree]
    | none =>
      rw [h1a] at ha; dsimp only [extractGroundHeap, authOfGhost] at ha
      cases hgγ : (g .authNatMap).car γ with
      | none => rw [hgγ] at ha; nomatch ha
      | some v2 =>
        rw [hgγ] at ha; dsimp only at ha
        by_cases he : h1.auth γ = none ∧ ∀ k, h1.frag γ k = none
        · rw [groundGhostUR_authNatMap_car_none he, opt_none_op_id]; exact ha
        · rw [groundGhostUR_authNatMap_car_some he]
          change (match (groundNatMapView h1 hv1 γ • v2).auth with
            | some (_, ag) => agreeValOpt ag | none => none) = _
          have hop_a : (groundNatMapView h1 hv1 γ • v2).auth = (groundNatMapView h1 hv1 γ).auth • v2.auth := rfl
          have hv1a : (groundNatMapView h1 hv1 γ).auth = none := by simp [groundNatMapView, h1a]
          rw [hop_a, hv1a, opt_none_op_id]; exact ha
  · dsimp only [GroundHeap.union] at hf
    dsimp only [extractGroundHeap, fragOfGhost]
    rw [ghostUR_op_car]
    cases h1f : h1.frag γ k with
    | some bs1 =>
      rw [h1f] at hf; dsimp only at hf; injection hf with heq; subst heq
      have hne : ¬ (h1.auth γ = none ∧ ∀ k, h1.frag γ k = none) := fun h => by
        have := h.2 k; rw [h1f] at this; nomatch this
      have h1g := groundGhostUR_authNatMap_car_some (hv := hv1) hne
      rw [h1g]
      cases hgγ : (g .authNatMap).car γ with
      | none =>
        rw [opt_op_none_id]; dsimp only
        simp [groundNatMapView, h1f, agreeValOpt_toAgree]
      | some v2 =>
        have hv2f_none : v2.frag.car k = none := by
          cases hvf : v2.frag.car k with
          | none => rfl
          | some pf2 =>
            rcases pf2 with ⟨dq2, ag2⟩
            have hvalid := hg .authNatMap γ
            rw [ghostUR_op_car, h1g, hgγ] at hvalid
            change ✓{0} (groundNatMapView h1 hv1 γ • v2) at hvalid
            have hv_frag : ✓{0} ((groundNatMapView h1 hv1 γ • v2).frag) := by
              dsimp only [Iris.CMRA.ValidN, View.ValidN] at hvalid
              cases hva : (groundNatMapView h1 hv1 γ • v2).auth with
              | none =>
                rw [hva] at hvalid; obtain ⟨a, hrelv⟩ := hvalid
                exact IsViewRel.rel_validN 0 a _ hrelv
              | some _ =>
                rw [hva] at hvalid; obtain ⟨_, a, _, hrelv⟩ := hvalid
                exact IsViewRel.rel_validN 0 a _ hrelv
            have hvk := hv_frag k
            change ✓{0} ((groundNatMapView h1 hv1 γ).frag.car k • v2.frag.car k) at hvk
            have hv1f : (groundNatMapView h1 hv1 γ).frag.car k =
                some (.own 1, Iris.toAgree ⟨bs1⟩) := by
              simp [groundNatMapView, h1f]
            rw [hv1f, hvf] at hvk
            exact False.elim (dfrac_not_validN_own_one_op dq2 hvk.1)
        change (match (groundNatMapView h1 hv1 γ).frag.car k • v2.frag.car k with
          | some (_, ag) => agreeValOpt ag | none => none) = _
        rw [hv2f_none, opt_op_none_id]
        simp [groundNatMapView, h1f, agreeValOpt_toAgree]
    | none =>
      rw [h1f] at hf; dsimp only [extractGroundHeap, fragOfGhost] at hf
      cases hgγ : (g .authNatMap).car γ with
      | none => rw [hgγ] at hf; nomatch hf
      | some v2 =>
        rw [hgγ] at hf; dsimp only at hf
        by_cases he : h1.auth γ = none ∧ ∀ k, h1.frag γ k = none
        · rw [groundGhostUR_authNatMap_car_none he, opt_none_op_id]; exact hf
        · rw [groundGhostUR_authNatMap_car_some he]
          change (match (groundNatMapView h1 hv1 γ).frag.car k • v2.frag.car k with
            | some (_, ag) => agreeValOpt ag | none => none) = _
          have hv1f : (groundNatMapView h1 hv1 γ).frag.car k = none := by
            simp [groundNatMapView, h1f]
          rw [hv1f, opt_none_op_id]; exact hf

/-! ## Exact & State-Indexed Holding Predicates (`GroundHoldsExactRaw`, `GroundHoldsAtRaw`) -/

/-- State-independent exact holding predicate: `P` holds directly at `groundWorld h hv`. -/
def GroundHoldsExactRaw (h : GroundHeap) (P : Iris.UPred WorldUR) : Prop :=
  ∃ (hv : h.GhostValid),
    ∀ (hw : ✓{0} (groundWorld h hv)), P 0 ⟨groundWorld h hv, hw⟩

/-- State-indexed holding predicate: `P` holds at some valid `(◯V f, ε, g)` matching `s` and
    projecting to `h` with `f.regs = none`. -/
def GroundHoldsAtRaw (s : State) (h : GroundHeap) (P : Iris.UPred WorldUR) : Prop :=
  ∃ (f : MachineFrag) (g : GhostUR) (hv : ✓{0} g)
    (hva : UserVaMapped s.mem) (hsig : SigStateInv s) (_hregs : f.regs = none)
    (hrel : MachineRelProp s f),
    h = extractGroundHeap s.mem f g ∧
    P 0 ⟨(◯V f, ((Iris.UCMRA.unit : StopTraceUR), g)),
      worldUR_validN_of_rel_ghost hva hsig hrel hv⟩

namespace GroundHoldsExactRaw

theorem ghostValid {h : GroundHeap} {P : Iris.UPred WorldUR} (hp : GroundHoldsExactRaw h P) :
    h.GhostValid := hp.1

theorem entails {h : GroundHeap} {P Q : Iris.UPred WorldUR}
    (hent : P ⊢ Q) (hp : GroundHoldsExactRaw h P) : GroundHoldsExactRaw h Q :=
  ⟨hp.1, fun hw => hent 0 ⟨groundWorld h hp.1, hw⟩ (hp.2 hw)⟩

theorem emp : GroundHoldsExactRaw GroundHeap.empty iprop(emp) :=
  ⟨GroundHeap.empty_ghostValid, fun _ => trivial⟩

theorem pure {φ : Prop} (hφ : φ) : GroundHoldsExactRaw GroundHeap.empty iprop(⌜φ⌝) :=
  ⟨GroundHeap.empty_ghostValid, fun _ => hφ⟩

theorem ownM {h : GroundHeap} (hv : h.GhostValid) :
    GroundHoldsExactRaw h (UPred.ownM (groundWorld h hv)) :=
  ⟨hv, fun _ => ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq ucmra_unit_right_id.symm⟩⟩

theorem sep {h1 h2 : GroundHeap} {P1 P2 : Iris.UPred WorldUR}
    (hd : h1.Disjoint h2)
    (hp1 : GroundHoldsExactRaw h1 P1) (hp2 : GroundHoldsExactRaw h2 P2) :
    GroundHoldsExactRaw (h1.union h2) iprop(P1 ∗ P2) := by
  obtain ⟨hv1, h1'⟩ := hp1
  obtain ⟨hv2, h2'⟩ := hp2
  refine ⟨GroundHeap.ghostValid_union hd hv1 hv2, fun hw => ?_⟩
  have heq := groundWorld_op_of_disjoint hd hv1 hv2
  have hw_op : ✓{0} (groundWorld h1 hv1 • groundWorld h2 hv2) := heq ▸ hw
  have hw1 : ✓{0} (groundWorld h1 hv1) := Iris.CMRA.validN_op_left hw_op
  have hw2 : ✓{0} (groundWorld h2 hv2) := cmra_validN_op_right hw_op
  exact ⟨groundWorld h1 hv1, groundWorld h2 hv2, Iris.OFE.Dist.of_eq heq, h1' hw1, h2' hw2⟩

theorem exists_intro {α : Sort _} {h : GroundHeap} {Φ : α → Iris.UPred WorldUR}
    (x : α) (hp : GroundHoldsExactRaw h (Φ x)) :
    GroundHoldsExactRaw h iprop(∃ y, Φ y) :=
  ⟨hp.1, fun hw => ⟨Φ x, ⟨x, rfl⟩, hp.2 hw⟩⟩

theorem to_holdsAt {s : State} {h : GroundHeap} {P : Iris.UPred WorldUR}
    (hva : UserVaMapped s.mem) (hsig : SigStateInv s) (hm : h.Matches s.mem)
    (hp : GroundHoldsExactRaw h P) :
    GroundHoldsAtRaw s h P := by
  obtain ⟨hv, hp'⟩ := hp
  refine ⟨groundPhysFrag h.phys, groundGhostUR h hv, groundGhostUR_validN h hv,
    hva, hsig, rfl, machineRelProp_groundPhysFrag hm.1,
    (extractGroundHeap_groundWorld hm).symm, hp' (groundWorld_validN_of_matches hva hsig hm)⟩

theorem sep_holdsAt {s : State} {h1 h2 : GroundHeap} {P1 P2 : Iris.UPred WorldUR}
    (hd : h1.Disjoint h2) (hm1 : h1.Matches s.mem)
    (hp1 : GroundHoldsExactRaw h1 P1) (hp2 : GroundHoldsAtRaw s h2 P2) :
    GroundHoldsAtRaw s (h1.union h2) iprop(P1 ∗ P2) := by
  obtain ⟨hv1, hp1'⟩ := hp1
  obtain ⟨f2, g2, hvg2, hva, hsig, hregs2, hrel2, hh2, hp2'⟩ := hp2
  have hd_sym : h2.Disjoint h1 := GroundHeap.disjoint_symm hd
  have hrel_comb : MachineRelProp s (groundPhysFrag h1.phys • f2) := by
    rw [Iris.CMRA.comm]
    refine machineRelProp_op_groundPhys hrel2 hm1.1 (fun a => ?_)
    simpa [hh2, extractGroundHeap] using hd_sym.1 a
  have hg_comb : ✓{0} (groundGhostUR h1 hv1 • g2) := by
    rw [Iris.CMRA.comm]
    refine ghostUR_validN_op_groundGhost hvg2 hv1
      (fun γ => by simpa [hh2, extractGroundHeap] using hd_sym.2.1 γ)
      (fun γ k => by simpa [hh2, extractGroundHeap] using hd_sym.2.2.1 γ k)
      (fun γ mp k bs h => hd_sym.2.2.2 γ mp k bs (by simpa [hh2, extractGroundHeap] using h))
  have hregs_comb : (groundPhysFrag h1.phys • f2).regs = none := by
    change Iris.CMRA.op (none : Option (Iris.Excl (DiscreteVal MachineRegs))) f2.regs = none
    rw [hregs2]; rfl
  have hextract_eq :
      extractGroundHeap s.mem (groundPhysFrag h1.phys • f2) (groundGhostUR h1 hv1 • g2) =
        h1.union h2 := by
    rw [hh2]
    apply GroundHeap.ext
    · funext a
      dsimp only [GroundHeap.union, extractGroundHeap, physOfDataMem]
      have hdm : (groundPhysFrag h1.phys • f2).dataMem a =
          (h1.phys a).map groundCellToDataCell • f2.dataMem a := rfl
      rw [hdm]
      cases h1a : h1.phys a with
      | none =>
        rw [Option.map_none, opt_none_op_id]
      | some gc =>
        cases hfa : f2.dataMem a with
        | none =>
          rw [Option.map_some, opt_op_none_id]
          have hg := hm1.1 a gc h1a
          cases gc with
          | rw b =>
            change (if (1 : Rat) = 1 then some (GroundCell.rw (s.mem.read8 a)) else _) =
              some (GroundCell.rw b)
            simp [hg.1]
          | ro b =>
            change some (GroundCell.ro (s.mem.read8 a)) = some (GroundCell.ro b)
            rw [hg.1]
          | protNone => rfl
          | lazy => rfl
        | some c2 =>
          have hcomb := hrel_comb.2.2.1 a (groundCellToDataCell gc • c2) (by
            rw [hdm, h1a, hfa]; rfl)
          cases gc with
          | rw b =>
            rcases c2 with (⟨⟨_⟩⟩ | _) | ⟨dq2, _⟩ | _
            · exact False.elim hcomb
            · exact False.elim hcomb
            · exact False.elim (dfrac_not_valid_op_own_one dq2
                (Iris.CMRA.comm (x := Iris.DFrac.own 1) (y := dq2) ▸ hcomb.1))
            · exact False.elim hcomb
          | protNone | lazy =>
            rcases c2 with (⟨⟨_⟩⟩ | _) | ⟨_, _⟩ | _ <;> exact False.elim hcomb
          | ro b =>
            have hg := hm1.1 a (.ro b) h1a
            rcases c2 with (⟨⟨_⟩⟩ | _) | ⟨dq2, _⟩ | _
            · exact False.elim hcomb
            · exact False.elim hcomb
            · cases dq2 <;> exact congrArg (Option.some ∘ GroundCell.ro) hg.1
            · exact False.elim hcomb
    · funext γ
      dsimp only [GroundHeap.union, extractGroundHeap, authOfGhost]
      rw [ghostUR_op_car]
      cases h1a : h1.auth γ with
      | some mp1 =>
        have hne : ¬ (h1.auth γ = none ∧ ∀ k, h1.frag γ k = none) := fun h => by rw [h1a] at h; nomatch h.1
        have h1g := groundGhostUR_authNatMap_car_some (hv := hv1) hne
        rw [h1g]
        cases hgγ : (g2 .authNatMap).car γ with
        | none => rw [opt_op_none_id]; dsimp only; simp [groundNatMapView, h1a, agreeValOpt_toAgree]
        | some v2 =>
          have hv2a_none : v2.auth = none := by
            cases hva : v2.auth with
            | none => rfl
            | some pa2 =>
              rcases pa2 with ⟨dq2, _⟩
              have hv := hg_comb .authNatMap γ
              rw [ghostUR_op_car, h1g, hgγ] at hv
              change ✓{0} (groundNatMapView h1 hv1 γ • v2) at hv
              dsimp only [Iris.CMRA.ValidN, View.ValidN, Iris.CMRA.op, View.Op] at hv
              have hv1a : (groundNatMapView h1 hv1 γ).auth = some (.own 1, Iris.toAgree ⟨mp1⟩) := by
                simp [groundNatMapView, h1a]
              rw [hv1a, hva] at hv
              exact False.elim (dfrac_not_validN_own_one_op dq2 hv.1)
          change (match (groundNatMapView h1 hv1 γ • v2).auth with
            | some (_, ag) => agreeValOpt ag | none => none) = _
          have hop_a : (groundNatMapView h1 hv1 γ • v2).auth =
              (groundNatMapView h1 hv1 γ).auth • v2.auth := rfl
          rw [hop_a, hv2a_none, opt_op_none_id]
          simp [groundNatMapView, h1a, agreeValOpt_toAgree]
      | none =>
        by_cases he : h1.auth γ = none ∧ ∀ k, h1.frag γ k = none
        · rw [groundGhostUR_authNatMap_car_none he, opt_none_op_id]
        · rw [groundGhostUR_authNatMap_car_some he]
          cases hgγ : (g2 .authNatMap).car γ with
          | none => rw [opt_op_none_id]; dsimp only; simp [groundNatMapView, h1a]
          | some v2 =>
            change (match (groundNatMapView h1 hv1 γ • v2).auth with
              | some (_, ag) => agreeValOpt ag | none => none) = _
            have hop_a : (groundNatMapView h1 hv1 γ • v2).auth =
                (groundNatMapView h1 hv1 γ).auth • v2.auth := rfl
            have hv1a : (groundNatMapView h1 hv1 γ).auth = none := by simp [groundNatMapView, h1a]
            rw [hop_a, hv1a, opt_none_op_id]
    · funext γ k
      dsimp only [GroundHeap.union, extractGroundHeap, fragOfGhost]
      rw [ghostUR_op_car]
      cases h1f : h1.frag γ k with
      | some bs1 =>
        have hne : ¬ (h1.auth γ = none ∧ ∀ k, h1.frag γ k = none) := fun h => by
          have := h.2 k; rw [h1f] at this; nomatch this
        have h1g := groundGhostUR_authNatMap_car_some (hv := hv1) hne
        rw [h1g]
        cases hgγ : (g2 .authNatMap).car γ with
        | none => rw [opt_op_none_id]; dsimp only; simp [groundNatMapView, h1f, agreeValOpt_toAgree]
        | some v2 =>
          have hv2f_none : v2.frag.car k = none := by
            cases hvf : v2.frag.car k with
            | none => rfl
            | some pf2 =>
              rcases pf2 with ⟨dq2, _⟩
              have hv := hg_comb .authNatMap γ
              rw [ghostUR_op_car, h1g, hgγ] at hv
              change ✓{0} (groundNatMapView h1 hv1 γ • v2) at hv
              have hv_frag : ✓{0} ((groundNatMapView h1 hv1 γ • v2).frag) := by
                dsimp only [Iris.CMRA.ValidN, View.ValidN] at hv
                cases hva : (groundNatMapView h1 hv1 γ • v2).auth with
                | none => rw [hva] at hv; obtain ⟨a, hr⟩ := hv; exact IsViewRel.rel_validN 0 a _ hr
                | some _ => rw [hva] at hv; obtain ⟨_, a, _, hr⟩ := hv; exact IsViewRel.rel_validN 0 a _ hr
              have hvk := hv_frag k
              change ✓{0} ((groundNatMapView h1 hv1 γ).frag.car k • v2.frag.car k) at hvk
              have hv1f : (groundNatMapView h1 hv1 γ).frag.car k =
                  some (.own 1, Iris.toAgree ⟨bs1⟩) := by simp [groundNatMapView, h1f]
              rw [hv1f, hvf] at hvk
              exact False.elim (dfrac_not_validN_own_one_op dq2 hvk.1)
          change (match (groundNatMapView h1 hv1 γ).frag.car k • v2.frag.car k with
            | some (_, ag) => agreeValOpt ag | none => none) = _
          rw [hv2f_none, opt_op_none_id]; simp [groundNatMapView, h1f, agreeValOpt_toAgree]
      | none =>
        by_cases he : h1.auth γ = none ∧ ∀ k, h1.frag γ k = none
        · rw [groundGhostUR_authNatMap_car_none he, opt_none_op_id]
        · rw [groundGhostUR_authNatMap_car_some he]
          cases hgγ : (g2 .authNatMap).car γ with
          | none => rw [opt_op_none_id]; dsimp only; simp [groundNatMapView, h1f]
          | some v2 =>
            change (match (groundNatMapView h1 hv1 γ).frag.car k • v2.frag.car k with
              | some (_, ag) => agreeValOpt ag | none => none) = _
            have hv1f : (groundNatMapView h1 hv1 γ).frag.car k = none := by simp [groundNatMapView, h1f]
            rw [hv1f, opt_none_op_id]
  refine ⟨groundPhysFrag h1.phys • f2, groundGhostUR h1 hv1 • g2, hg_comb,
    hva, hsig, hregs_comb, hrel_comb, hextract_eq.symm, ?_⟩
  refine ⟨groundWorld h1 hv1, (◯V f2, ((Iris.UCMRA.unit : StopTraceUR), g2)), ?_,
    hp1' (groundWorld_validN_of_matches hva hsig hm1), hp2'⟩
  exact Iris.OFE.Dist.of_eq (Prod.ext rfl (Prod.ext Iris.UCMRA.unit_left_id.symm rfl))

theorem or_intro_left {h : GroundHeap} {P Q : Iris.UPred WorldUR}
    (hp : GroundHoldsExactRaw h P) : GroundHoldsExactRaw h iprop(P ∨ Q) :=
  ⟨hp.1, fun hw => Or.inl (hp.2 hw)⟩

theorem or_intro_right {h : GroundHeap} {P Q : Iris.UPred WorldUR}
    (hq : GroundHoldsExactRaw h Q) : GroundHoldsExactRaw h iprop(P ∨ Q) :=
  ⟨hq.1, fun hw => Or.inr (hq.2 hw)⟩

end GroundHoldsExactRaw

namespace GroundHoldsAtRaw

theorem or_elim {s : State} {h : GroundHeap} {P Q : Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h iprop(P ∨ Q)) :
    GroundHoldsAtRaw s h P ∨ GroundHoldsAtRaw s h Q := by
  obtain ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, hPQ⟩ := hp
  rcases hPQ with hP | hQ
  · exact Or.inl ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, hP⟩
  · exact Or.inr ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, hQ⟩

theorem matches_mem {s : State} {h : GroundHeap} {P : Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h P) : h.Matches s.mem := by
  obtain ⟨f, g, hvg, _, _, _, hrel, rfl, _⟩ := hp
  exact extractGroundHeap_matches hrel hvg

theorem entails {s : State} {h : GroundHeap} {P Q : Iris.UPred WorldUR}
    (hent : P ⊢ Q) (hp : GroundHoldsAtRaw s h P) : GroundHoldsAtRaw s h Q := by
  obtain ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, hP⟩ := hp
  exact ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, hent 0 _ hP⟩

theorem exists_elim {α : Sort _} {s : State} {h : GroundHeap} {Φ : α → Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h iprop(∃ x, Φ x)) :
    ∃ x : α, GroundHoldsAtRaw s h (Φ x) := by
  obtain ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, Q, ⟨x, hQ⟩, hPx⟩ := hp
  subst hQ
  exact ⟨x, f, g, hvg, hva, hsig, hregs, hrel, hh, hPx⟩

theorem pure_elim {s : State} {h : GroundHeap} {φ : Prop}
    (hp : GroundHoldsAtRaw s h iprop(⌜φ⌝)) : φ := by
  obtain ⟨_, _, _, _, _, _, _, _, hφ⟩ := hp
  exact hφ

theorem pure_sep_elim {s : State} {h : GroundHeap} {φ : Prop} {P : Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h iprop(⌜φ⌝ ∗ P)) : φ ∧ GroundHoldsAtRaw s h P := by
  obtain ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, w1, w2, hdist, hφ, hP⟩ := hp
  have hle : w2 ≼{0} (◯V f, ((Iris.UCMRA.unit : StopTraceUR), g)) :=
    ⟨w1, hdist.trans (Iris.OFE.Dist.of_eq Iris.CMRA.comm)⟩
  exact ⟨hφ, f, g, hvg, hva, hsig, hregs, hrel, hh, Iris.UPred.mono P hP hle (Nat.le_refl 0)⟩

/-- Exact peeling of an `ownM (groundWorld h1 hv1)` left conjunct with zero excess junk. -/
theorem peel_ownM {s : State} {h h1 : GroundHeap} {hv1 : h1.GhostValid} {P2 : Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h iprop(UPred.ownM (groundWorld h1 hv1) ∗ P2)) :
    ∃ h2, h1.Disjoint h2 ∧ (h1.union h2).Sub h ∧ GroundHoldsAtRaw s h2 P2 := by
  obtain ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, w1, w2, hdist, ⟨r, hinc⟩, hP2⟩ := hp
  have heq : (◯V f, ((Iris.UCMRA.unit : StopTraceUR), g)) =
      groundWorld h1 hv1 • (r • w2) := by
    have h1eq := Iris.OFE.Discrete.discrete_0 hdist
    have h2eq := Iris.OFE.Discrete.discrete_0 hinc
    dsimp only at h1eq h2eq
    rw [h1eq, h2eq, Iris.CMRA.assoc]
  rcases h_rw2 : r • w2 with ⟨mr, str, gr⟩
  rw [h_rw2] at heq
  have hmr_eq : (◯V f : MachineUR) = (◯V (groundPhysFrag h1.phys) : MachineUR) • mr :=
    congrArg Prod.fst heq
  have hstr_eq : (Iris.UCMRA.unit : StopTraceUR) = Iris.CMRA.op Iris.UCMRA.unit str :=
    congrArg (fun p => p.2.1) heq
  have hgr_eq : g = groundGhostUR h1 hv1 • gr := congrArg (fun p => p.2.2) heq
  have hstr_unit : str = Iris.UCMRA.unit := by
    rw [Iris.UCMRA.unit_left_id] at hstr_eq; exact hstr_eq.symm
  subst hstr_unit
  rcases mr with ⟨ma, f2⟩
  have hma_none : ma = none := by
    have ha := congrArg View.auth hmr_eq
    change none = Iris.CMRA.op none ma at ha
    rw [opt_none_op_id] at ha; exact ha.symm
  subst hma_none
  have hf_eq : f = groundPhysFrag h1.phys • f2 := congrArg View.frag hmr_eq
  have hrel_op : MachineRelProp s (groundPhysFrag h1.phys • f2) := hf_eq ▸ hrel
  have hrel2 : MachineRelProp s f2 :=
    machineRelProp_mono hrel_op ⟨groundPhysFrag h1.phys, Iris.CMRA.comm⟩
  have hregs2 : f2.regs = none := by
    have hr := congrArg MachineFragFor.regs hf_eq
    rw [hregs] at hr
    change none = Iris.CMRA.op none f2.regs at hr
    rw [opt_none_op_id] at hr; exact hr.symm
  have hg_op : ✓{0} (groundGhostUR h1 hv1 • gr) := hgr_eq ▸ hvg
  have hgr_v : ✓{0} gr := cmra_validN_op_right hg_op
  have hP2' : P2 0 ⟨(◯V f2, ((Iris.UCMRA.unit : StopTraceUR), gr)),
      worldUR_validN_of_rel_ghost hva hsig hrel2 hgr_v⟩ :=
    Iris.UPred.mono P2 hP2 ⟨r, Iris.OFE.Dist.of_eq (h_rw2.symm.trans Iris.CMRA.comm)⟩ (Nat.le_refl 0)
  have hd : h1.Disjoint (extractGroundHeap s.mem f2 gr) :=
    GroundHeap.disjoint_symm
      (extractGroundHeap_disjoint_groundWorld
        (Iris.CMRA.comm (x := groundPhysFrag h1.phys) (y := f2) ▸ hrel_op)
        (Iris.CMRA.comm (x := groundGhostUR h1 hv1) (y := gr) ▸ hg_op))
  have hsub : (h1.union (extractGroundHeap s.mem f2 gr)).Sub h := by
    rw [hh, hf_eq, hgr_eq]
    exact extractGroundHeap_sub_op_groundWorld hrel_op hg_op
  exact ⟨extractGroundHeap s.mem f2 gr, hd, hsub,
    f2, gr, hgr_v, hva, hsig, hregs2, hrel2, rfl, hP2'⟩

/-- Peel a `ptsToUninit` / `fragPtsToUninit` left conjunct cleanly with zero excess junk. -/
theorem peel_fragPtsToUninit {s : State} {h : GroundHeap} {addr : BitVec 64} {len : Nat}
    {P2 : Iris.UPred WorldUR} (hlen : len ≤ 2 ^ 64)
    (hp : GroundHoldsAtRaw s h iprop(ownFrag (fragPtsToUninit addr len) ∗ P2)) :
    let h1 : GroundHeap :=
      { phys := fun a => if (a - addr).toNat < len then some (.rw (s.mem.read8 a)) else none }
    ∃ h2, h1.Disjoint h2 ∧ (h1.union h2).Sub h ∧ GroundHoldsAtRaw s h2 P2 := by
  intro h1
  obtain ⟨f, g, hvg, hva, hsig, hregs, hrel, hh, w1, w2, hdist, ⟨r, hinc⟩, hP2⟩ := hp
  have heq : (◯V f, ((Iris.UCMRA.unit : StopTraceUR), g)) =
      machineFragWorld (fragPtsToUninit addr len) • (r • w2) := by
    have h1eq := Iris.OFE.Discrete.discrete_0 hdist
    have h2eq := Iris.OFE.Discrete.discrete_0 hinc
    dsimp only at h1eq h2eq
    rw [h1eq, h2eq, Iris.CMRA.assoc]
  rcases h_rw2 : r • w2 with ⟨mr, str, gr⟩
  rw [h_rw2] at heq
  have hmr_eq : (◯V f : MachineUR) = (◯V (fragPtsToUninit addr len) : MachineUR) • mr :=
    congrArg Prod.fst heq
  have hstr_eq : (Iris.UCMRA.unit : StopTraceUR) = Iris.CMRA.op Iris.UCMRA.unit str :=
    congrArg (fun p => p.2.1) heq
  have hgr_eq : g = Iris.CMRA.op Iris.UCMRA.unit gr := congrArg (fun p => p.2.2) heq
  have hstr_unit : str = Iris.UCMRA.unit := by
    rw [Iris.UCMRA.unit_left_id] at hstr_eq; exact hstr_eq.symm
  subst hstr_unit
  rw [Iris.UCMRA.unit_left_id] at hgr_eq; subst hgr_eq
  rcases mr with ⟨ma, f2⟩
  have hma_none : ma = none := by
    have ha := congrArg View.auth hmr_eq
    change none = Iris.CMRA.op none ma at ha; rw [opt_none_op_id] at ha; exact ha.symm
  subst hma_none
  have hf_eq : f = fragPtsToUninit addr len • f2 := congrArg View.frag hmr_eq
  have hrel_op : MachineRelProp s (fragPtsToUninit addr len • f2) := hf_eq ▸ hrel
  have hrel2 : MachineRelProp s f2 :=
    machineRelProp_mono hrel_op ⟨fragPtsToUninit addr len, Iris.CMRA.comm⟩
  have hregs2 : f2.regs = none := by
    have hr := congrArg MachineFragFor.regs hf_eq
    rw [hregs] at hr; change none = Iris.CMRA.op none f2.regs at hr
    rw [opt_none_op_id] at hr; exact hr.symm
  have hf2_disj : ∀ a, (a - addr).toNat < len → f2.dataMem a = none := by
    intro a ha
    cases hfa : f2.dataMem a with
    | none => rfl
    | some c2 =>
      have hcomb : (fragPtsToUninit addr len • f2).dataMem a =
          some (Iris.CMRA.op (Iris.Csum.inl (Iris.Excl.excl ⟨DataExclTag.uninit⟩)) c2) := by
        change (fragPtsToUninit addr len).dataMem a • f2.dataMem a = _
        simp only [fragPtsToUninit, hlen, ↓reduceIte, ha, hfa]; rfl
      have hcell := hrel_op.2.2.1 a _ hcomb
      rcases c2 with (⟨⟨_⟩⟩ | _) | ⟨_, _⟩ | _ <;> exact False.elim hcell
  have hP2' : P2 0 ⟨(◯V f2, ((Iris.UCMRA.unit : StopTraceUR), g)),
      worldUR_validN_of_rel_ghost hva hsig hrel2 hvg⟩ :=
    Iris.UPred.mono P2 hP2 ⟨r, Iris.OFE.Dist.of_eq (h_rw2.symm.trans Iris.CMRA.comm)⟩ (Nat.le_refl 0)
  have hd : h1.Disjoint (extractGroundHeap s.mem f2 g) := by
    refine ⟨fun a => ?_, fun _ => .inl rfl, fun _ _ => .inl rfl, fun _ _ _ _ hp => ?_⟩
    · by_cases ha : (a - addr).toNat < len
      · exact .inr (.inl (by simp [extractGroundHeap, physOfDataMem, hf2_disj a ha]))
      · exact .inl (by simp only [h1, ha, ↓reduceIte])
    · rcases hp with ⟨h1a, _⟩ | ⟨_, h1f⟩
      · nomatch h1a
      · nomatch h1f
  have hsub : (h1.union (extractGroundHeap s.mem f2 g)).Sub h := by
    rw [hh, hf_eq]
    refine ⟨fun a c hc => ?_, fun γ mp ha => ha, fun γ k bs hf => hf⟩
    dsimp only [GroundHeap.union, h1, extractGroundHeap, physOfDataMem] at hc ⊢
    by_cases ha : (a - addr).toNat < len
    · simp only [ha, ↓reduceIte] at hc; injection hc with heq; subst heq
      have hcomb : (fragPtsToUninit addr len • f2).dataMem a = some (.inl (.excl ⟨.uninit⟩)) := by
        change (fragPtsToUninit addr len).dataMem a • f2.dataMem a = _
        simp only [fragPtsToUninit, hlen, ↓reduceIte, ha, hf2_disj a ha]; rfl
      rw [hcomb]; exact .inl rfl
    · simp only [ha, ↓reduceIte] at hc
      have hcomb : (fragPtsToUninit addr len • f2).dataMem a = f2.dataMem a := by
        change (fragPtsToUninit addr len).dataMem a • f2.dataMem a = _
        simp only [fragPtsToUninit, hlen, ↓reduceIte, ha]; exact opt_none_op_id _
      rw [hcomb]; exact .inl hc
  exact ⟨extractGroundHeap s.mem f2 g, hd, hsub,
    f2, g, hvg, hva, hsig, hregs2, hrel2, rfl, hP2'⟩

private theorem machineRelProp_of_ownFrag_sep {s : State} {h : GroundHeap} {f1 : MachineFrag}
    {P2 : Iris.UPred WorldUR} (hp : GroundHoldsAtRaw s h iprop(ownFrag f1 ∗ P2)) :
    MachineRelProp s f1 := by
  obtain ⟨f, g, _, _, _, _, hrel, _, w1, w2, hdist, ⟨r1, hinc⟩, _⟩ := hp
  have h1 := Iris.OFE.Discrete.discrete_0 hdist
  have h2 := Iris.OFE.Discrete.discrete_0 hinc
  dsimp only at h1 h2
  have hm : (◯V f : MachineUR) = (◯V f1 : MachineUR) • (r1.1 • w2.1) := by
    have := congrArg Prod.fst (h1.trans (by rw [h2, ← Iris.CMRA.assoc]))
    exact this
  rcases hrw : r1.1 • w2.1 with ⟨ma, f2⟩
  rw [hrw] at hm
  have hma : ma = none := by
    have := congrArg View.auth hm
    cases ma with
    | none => rfl
    | some _ => exact nomatch this
  subst hma
  have hf_eq : f = f1 • f2 := congrArg View.frag hm
  exact machineRelProp_mono (hf_eq ▸ hrel) ⟨f2, rfl⟩

theorem fragPtsTo_len_le {s : State} {h : GroundHeap} {addr : BitVec 64} {dq : Iris.DFrac}
    {bs : List (BitVec 8)} {P2 : Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h iprop(ownFrag (fragPtsTo addr dq bs) ∗ P2)) :
    bs.length ≤ 2 ^ 64 := by
  have hrel := machineRelProp_of_ownFrag_sep hp
  exact Classical.byContradiction fun hgt => by
    have hcell := hrel.2.2.1 0#64 (.inr (.discard, badAgreeByte)) (by
      dsimp only [fragPtsTo]; simp [hgt])
    obtain ⟨_, b, hag, _⟩ := hcell
    exact badAgreeByte_not_validN (hag ▸ Iris.Agree.toAgree_valid (a := DiscreteVal.mk b) 0)

theorem fragPtsToUninit_len_le {s : State} {h : GroundHeap} {addr : BitVec 64} {len : Nat}
    {P2 : Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h iprop(ownFrag (fragPtsToUninit addr len) ∗ P2)) :
    len ≤ 2 ^ 64 := by
  have hrel := machineRelProp_of_ownFrag_sep hp
  exact Classical.byContradiction fun hgt =>
    hrel.2.2.1 0#64 .invalid (by dsimp only [fragPtsToUninit]; simp [hgt])

theorem fragProtNone_len_le {s : State} {h : GroundHeap} {addr : BitVec 64} {len : Nat}
    {P2 : Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h iprop(ownFrag (fragProtNone addr len) ∗ P2)) :
    len ≤ 2 ^ 64 := by
  have hrel := machineRelProp_of_ownFrag_sep hp
  exact Classical.byContradiction fun hgt =>
    hrel.2.2.1 0#64 .invalid (by dsimp only [fragProtNone]; simp [hgt])

theorem fragLazyFree_len_le {s : State} {h : GroundHeap} {addr : BitVec 64} {len : Nat}
    {P2 : Iris.UPred WorldUR}
    (hp : GroundHoldsAtRaw s h iprop(ownFrag (fragLazyFree addr len) ∗ P2)) :
    len ≤ 2 ^ 64 := by
  have hrel := machineRelProp_of_ownFrag_sep hp
  exact Classical.byContradiction fun hgt =>
    hrel.2.2.1 0#64 .invalid (by dsimp only [fragLazyFree]; simp [hgt])

private theorem machineRelProp_of_ownFrag {s : State} {h : GroundHeap} {f1 : MachineFrag}
    (hp : GroundHoldsAtRaw s h (ownFrag f1)) : MachineRelProp s f1 := by
  obtain ⟨f, _, _, _, _, _, hrel, _, r1, hinc⟩ := hp
  have h1 := Iris.OFE.Discrete.discrete_0 hinc
  dsimp only at h1
  have hm : (◯V f : MachineUR) = (◯V f1 : MachineUR) • r1.1 := congrArg Prod.fst h1
  rcases hr : r1.1 with ⟨ma, f2⟩
  rw [hr] at hm
  have hma : ma = none := by
    have := congrArg View.auth hm
    cases ma with | none => rfl | some _ => exact nomatch this
  subst hma
  have hf_eq : f = f1 • f2 := congrArg View.frag hm
  exact machineRelProp_mono (hf_eq ▸ hrel) ⟨f2, rfl⟩

theorem codeAt_sound {s : State} {h : GroundHeap} {addr : BitVec 64} {bs : List (BitVec 8)}
    (hp : GroundHoldsAtRaw s h (ownFrag (fragCodeAt addr bs))) :
    bs.length ≤ 2 ^ 64 ∧
    ∀ i (hi : i < bs.length),
      s.mem.perm (addr + BitVec.ofNat 64 i) = some Perm.rx ∧
      s.mem.isLazyFree (addr + BitVec.ofNat 64 i) = false ∧
      s.mem.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi := by
  have hrel := machineRelProp_of_ownFrag hp
  have hlen : bs.length ≤ 2 ^ 64 := Classical.byContradiction fun hgt => by
    have hcell := hrel.2.2.2.1 0#64 badAgreeByte (by dsimp only [fragCodeAt]; simp [hgt])
    obtain ⟨b, hag, _⟩ := hcell
    exact badAgreeByte_not_validN (hag ▸ Iris.Agree.toAgree_valid (a := DiscreteVal.mk b) 0)
  refine ⟨hlen, fun i hi => ?_⟩
  have hsub : ((addr + BitVec.ofNat 64 i) - addr).toNat = i := by
    rw [BitVec.add_comm addr (BitVec.ofNat 64 i), BitVec.add_sub_cancel, BitVec.toNat_ofNat]
    exact Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hi hlen)
  have hcell := hrel.2.2.2.1 (addr + BitVec.ofNat 64 i) (Iris.toAgree ⟨bs[i]'hi⟩) (by
    dsimp only [fragCodeAt]; simp [hlen, hsub, hi])
  obtain ⟨b, hag, hperm, hnlf, hr8⟩ := hcell
  have hbeq : b = bs[i]'hi := congrArg DiscreteVal.val (Iris.Agree.toAgree_inj hag.symm)
  subst hbeq
  exact ⟨hperm, hnlf, hr8⟩

theorem ptsTo_discarded_sound {s : State} {h : GroundHeap} {addr : BitVec 64} {bs : List (BitVec 8)}
    (hp : GroundHoldsAtRaw s h (ownFrag (fragPtsTo addr .discard bs))) :
    bs.length ≤ 2 ^ 64 ∧
    ∀ i (hi : i < bs.length),
      (s.mem.perm (addr + BitVec.ofNat 64 i)).r = true ∧
      s.mem.isLazyFree (addr + BitVec.ofNat 64 i) = false ∧
      s.mem.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi := by
  have hrel := machineRelProp_of_ownFrag hp
  have hlen : bs.length ≤ 2 ^ 64 := Classical.byContradiction fun hgt => by
    have hcell := hrel.2.2.1 0#64 (.inr (.discard, badAgreeByte)) (by
      dsimp only [fragPtsTo]; simp [hgt])
    obtain ⟨_, b, hag, _⟩ := hcell
    exact badAgreeByte_not_validN (hag ▸ Iris.Agree.toAgree_valid (a := DiscreteVal.mk b) 0)
  refine ⟨hlen, fun i hi => ?_⟩
  have hsub : ((addr + BitVec.ofNat 64 i) - addr).toNat = i := by
    rw [BitVec.add_comm addr (BitVec.ofNat 64 i), BitVec.add_sub_cancel, BitVec.toNat_ofNat]
    exact Nat.mod_eq_of_lt (Nat.lt_of_lt_of_le hi hlen)
  have hcell := hrel.2.2.1 (addr + BitVec.ofNat 64 i) (.inr (.discard, Iris.toAgree ⟨bs[i]'hi⟩)) (by
    dsimp only [fragPtsTo]; simp [hlen, hsub, hi])
  obtain ⟨_, b, hag, hnlf, hr8, hperm⟩ := hcell
  have hbeq : b = bs[i]'hi := congrArg DiscreteVal.val (Iris.Agree.toAgree_inj hag.symm)
  subst hbeq
  exact ⟨hperm, hnlf, hr8⟩

theorem tpidrOwn_sound {s : State} {h : GroundHeap} {dq : Iris.DFrac} {tp : BitVec 64}
    (hp : GroundHoldsAtRaw s h (ownFrag (fragTpidr dq tp))) :
    s.tpidrEl0 = tp := by
  have hrel := machineRelProp_of_ownFrag hp
  exact (congrArg DiscreteVal.val (Iris.Agree.toAgree_inj hrel.2.1.2)).symm

theorem tpidrOwn_full_holdsAt {s : State}
    (hva : UserVaMapped s.mem) (hsig : SigStateInv s) :
    GroundHoldsAtRaw s GroundHeap.empty (ownFrag (fragTpidr (.own 1) s.tpidrEl0)) := by
  have hrel : MachineRelProp s (fragTpidr (.own 1) s.tpidrEl0) := by
    refine ⟨trivial, ⟨Iris.DFrac.valid_own_one, rfl⟩,
      (fun _ _ h => nomatch h), (fun _ _ h => nomatch h),
      (fun _ _ h => nomatch h), trivial, Nat.zero_le _, (fun _ _ h => nomatch h), Nat.zero_le _,
      trivial, trivial, trivial, trivial, ?_, trivial, trivial, (fun _ h => nomatch h),
      trivial, trivial, trivial, trivial⟩
    exact ⟨.gib64, fun g' _ => by cases g' <;> exact VaPool.empty_unit, Or.inl VaPool.empty_unit⟩
  refine ⟨fragTpidr (.own 1) s.tpidrEl0, Iris.UCMRA.unit, Iris.UCMRA.unit_valid.validN,
    hva, hsig, rfl, hrel, ?_, ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq ucmra_unit_right_id.symm⟩⟩
  exact GroundHeap.ext (funext fun _ => rfl) (funext fun _ => rfl) (funext fun _ => funext fun _ => rfl)

/-- Eliminate `bupd` from any valid initial fragment `f0` into a `GroundHoldsAtRaw` witness. -/
theorem of_frag_bupd {s0 : State} {f0 : MachineFrag} {rb : MachineRegs}
    {P : Iris.UPred WorldUR} (hns : NoStopUPred P)
    (hva : UserVaMapped s0.mem) (hsig : SigStateInv s0) (hrel0 : MachineRelProp s0 f0)
    (hupd : ownFrag f0 ⊢ |==> iprop(ownFrag (fragRegs rb) ∗ P)) :
    rb = MachineRegs.ofState s0 ∧ ∃ h, h.Matches s0.mem ∧ GroundHoldsAtRaw s0 h P := by
  let x0 : WorldUR := (◯V f0, ((Iris.UCMRA.unit : StopTraceUR), Iris.UCMRA.unit))
  let xf : WorldUR := (authState s0, ((Iris.UCMRA.unit : StopTraceUR), Iris.UCMRA.unit))
  have hv0 : ✓{0} x0 := worldUR_validN_of_rel_ghost hva hsig hrel0 Iris.UCMRA.unit_valid.validN
  have hvf : ✓{0} (x0 • xf) := by
    refine ⟨?_, ⟨Iris.UCMRA.unit_valid.validN, Iris.UCMRA.unit_valid.validN⟩⟩
    rw [Iris.CMRA.comm]
    exact (View.auth_one_op_frag_validN_iff (R := MachineViewRel) (n := 0)).mpr ⟨hva, hsig, hrel0⟩
  have hown0 : ownFrag f0 0 ⟨x0, hv0⟩ :=
    ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq ucmra_unit_right_id.symm⟩
  have hbupd := hupd 0 ⟨x0, hv0⟩ hown0
  rcases hbupd 0 xf (Nat.le_refl 0) hvf with ⟨y, hvy, w1, w2, hdist, ⟨r, hinc⟩, hP⟩
  have heq : y = machineFragWorld (fragRegs rb) • (r • w2) := by
    have h1 := Iris.OFE.Discrete.discrete_0 hdist
    have h2 := Iris.OFE.Discrete.discrete_0 hinc
    dsimp only at h1 h2
    rw [h1, h2, Iris.CMRA.assoc]
  rcases h_rw2 : r • w2 with ⟨mr, str, gr⟩
  have hvy_op : ✓{0} ((machineFragWorld (fragRegs rb) • (mr, (str, gr))) • xf) := by
    rw [← h_rw2, ← heq]; exact hvy
  have hmr_v : ✓{0} (((◯V (fragRegs rb) : MachineUR) • mr) • authState s0) := hvy_op.1
  rcases mr with ⟨ma, f2⟩
  have hma_none : ma = none := by
    cases ma with
    | none => rfl
    | some pa =>
      rcases pa with ⟨dq, ag⟩
      have hcomm : ✓{0} (Iris.CMRA.op
          (Iris.CMRA.op (◯V (fragRegs rb) : MachineUR) (View.mk (some (dq, ag)) f2 : MachineUR))
          (authState s0)) := hmr_v
      dsimp only [Iris.CMRA.ValidN, View.ValidN, Iris.CMRA.op, View.Op, authState, Iris.optionOp] at hcomm
      exact False.elim (dfrac_not_validN_op_own_one dq hcomm.1)
  subst hma_none
  have hauth_rel : UserVaMapped s0.mem ∧ SigStateInv s0 ∧
      MachineRelProp s0 (fragRegs rb • f2) := by
    have hcomm : ✓{0} (Iris.CMRA.op (authState s0) (◯V (fragRegs rb • f2))) :=
      Iris.CMRA.comm (x := (◯V (fragRegs rb • f2) : MachineUR)) (y := authState s0) ▸ hmr_v
    exact (View.auth_one_op_frag_validN_iff (R := MachineViewRel) (n := 0)).mp hcomm
  have hrel_op : MachineRelProp s0 (fragRegs rb • f2) := hauth_rel.2.2
  have hregs_f2 : f2.regs = none := by
    cases hrf : f2.regs with
    | none => rfl
    | some e =>
      have h1 := hrel_op.1
      change ExclOptRel _ (Iris.CMRA.op (some (Iris.Excl.excl ⟨rb⟩)) f2.regs) at h1
      rw [hrf] at h1; exact False.elim h1
  have hrb_eq : rb = MachineRegs.ofState s0 := by
    have h1 := hrel_op.1
    change ExclOptRel _ (Iris.CMRA.op (some (Iris.Excl.excl ⟨rb⟩)) f2.regs) at h1
    rw [hregs_f2, opt_op_none_id] at h1
    exact h1.symm
  have hrel2 : MachineRelProp s0 f2 :=
    machineRelProp_mono hrel_op ⟨fragRegs rb, Iris.CMRA.comm⟩
  have hgr_v : ✓{0} gr := by
    have hg_tot : ✓{0} (Iris.CMRA.op (Iris.CMRA.op (Iris.UCMRA.unit : GhostUR) gr) Iris.UCMRA.unit) :=
      hvy_op.2.2
    rw [Iris.UCMRA.unit_left_id, ucmra_unit_right_id] at hg_tot
    exact hg_tot
  have hvy_rw2 : ✓{0} ((◯V f2 : MachineUR), (str, gr)) :=
    cmra_validN_op_right (Iris.CMRA.validN_op_left hvy_op)
  have hP_rw2 : P 0 ⟨((◯V f2 : MachineUR), (str, gr)), hvy_rw2⟩ :=
    Iris.UPred.mono P hP ⟨r, Iris.OFE.Dist.of_eq (h_rw2.symm.trans Iris.CMRA.comm)⟩ (Nat.le_refl 0)
  have hP_clean : P 0 ⟨((◯V f2 : MachineUR), ((Iris.UCMRA.unit : StopTraceUR), gr)),
      worldUR_validN_of_rel_ghost hva hsig hrel2 hgr_v⟩ :=
    hns 0 _ hvy_rw2 hP_rw2
  exact ⟨hrb_eq, extractGroundHeap s0.mem f2 gr, extractGroundHeap_matches hrel2 hgr_v,
    f2, gr, hgr_v, hva, hsig, hregs_f2, hrel2, rfl, hP_clean⟩

end GroundHoldsAtRaw

/-! ## Raw Exact-Fragment Helpers for Ground Construction -/

theorem groundPhysFrag_fragPtsTo_full (addr : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64) :
    groundPhysFrag (fun a =>
      if h : (a - addr).toNat < bs.length then some (.rw (bs[(a - addr).toNat]'h)) else none) =
      fragPtsTo addr (.own 1) bs := by
  refine MachineFrag.ext rfl rfl ?_ (funext fun _ => rfl) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  funext a
  dsimp only [groundPhysFrag, fragPtsTo]
  simp only [hlen, ↓reduceIte]
  split <;> rfl

theorem groundPhysFrag_fragPtsTo_discarded (addr : BitVec 64) (bs : List (BitVec 8))
    (hlen : bs.length ≤ 2 ^ 64) :
    groundPhysFrag (fun a =>
      if h : (a - addr).toNat < bs.length then some (.ro (bs[(a - addr).toNat]'h)) else none) =
      fragPtsTo addr .discard bs := by
  refine MachineFrag.ext rfl rfl ?_ (funext fun _ => rfl) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  funext a
  dsimp only [groundPhysFrag, fragPtsTo]
  simp only [hlen, ↓reduceIte]
  split <;> rfl

theorem groundPhysFrag_fragProtNone (addr : BitVec 64) (len : Nat) (hlen : len ≤ 2 ^ 64) :
    groundPhysFrag (fun a => if (a - addr).toNat < len then some .protNone else none) =
      fragProtNone addr len := by
  refine MachineFrag.ext rfl rfl ?_ (funext fun _ => rfl) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  funext a
  dsimp only [groundPhysFrag, fragProtNone]
  simp only [hlen, ↓reduceIte]
  split <;> rfl

theorem groundPhysFrag_fragLazyFree (addr : BitVec 64) (len : Nat) (hlen : len ≤ 2 ^ 64) :
    groundPhysFrag (fun a => if (a - addr).toNat < len then some .lazy else none) =
      fragLazyFree addr len := by
  refine MachineFrag.ext rfl rfl ?_ (funext fun _ => rfl) (funext fun _ => rfl)
    rfl rfl (funext fun _ => rfl) rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl rfl
  funext a
  dsimp only [groundPhysFrag, fragLazyFree]
  simp only [hlen, ↓reduceIte]
  split <;> rfl

theorem groundGhostUR_singletonFrag (γ k : Nat) (bs : List (BitVec 8)) :
    let h : GroundHeap := { frag := fun γ' k' => if γ' = γ ∧ k' = k then some bs else none }
    have hv : h.GhostValid :=
      ⟨⟨γ + 1, fun γ' hγ' => ⟨rfl, fun k' => by simp [h]; omega⟩⟩,
       fun γ' => ⟨k + 1, fun k' hk' => by simp [h]; omega⟩,
       fun _ _ _ _ ha => nomatch ha⟩
    groundGhostUR h hv =
      ghostSingleton .authNatMap γ
        (View.Frag (Iris.GenMap.singleton k ((.own 1 : Iris.DFrac), Iris.toAgree ⟨bs⟩))) := by
  intro h hv
  funext s
  cases s with
  | exclNat | exclBytes | agreeBytes | dfracNat | dfracBytes =>
    rfl
  | authNatMap =>
    apply Iris.GenMap.ext; funext γ'
    rw [ghostSingleton_authNatMap_car]
    by_cases hγ : γ' = γ
    · subst hγ
      have hne : ¬ (h.auth γ' = none ∧ ∀ k', h.frag γ' k' = none) := fun hc => by
        have := hc.2 k; simp [h] at this
      rw [groundGhostUR_authNatMap_car_some hne, Iris.GenMap.singleton_map_in]
      congr 1
      dsimp only [groundNatMapView, View.Frag]
      change View.mk none _ = View.mk none _
      congr 1
      apply Iris.GenMap.ext; funext k'
      by_cases hk : k' = k
      · subst hk; simp [h, Iris.GenMap.singleton_map_in]
      · simp [h, hk, Iris.GenMap.singleton_map_none hk]
    · have he : h.auth γ' = none ∧ ∀ k', h.frag γ' k' = none :=
        ⟨rfl, fun k' => by simp [h, hγ]⟩
      rw [groundGhostUR_authNatMap_car_none he, Iris.GenMap.singleton_map_none hγ]

theorem groundGhostUR_singletonAuth (γ : Nat) (m : Nat → Option (List (BitVec 8))) :
    let h : GroundHeap := { auth := fun γ' => if γ' = γ then some m else none }
    have hv : h.GhostValid :=
      ⟨⟨γ + 1, fun γ' hγ' => ⟨by simp [h]; omega, fun _ => rfl⟩⟩,
       fun _ => ⟨0, fun _ _ => rfl⟩,
       fun _ _ _ _ _ hf => nomatch hf⟩
    groundGhostUR h hv =
      ghostSingleton .authNatMap γ (View.Auth (.own 1) ⟨m⟩) := by
  intro h hv
  funext s
  cases s with
  | exclNat | exclBytes | agreeBytes | dfracNat | dfracBytes =>
    rfl
  | authNatMap =>
    apply Iris.GenMap.ext; funext γ'
    rw [ghostSingleton_authNatMap_car]
    by_cases hγ : γ' = γ
    · subst hγ
      have hne : ¬ (h.auth γ' = none ∧ ∀ k', h.frag γ' k' = none) := fun hc => by
        have := hc.1; simp [h] at this
      rw [groundGhostUR_authNatMap_car_some hne, Iris.GenMap.singleton_map_in]
      congr 1
      dsimp only [groundNatMapView, View.Auth]
      change View.mk _ _ = View.mk _ _
      congr 1
      · simp [h]
    · have he : h.auth γ' = none ∧ ∀ k', h.frag γ' k' = none :=
        ⟨by simp [h, hγ], fun _ => rfl⟩
      rw [groundGhostUR_authNatMap_car_none he, Iris.GenMap.singleton_map_none hγ]

/-! ## World-Level Helpers for Ground Adequacy (Model-Independent) -/

/-- Step-0 world extraction for a ground continuation: from `ownStopAllowed onStop`,
    `UPred.ownM (groundWorld h_frame _)`, postcondition `(∃ rb', ⌜P_reg pc' rb'⌝ ∗ ownFrag (fragRegs rb') ∗ R_post pc' rb')`,
    `⌜sf.status = .Running ∧ sf.pc = pc' ∧ tr.getLast? = some sf⌝`, and `StateInterpTrace box.val tr sf`,
    proves `sf.status = .Running ∧ box.val tr sf`. -/
theorem ground_continuation_extract_raw
    {h_frame : GroundHeap} {hm_frame_ghost : h_frame.GhostValid}
    {P_reg : BitVec 64 → MachineRegs → Prop}
    {R_post : BitVec 64 → MachineRegs → Iris.UPred WorldUR}
    (hns : ∀ pc' rb', NoStopUPred (R_post pc' rb'))
    {pc' : BitVec 64} {box : DiscreteVal StopPred} {tr : List State} {sf : State} :
    let onStop : State → Prop := fun st =>
      ∃ h_post : GroundHeap,
        P_reg st.pc (MachineRegs.ofState st) ∧
        h_post.Disjoint h_frame ∧
        (h_post.union h_frame).Matches st.mem ∧
        GroundHoldsAtRaw st h_post (R_post st.pc (MachineRegs.ofState st))
    iprop((((ownStopAllowed onStop ∗ UPred.ownM (groundWorld h_frame hm_frame_ghost)) ∗
        (∃ rb', ⌜P_reg pc' rb'⌝ ∗ ownFrag (fragRegs rb') ∗ R_post pc' rb')) ∗
        ⌜sf.status = .Running ∧ sf.pc = pc' ∧ tr.getLast? = some sf⌝) ∗
        (StateInterp sf ∗ StopTraceInterp box.val tr)) ⊢
      (⌜sf.status = .Running ∧ box.val tr sf⌝ : Iris.UPred WorldUR) := by
  intro onStop n ⟨w, hw⟩ hsat
  have hw0_valid : ✓{0} w := Iris.CMRA.validN_of_le (Nat.zero_le n) hw
  have hsat0 :
      iprop((((ownStopAllowed onStop ∗ UPred.ownM (groundWorld h_frame hm_frame_ghost)) ∗
        (∃ rb', ⌜P_reg pc' rb'⌝ ∗ ownFrag (fragRegs rb') ∗ R_post pc' rb')) ∗
        ⌜sf.status = .Running ∧ sf.pc = pc' ∧ tr.getLast? = some sf⌝) ∗
        (StateInterp sf ∗ StopTraceInterp box.val tr)) 0 ⟨w, hw0_valid⟩ :=
    Iris.UPred.mono _ hsat
      ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq ucmra_unit_right_id.symm⟩ (Nat.zero_le n)
  rcases hsat0 with ⟨wA, wSI, hdw, hA, hSI⟩
  rcases hA with ⟨wB, wPure, hdwA, hB, hrun_pc⟩
  rcases hrun_pc with ⟨hsf_run, hsf_pc, _⟩
  rcases hB with ⟨wCF, wPost, hdwB, hCF, Qpost, ⟨rb', hQpost⟩, hPost⟩
  subst hQpost
  rcases hCF with ⟨wStop, wFr, hdwCF, ⟨rStop, hincStop⟩, ⟨rFr, hincFr⟩⟩
  rcases hPost with ⟨wPReg, wRegPost, hdwPost, hPreg, hRegPost⟩
  rcases hRegPost with ⟨wRegs, wRPost, hdwRP, ⟨rRegs, hincRegs⟩, hRPost⟩
  rcases hSI with ⟨wState, wTrace, hdwSI, ⟨rState, hincState⟩, ⟨rTrace, hincTrace⟩⟩
  let rRest : WorldUR :=
    Iris.CMRA.op rState (Iris.CMRA.op rTrace (Iris.CMRA.op rStop
      (Iris.CMRA.op rFr (Iris.CMRA.op rRegs (Iris.CMRA.op wPure wPReg)))))
  have hw_eq : w =
      Iris.CMRA.op (authState sf, (authStopTrace box.val tr, (Iris.UCMRA.unit : GhostUR)))
        (Iris.CMRA.op (Iris.UCMRA.unit, (fragStopAllowed onStop, (Iris.UCMRA.unit : GhostUR)))
          (Iris.CMRA.op (groundWorld h_frame hm_frame_ghost)
            (Iris.CMRA.op (machineFragWorld (fragRegs rb'))
              (Iris.CMRA.op wRPost rRest)))) := by
    have e0 := Iris.OFE.Discrete.discrete_0 hdw
    have e1 := Iris.OFE.Discrete.discrete_0 hdwA
    have e2 := Iris.OFE.Discrete.discrete_0 hdwB
    have e3 := Iris.OFE.Discrete.discrete_0 hdwCF
    have e4 := Iris.OFE.Discrete.discrete_0 hdwPost
    have e5 := Iris.OFE.Discrete.discrete_0 hdwRP
    have e6 := Iris.OFE.Discrete.discrete_0 hdwSI
    have e7 := Iris.OFE.Discrete.discrete_0 hincState
    have e8 := Iris.OFE.Discrete.discrete_0 hincTrace
    have e9 := Iris.OFE.Discrete.discrete_0 hincStop
    have e10 := Iris.OFE.Discrete.discrete_0 hincFr
    have e11 := Iris.OFE.Discrete.discrete_0 hincRegs
    dsimp only at e0 e1 e2 e3 e4 e5 e6 e7 e8 e9 e10 e11
    have hsi_eq : (authState sf, (authStopTrace box.val tr, (Iris.UCMRA.unit : GhostUR))) =
        Iris.CMRA.op
          (authState sf, ((Iris.UCMRA.unit : StopTraceUR), (Iris.UCMRA.unit : GhostUR)))
          ((Iris.UCMRA.unit : MachineUR), (authStopTrace box.val tr, (Iris.UCMRA.unit : GhostUR))) :=
      Prod.ext ucmra_unit_right_id.symm
        (Prod.ext Iris.UCMRA.unit_left_id.symm Iris.UCMRA.unit_left_id.symm)
    rw [e0, e1, e2, e3, e4, e5, e6, e7, e8, e9, e10, e11, hsi_eq]
    dsimp only [rRest, StateInterp, StopTraceInterp, ownStopAllowed, ownStopTrace, ownFrag,
      stopTraceWorld, fragStopAllowed]
    ac_rfl
  have hw0 : ✓{0} w := hw0_valid
  rw [hw_eq] at hw0
  have hstop_v : ✓{0} (Iris.CMRA.op (authStopTrace box.val tr) (fragStopAllowed onStop)) := by
    have hv_st : ✓{0} (Iris.CMRA.op (authStopTrace box.val tr)
        (Iris.CMRA.op (fragStopAllowed onStop)
          (Iris.CMRA.op (groundWorld h_frame hm_frame_ghost).2.1
            (Iris.CMRA.op (machineFragWorld (fragRegs rb')).2.1
              (Iris.CMRA.op wRPost.2.1 rRest.2.1))))) := hw0.2.1
    exact Iris.CMRA.validN_op_left
      (Iris.CMRA.assoc (x := authStopTrace box.val tr) (y := fragStopAllowed onStop) ▸ hv_st)
  have hbox_eq : box.val = fun _ st => onStop st := by
    have hrel_st := (View.auth_one_op_frag_validN_iff (R := StopTraceViewRel) (n := 0)).mp hstop_v
    have hag := hrel_st.1 (Iris.toAgree (DiscreteVal.mk (fun (_ : List State) (st : State) => onStop st))) rfl
    exact congrArg DiscreteVal.val (Iris.toAgree.inj hag.symm)
  rcases wRPost with ⟨mPost, stPost, gPost⟩
  have hm_tot : ✓{0} (Iris.CMRA.op (authState sf)
      (Iris.CMRA.op (◯V (groundPhysFrag h_frame.phys) : MachineUR)
        (Iris.CMRA.op (◯V (fragRegs rb') : MachineUR) mPost))) := by
    have hv_m : ✓{0} (Iris.CMRA.op (authState sf)
        (Iris.CMRA.op (Iris.UCMRA.unit : MachineUR)
          (Iris.CMRA.op (◯V (groundPhysFrag h_frame.phys) : MachineUR)
            (Iris.CMRA.op (◯V (fragRegs rb') : MachineUR)
              (Iris.CMRA.op mPost rRest.1))))) := hw0.1
    rw [Iris.UCMRA.unit_left_id] at hv_m
    have hunit_m :
        Iris.CMRA.op (authState sf)
          (Iris.CMRA.op (◯V (groundPhysFrag h_frame.phys) : MachineUR)
            (Iris.CMRA.op (◯V (fragRegs rb') : MachineUR)
              (Iris.CMRA.op mPost rRest.1))) =
        Iris.CMRA.op
          (Iris.CMRA.op (authState sf)
            (Iris.CMRA.op (◯V (groundPhysFrag h_frame.phys) : MachineUR)
              (Iris.CMRA.op (◯V (fragRegs rb') : MachineUR) mPost)))
          rRest.1 := by ac_rfl
    exact Iris.CMRA.validN_op_left (hunit_m ▸ hv_m)
  rcases mPost with ⟨maPost, fPost⟩
  have hmaPost_none : maPost = none := by
    cases maPost with
    | none => rfl
    | some pa =>
      rcases pa with ⟨dq, _⟩
      dsimp only [Iris.CMRA.ValidN, View.ValidN, Iris.CMRA.op, View.Op, authState, Iris.optionOp] at hm_tot
      exact False.elim (dfrac_not_validN_own_one_op dq hm_tot.1)
  subst hmaPost_none
  have hmach : UserVaMapped sf.mem ∧ SigStateInv sf ∧
      MachineRelProp sf (groundPhysFrag h_frame.phys • (fragRegs rb' • fPost)) :=
    (View.auth_one_op_frag_validN_iff (R := MachineViewRel) (n := 0)).mp hm_tot
  obtain ⟨hsf_va, hsf_sig, hrel_all⟩ := hmach
  have hrel_regs_post : MachineRelProp sf (fragRegs rb' • fPost) :=
    machineRelProp_mono hrel_all ⟨groundPhysFrag h_frame.phys, Iris.CMRA.comm⟩
  have hregs_post : fPost.regs = none := by
    cases hrf : fPost.regs with
    | none => rfl
    | some e =>
      have h1 := hrel_regs_post.1
      change ExclOptRel _ (Iris.CMRA.op (some (Iris.Excl.excl ⟨rb'⟩)) fPost.regs) at h1
      rw [hrf] at h1; exact False.elim h1
  have hrb'_eq : rb' = MachineRegs.ofState sf := by
    have h1 := hrel_regs_post.1
    change ExclOptRel _ (Iris.CMRA.op (some (Iris.Excl.excl ⟨rb'⟩)) fPost.regs) at h1
    rw [hregs_post, opt_op_none_id] at h1; exact h1.symm
  have hrel_post_fr : MachineRelProp sf (fPost • groundPhysFrag h_frame.phys) :=
    machineRelProp_mono hrel_all ⟨fragRegs rb', by ac_rfl⟩
  have hrel_post : MachineRelProp sf fPost :=
    machineRelProp_mono hrel_post_fr ⟨groundPhysFrag h_frame.phys, rfl⟩
  have hg_post_fr : ✓{0} (gPost • groundGhostUR h_frame hm_frame_ghost) := by
    have hv_g : ✓{0} (Iris.CMRA.op (Iris.UCMRA.unit : GhostUR)
        (Iris.CMRA.op (Iris.UCMRA.unit : GhostUR)
          (Iris.CMRA.op (groundGhostUR h_frame hm_frame_ghost)
            (Iris.CMRA.op (Iris.UCMRA.unit : GhostUR)
              (Iris.CMRA.op gPost rRest.2.2))))) := hw0.2.2
    rw [Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id] at hv_g
    have heq_g :
        Iris.CMRA.op (groundGhostUR h_frame hm_frame_ghost) (Iris.CMRA.op gPost rRest.2.2) =
        Iris.CMRA.op (Iris.CMRA.op gPost (groundGhostUR h_frame hm_frame_ghost)) rRest.2.2 := by ac_rfl
    exact Iris.CMRA.validN_op_left (heq_g ▸ hv_g)
  have hg_post : ✓{0} gPost := Iris.CMRA.validN_op_left hg_post_fr
  have hwRPost_v : ✓{0} ((◯V fPost : MachineUR), (stPost, gPost)) := by
    have hperm :
        Iris.CMRA.op (authState sf, (authStopTrace box.val tr, (Iris.UCMRA.unit : GhostUR)))
          (Iris.CMRA.op (Iris.UCMRA.unit, (fragStopAllowed onStop, (Iris.UCMRA.unit : GhostUR)))
            (Iris.CMRA.op (groundWorld h_frame hm_frame_ghost)
              (Iris.CMRA.op (machineFragWorld (fragRegs rb'))
                (Iris.CMRA.op ((◯V fPost : MachineUR), (stPost, gPost)) rRest)))) =
        Iris.CMRA.op ((◯V fPost : MachineUR), (stPost, gPost))
          (Iris.CMRA.op (authState sf, (authStopTrace box.val tr, (Iris.UCMRA.unit : GhostUR)))
            (Iris.CMRA.op (Iris.UCMRA.unit, (fragStopAllowed onStop, (Iris.UCMRA.unit : GhostUR)))
              (Iris.CMRA.op (groundWorld h_frame hm_frame_ghost)
                (Iris.CMRA.op (machineFragWorld (fragRegs rb')) rRest)))) := by ac_rfl
    exact Iris.CMRA.validN_op_left (hperm ▸ hw0)
  have hRPost_clean : R_post pc' rb' 0
      ⟨(◯V fPost, ((Iris.UCMRA.unit : StopTraceUR), gPost)),
       worldUR_validN_of_rel_ghost hsf_va hsf_sig hrel_post hg_post⟩ :=
    hns pc' rb' 0 _ hwRPost_v hRPost
  let h_post : GroundHeap := extractGroundHeap sf.mem fPost gPost
  have hd_post : h_post.Disjoint h_frame :=
    extractGroundHeap_disjoint_groundWorld hrel_post_fr hg_post_fr
  have hm_post : h_post.Matches sf.mem := extractGroundHeap_matches hrel_post hg_post
  have hm_frame_sf : h_frame.Matches sf.mem := by
    have hrel_fr : MachineRelProp sf (groundPhysFrag h_frame.phys) :=
      machineRelProp_mono hrel_post_fr ⟨fPost, Iris.CMRA.comm⟩
    refine ⟨fun a c hc => ?_, hm_frame_ghost⟩
    have hcell := hrel_fr.2.2.1 a (groundCellToDataCell c) (by
      dsimp only [groundPhysFrag]; rw [hc]; rfl)
    cases c with
    | rw b =>
      obtain ⟨_, b', hag, hnlf, hr8, hperm⟩ := hcell
      have : b' = b := congrArg DiscreteVal.val (Iris.Agree.toAgree_inj hag.symm)
      subst this; exact ⟨hr8, hperm, hnlf⟩
    | ro b =>
      obtain ⟨_, b', hag, hnlf, hr8, hperm⟩ := hcell
      have : b' = b := congrArg DiscreteVal.val (Iris.Agree.toAgree_inj hag.symm)
      subst this; exact ⟨hr8, hperm, hnlf⟩
    | protNone => exact hcell
    | lazy => exact hcell
  have hm_union_sf : (h_post.union h_frame).Matches sf.mem :=
    GroundHeap.union_matches hd_post hm_post hm_frame_sf
  refine ⟨hsf_run, ?_⟩
  rw [hbox_eq]
  refine ⟨h_post, ?_, hd_post, hm_union_sf, ?_⟩
  · rw [hsf_pc, ← hrb'_eq]; exact hPreg
  · rw [hsf_pc, ← hrb'_eq]
    exact ⟨fPost, gPost, hg_post, hsf_va, hsf_sig, hregs_post, hrel_post, rfl, hRPost_clean⟩

/-- Construct an initial step-0 valid `WorldUR` witnessing `StateInterpTrace` together with the
    frozen pool, entry registers, `P_pre`, `ownStopAllowed onStop`, and `groundWorld h_frame`. -/
theorem ground_initial_sat_raw {s0 : State}
    {h_pre h_frame : GroundHeap} {frozenDom : BitVec 64 → Bool}
    {P_pre : Iris.UPred WorldUR} {onStop : State → Prop}
    (hva : UserVaMapped s0.mem)
    (hsig : SigStateInv s0)
    (hd : h_pre.Disjoint h_frame)
    (hm : (h_pre.union h_frame).Matches s0.mem)
    (hfrozen : ∀ a, frozenDom a = true →
      (s0.mem.perm a = some Perm.rx ∨ s0.mem.perm a = some Perm.ro) ∧ s0.mem.isLazyFree a = false)
    (hpre : GroundHoldsAtRaw s0 h_pre P_pre) :
    ∃ (x0 : WorldUR) (hv0 : ✓{0} x0),
      iprop((StateInterp s0 ∗ StopTraceInterp (fun _ st => onStop st) [s0]) ∗
        ((ownFrag (frozenPoolFrag s0.mem frozenDom) ∗ ownFrag (fragRegs (MachineRegs.ofState s0)) ∗
          P_pre) ∗ (ownStopAllowed onStop ∗ UPred.ownM (groundWorld h_frame (GroundHeap.matches_union_right hd hm).2))))
        0 ⟨x0, hv0⟩ := by
  have hm_frame : h_frame.Matches s0.mem := GroundHeap.matches_union_right hd hm
  obtain ⟨f_pre, g_pre, hvg_pre, _, _, hregs_pre, hrel_pre, hh_pre, hP_pre⟩ := hpre
  let f_pre_fr : MachineFrag := f_pre • groundPhysFrag h_frame.phys
  have hrel_pre_fr : MachineRelProp s0 f_pre_fr := by
    refine machineRelProp_op_groundPhys hrel_pre hm_frame.1 (fun a => ?_)
    simpa [hh_pre, extractGroundHeap] using hd.1 a
  have hregs_pre_fr : f_pre_fr.regs = none := by
    change f_pre.regs • none = none; rw [hregs_pre]; rfl
  let f_regs_pre_fr : MachineFrag := fragRegs (MachineRegs.ofState s0) • f_pre_fr
  have hrel_regs_pre_fr : MachineRelProp s0 f_regs_pre_fr :=
    machineRelProp_op_regs hregs_pre_fr hrel_pre_fr
  let f0 : MachineFrag := frozenPoolFrag s0.mem frozenDom • f_regs_pre_fr
  have hrel0 : MachineRelProp s0 f0 :=
    machineRelProp_op_frozenPool hrel_regs_pre_fr hfrozen
  let g0 : GhostUR := g_pre • groundGhostUR h_frame hm_frame.2
  have hg0 : ✓{0} g0 :=
    ghostUR_validN_op_groundGhost hvg_pre hm_frame.2
      (fun γ => by simpa [hh_pre, extractGroundHeap] using hd.2.1 γ)
      (fun γ k => by simpa [hh_pre, extractGroundHeap] using hd.2.2.1 γ k)
      (fun γ mp k bs h => hd.2.2.2 γ mp k bs (by simpa [hh_pre, extractGroundHeap] using h))
  let onStopFull : StopPred := fun _ st => onStop st
  let wSI : WorldUR := (authState s0, (authStopTrace onStopFull [s0], (Iris.UCMRA.unit : GhostUR)))
  let wPool : WorldUR := machineFragWorld (frozenPoolFrag s0.mem frozenDom)
  let wRegs : WorldUR := machineFragWorld (fragRegs (MachineRegs.ofState s0))
  let wPre : WorldUR := (◯V f_pre, ((Iris.UCMRA.unit : StopTraceUR), g_pre))
  let wStop : WorldUR := stopTraceWorld (fragStopAllowed onStop)
  let wFr : WorldUR := groundWorld h_frame hm_frame.2
  let x0 : WorldUR :=
    (Iris.CMRA.op (authState s0) (◯V f0),
      (Iris.CMRA.op (authStopTrace onStopFull [s0]) (fragStopAllowed onStop), g0))
  have hv0 : ✓{0} x0 := by
    refine ⟨?_, ⟨?_, hg0⟩⟩
    · exact (View.auth_one_op_frag_validN_iff (R := MachineViewRel) (n := 0)).mpr ⟨hva, hsig, hrel0⟩
    · refine (View.auth_one_op_frag_validN_iff (R := StopTraceViewRel) (n := 0)).mpr ⟨?_, ?_⟩
      · intro ag hag; injection hag with heq; subst heq; exact .rfl
      · intro _ _ h; exact nomatch h
  have hx0_eq : x0 = wSI • ((wPool • (wRegs • wPre)) • (wStop • wFr)) := by
    refine Prod.ext ?_ (Prod.ext ?_ ?_)
    · change Iris.CMRA.op (authState s0) (◯V f0) =
        Iris.CMRA.op (authState s0)
          (Iris.CMRA.op
            (Iris.CMRA.op (◯V (frozenPoolFrag s0.mem frozenDom))
              (Iris.CMRA.op (◯V (fragRegs (MachineRegs.ofState s0))) (◯V f_pre)))
            (Iris.CMRA.op Iris.UCMRA.unit (◯V (groundPhysFrag h_frame.phys))))
      rw [Iris.UCMRA.unit_left_id]
      congr 1
      change (◯V (frozenPoolFrag s0.mem frozenDom • (fragRegs (MachineRegs.ofState s0) •
          (f_pre • groundPhysFrag h_frame.phys))) : MachineUR) =
        ◯V ((frozenPoolFrag s0.mem frozenDom • (fragRegs (MachineRegs.ofState s0) • f_pre)) •
          groundPhysFrag h_frame.phys)
      congr 1
      rw [← Iris.CMRA.assoc, ← Iris.CMRA.assoc]
    · change Iris.CMRA.op (authStopTrace onStopFull [s0]) (fragStopAllowed onStop) =
        Iris.CMRA.op (authStopTrace onStopFull [s0])
          (Iris.CMRA.op
            (Iris.CMRA.op (Iris.UCMRA.unit : StopTraceUR) (Iris.CMRA.op Iris.UCMRA.unit Iris.UCMRA.unit))
            (Iris.CMRA.op (fragStopAllowed onStop) Iris.UCMRA.unit))
      rw [Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id,
          ucmra_unit_right_id]
    · change Iris.CMRA.op g_pre (groundGhostUR h_frame hm_frame.2) =
        Iris.CMRA.op (Iris.UCMRA.unit : GhostUR)
          (Iris.CMRA.op
            (Iris.CMRA.op Iris.UCMRA.unit (Iris.CMRA.op Iris.UCMRA.unit g_pre))
            (Iris.CMRA.op Iris.UCMRA.unit (groundGhostUR h_frame hm_frame.2)))
      rw [Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id, Iris.UCMRA.unit_left_id,
          Iris.UCMRA.unit_left_id]
  have hown_self : ∀ w' : WorldUR, ∀ hw' : ✓{0} w', (UPred.ownM w') 0 ⟨w', hw'⟩ :=
    fun _ _ => ⟨Iris.UCMRA.unit, Iris.OFE.Dist.of_eq ucmra_unit_right_id.symm⟩
  have hsi_sat : iprop(StateInterp s0 ∗ StopTraceInterp onStopFull [s0]) 0 ⟨wSI,
      Iris.CMRA.validN_op_left (hx0_eq ▸ hv0)⟩ := by
    have hsi_eq : iprop(StateInterp s0 ∗ StopTraceInterp onStopFull [s0]) = UPred.ownM wSI := by
      unfold StateInterp StopTraceInterp stopTraceWorld
      rw [← (UPred.ownM_op _ _).to_eq]
      exact congrArg UPred.ownM
        (Prod.ext ucmra_unit_right_id (Prod.ext Iris.UCMRA.unit_left_id Iris.UCMRA.unit_left_id))
    rw [hsi_eq]; exact hown_self wSI _
  refine ⟨x0, hv0, wSI, (wPool • (wRegs • wPre)) • (wStop • wFr), Iris.OFE.Dist.of_eq hx0_eq, hsi_sat, ?_⟩
  refine ⟨wPool • (wRegs • wPre), wStop • wFr, .rfl, ?_, ?_⟩
  · refine ⟨wPool, wRegs • wPre, .rfl, hown_self wPool _, ?_⟩
    exact ⟨wRegs, wPre, .rfl, hown_self wRegs _, hP_pre⟩
  · exact ⟨wStop, wFr, .rfl, hown_self wStop _, hown_self wFr _⟩

end Carbon
