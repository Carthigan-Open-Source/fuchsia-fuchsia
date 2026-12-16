/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.CertCheck
public import ProofLib.BV.BitSliceCert
import ProofLib.BV.Norm

/-!
# Kernel-Verified Proof Reconstruction Lemmas for `bv_smt` (`ProofLib.BV.BvSmtLemmas`)

- **Layer / Role**: Untrusted proof-importer lemma kernel (`ProofLib:Proof`, strictly
  `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`, zero TCB edits).
- **Purpose**: Supplies exact, constant-time kernel lemmas matching the ~20-rule proof calculus
  emitted by `tools/bv-smt`:
  1. CPS refutation clause combinators (`BoolAxiom`, `IntSplit`, `IntTrichotomy`).
  2. Euclidean `Int.ediv` / `Int.emod` axioms (`IntDivModEuclid`).
  3. Exact `bv2nat` / `int2bv` / comparison / bit-op bridge lemmas (`BvRewriteRule`).
  4. `KnownBits` alignment bridge from `Int.emod`.
-/

set_option autoImplicit false

public section

namespace ProofLib.BV.BvSmtLemmas

open ProofLib.BV.CertCheck

/-! ## 0. Exposed Environment Lookup Helpers for Reflective Leaves -/

/-- Look up a key in a `PosMap α` with default `dflt` (exposed for `Kernel.whnf` reduction). -/
@[expose] def posLookup {α : Type} (dflt : α) : Pos → PosMap α → α
  | _, .empty => dflt
  | .one, .node v _ _ => v
  | .b0 p, .node _ l _ => posLookup dflt p l
  | .b1 p, .node _ _ r => posLookup dflt p r

/-- Look up a heterogeneous `(w, Pos)` bitvector variable for `BitSliceCert` leaves. -/
@[expose] def sliceEnvLookup (entries : List ((w : Nat) × Pos × BitVec w))
    (w : Nat) (p : Pos) : BitVec w :=
  match entries with
  | [] => 0#w
  | ⟨w', p', v⟩ :: rest =>
    if h : w' = w then
      if BitSliceCert.Pos.eqb p' p then h ▸ v else sliceEnvLookup rest w p
    else sliceEnvLookup rest w p

/-! ## 1. CPS Clause & Boolean / `ite` Tautology Lemmas -/

theorem cl_unit_pos {P : Prop} (h : P) : (P → False) → False := fun hn => hn h

theorem cl_by_contra {P : Prop} (h : (P → False) → False) : P := Classical.byContradiction h

theorem cl_bool_true : (True → False) → False := fun hn => hn trivial

theorem cl_bool_false : False → False := id

theorem cl_not_elim {P : Prop} : ¬P → P → False := fun hnp hp => hnp hp

theorem cl_not_intro {P : Prop} : ((¬P) → False) → (P → False) → False := fun h1 h2 => h1 h2

theorem cl_and_elim_l {A B : Prop} : (A ∧ B) → (A → False) → False := fun h ha => ha h.1

theorem cl_and_elim_r {A B : Prop} : (A ∧ B) → (B → False) → False := fun h hb => hb h.2

theorem cl_and_intro {A B : Prop} : ((A ∧ B) → False) → A → B → False :=
  fun hnab ha hb => hnab ⟨ha, hb⟩

theorem cl_or_elim {A B : Prop} : (A ∨ B) → (A → False) → (B → False) → False :=
  fun hor ha hb => hor.elim ha hb

theorem cl_or_intro_l {A B : Prop} : ((A ∨ B) → False) → A → False := fun hnor ha => hnor (Or.inl ha)

theorem cl_or_intro_r {A B : Prop} : ((A ∨ B) → False) → B → False := fun hnor hb => hnor (Or.inr hb)

theorem cl_imp_elim {A B : Prop} : (A → B) → A → (B → False) → False := fun hab ha hnb => hnb (hab ha)

theorem cl_imp_intro1 {A B : Prop} : ((A → B) → False) → (A → False) → False :=
  fun hn hna => hn (fun ha => False.elim (hna ha))

theorem cl_imp_intro2 {A B : Prop} : ((A → B) → False) → B → False :=
  fun hn hb => hn (fun _ => hb)

theorem cl_iff_elim_1 {A B : Prop} : (A ↔ B) → A → (B → False) → False :=
  fun h ha hnb => hnb (h.mp ha)

theorem cl_iff_elim_2 {A B : Prop} : (A ↔ B) → (A → False) → B → False :=
  fun h hna hb => hna (h.mpr hb)

theorem cl_iff_intro_1 {A B : Prop} : ((A ↔ B) → False) → (A → False) → (B → False) → False :=
  fun hn hna hnb => hn ⟨fun ha => False.elim (hna ha), fun hb => False.elim (hnb hb)⟩

theorem cl_iff_intro_2 {A B : Prop} : ((A ↔ B) → False) → A → B → False :=
  fun hn ha hb => hn ⟨fun _ => hb, fun _ => ha⟩

theorem cl_eq_prop_1 {A B : Prop} : (A = B) → A → (B → False) → False :=
  fun h ha hnb => hnb (h ▸ ha)

theorem cl_eq_prop_2 {A B : Prop} : (A = B) → (A → False) → B → False :=
  fun h hna hb => hna (h ▸ hb)

theorem cl_eq_prop_3 {A B : Prop} : ((A = B) → False) → (A → False) → (B → False) → False :=
  fun hn hna hnb => hn (propext ⟨fun ha => False.elim (hna ha), fun hb => False.elim (hnb hb)⟩)

theorem cl_eq_prop_4 {A B : Prop} : ((A = B) → False) → A → B → False :=
  fun hn ha hb => hn (propext ⟨fun _ => hb, fun _ => ha⟩)

theorem cl_ite_then {α : Sort _} {c : Prop} [Decidable c] {t e : α} :
    c → ((if c then t else e) = t → False) → False := by
  intro hc hne
  apply hne
  simp only [hc, ↓reduceIte]

theorem cl_ite_else {α : Sort _} {c : Prop} [Decidable c] {t e : α} :
    (c → False) → ((if c then t else e) = e → False) → False := by
  intro hnc hne
  have hnot : ¬c := hnc
  apply hne
  simp only [hnot, ↓reduceIte]

theorem cl_ite_prop_1 {c t e : Prop} [Decidable c] :
    c → (if c then t else e) → (t → False) → False := by
  intro hc hi hnt
  simp only [hc, ↓reduceIte] at hi
  exact hnt hi

theorem cl_ite_prop_2 {c t e : Prop} [Decidable c] :
    c → ((if c then t else e) → False) → t → False := by
  intro hc hni ht
  apply hni
  simp only [hc, ↓reduceIte]
  exact ht

theorem cl_ite_prop_3 {c t e : Prop} [Decidable c] :
    (c → False) → (if c then t else e) → (e → False) → False := by
  intro hnc hi hne
  have hnot : ¬c := hnc
  simp only [hnot, ↓reduceIte] at hi
  exact hne hi

theorem cl_ite_prop_4 {c t e : Prop} [Decidable c] :
    (c → False) → ((if c then t else e) → False) → e → False := by
  intro hnc hni he
  have hnot : ¬c := hnc
  apply hni
  simp only [hnot, ↓reduceIte]
  exact he

theorem cl_eq_refl {α : Sort _} (a : α) : (a = a → False) → False := fun h => h rfl

theorem cl_eq_symm {α : Sort _} {a b : α} : (a = b) → (b = a → False) → False :=
  fun h hn => hn h.symm

theorem cl_xor_1 {A B : Prop} : ((A ∧ ¬B) ∨ (B ∧ ¬A)) → (A → False) → (B → False) → False := by
  intro hx hna hnb
  rcases hx with ⟨ha, _⟩ | ⟨hb, _⟩
  · exact hna ha
  · exact hnb hb

theorem cl_xor_2 {A B : Prop} : ((A ∧ ¬B) ∨ (B ∧ ¬A)) → A → B → False := by
  intro hx ha hb
  rcases hx with ⟨_, hnb⟩ | ⟨_, hna⟩
  · exact hnb hb
  · exact hna ha

theorem cl_xor_3 {A B : Prop} : (((A ∧ ¬B) ∨ (B ∧ ¬A)) → False) → A → (B → False) → False :=
  fun hnx ha hnb => hnx (Or.inl ⟨ha, hnb⟩)

theorem cl_xor_4 {A B : Prop} : (((A ∧ ¬B) ∨ (B ∧ ¬A)) → False) → (A → False) → B → False :=
  fun hnx hna hb => hnx (Or.inr ⟨hb, hna⟩)

/-! ## 1b. Farkas Leaf Adapters -/

theorem farkas_of_le {a b : Int} (h : a ≤ b) : a - b ≤ 0 := by omega
theorem farkas_of_not_le {a b : Int} (h : a ≤ b → False) : b - a ≤ -1 := by
  have hn : ¬(a ≤ b) := h; omega
theorem farkas_of_lt {a b : Int} (h : a < b) : a - b ≤ -1 := by omega
theorem farkas_of_not_lt {a b : Int} (h : a < b → False) : b - a ≤ 0 := by
  have hn : ¬(a < b) := h; omega
theorem farkas_of_eq_le {a b : Int} (h : a = b) : a - b ≤ 0 := by omega
theorem farkas_of_eq_ge {a b : Int} (h : a = b) : b - a ≤ 0 := by omega
theorem farkas_cast_le {x y c : Int} (heq : x = y) (h : x ≤ c) : y ≤ c := heq ▸ h

/-! ## 1c. `KnownBits` Helpers -/

theorem kb_matches_unknown {w : Nat} (x : BitVec w) :
    KnownBits.Matches w { z := 0, o := 0 } x := by
  intro i _
  simp

theorem knownBits_of_int_emod_zero_symm {w k : Nat} {x : BitVec w}
    (h : (0 : Int) = (x.toNat : Int).emod ((2 ^ k : Nat) : Int)) :
    KnownBits.Matches w { z := widthMask k, o := 0 } x := by
  have hnat : x.toNat % 2 ^ k = 0 := by
    have hcast : ((x.toNat % 2 ^ k : Nat) : Int) = (x.toNat : Int).emod ((2 ^ k : Nat) : Int) := rfl
    omega
  exact knownBits_of_mod_pow2_eq_zero hnat

theorem kb_disjoint_or_eq_add_rewritten {w : Nat} {a b a' b' : BitVec w}
    (ha : a' = a) (hb : b' = b) (h : a' ||| b' = a' + b') : a ||| b = a + b := by
  subst ha; subst hb; exact h

theorem kb_const_rewritten {w : Nat} {a a' : BitVec w} {v : Nat}
    (ha : a' = a) (h : a' = BitVec.ofNat w v) : a = BitVec.ofNat w v := by
  subst ha; exact h

theorem modlin_rewritten {w : Nat} {a b a' b' : BitVec w}
    (ha : a' = a) (hb : b' = b) (h : a' = b') : a = b := by
  subst ha; subst hb; exact h

theorem bv_neg_eq_smul {w : Nat} (x : BitVec w) : -x = BitVec.ofInt w (-1) * x := by
  have h1 : BitVec.ofInt w (-1) = -(1#w) := by
    rw [BitVec.ofInt_neg, show BitVec.ofInt w 1 = 1#w from BitVec.ofInt_natCast w 1]
  rw [h1, BitVec.neg_mul, BitVec.one_mul]

theorem bv_ofNat_eq_ofInt {w : Nat} (n : Nat) : BitVec.ofNat w n = BitVec.ofInt w (Int.ofNat n) := by
  exact (BitVec.ofInt_natCast w n).symm

theorem bv_ofNat_zero {w : Nat} : BitVec.ofNat w 0 = 0#w := rfl

theorem bv_ofNat_allOnes {w : Nat} : BitVec.ofNat w (2 ^ w - 1) = ~~~(0#w) := by
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_ofNat, BitVec.toNat_not, BitVec.toNat_zero, Nat.sub_zero]
  have hpos : 0 < 2 ^ w := Nat.two_pow_pos w
  exact Nat.mod_eq_of_lt (by omega)

theorem bv_shl_eq_nat {w : Nat} (x : BitVec w) (k : BitVec w) : x <<< k = x <<< k.toNat := rfl

theorem bv_ushiftRight_eq_nat {w : Nat} (x : BitVec w) (k : BitVec w) : x >>> k = x >>> k.toNat := rfl

theorem bv_sshiftRight_eq_nat {w : Nat} (x : BitVec w) (k : BitVec w) :
    x.sshiftRight' k = x.sshiftRight k.toNat := rfl

theorem int_emod_eq_mod (a b : Int) : a.emod b = a % b := rfl
theorem int_ediv_eq_div (a b : Int) : a.ediv b = a / b := rfl
theorem bv_extractLsb'_zero_eq_setWidth {w len : Nat} (x : BitVec w) :
    x.extractLsb' 0 len = x.setWidth len := by
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp [hi]

/-! ## 2. Integer LIA Split, Trichotomy, & Euclidean `ediv`/`emod` Lemmas -/

theorem cl_int_split (x b : Int) : (x ≤ b → False) → (b + 1 ≤ x → False) → False := by
  intro h1 h2
  by_cases h : x ≤ b
  · exact h1 h
  · exact h2 (by omega)

theorem cl_int_trichotomy (a b : Int) :
    (a = b → False) → (a < b → False) → (b < a → False) → False := by
  intro h1 h2 h3
  by_cases hab : a = b
  · exact h1 hab
  · by_cases hlt : a < b
    · exact h2 hlt
    · exact h3 (by omega)

theorem int_ediv_emod_eq (a k : Int) : a = k * a.ediv k + a.emod k :=
  (Int.mul_ediv_add_emod a k).symm

theorem int_emod_nonneg (a k : Int) (hk : k ≠ 0) : (0 : Int) ≤ a.emod k :=
  Int.emod_nonneg a hk

theorem int_emod_le_pred (a k : Int) (hk : (0 : Int) < k) : a.emod k ≤ k - 1 := by
  have hlt : a.emod k < k := Int.emod_lt_of_pos a hk
  omega

/-! ## 3. Word-Level `BitVec` / `bv2nat` / `int2bv` Bridge Lemmas -/

theorem bv_and_add_or {w : Nat} (x y : BitVec w) : (x &&& y) + (x ||| y) = x + y :=
  Carbon.BV.and_add_or x y

theorem bv_or_add_and {w : Nat} (x y : BitVec w) : (x ||| y) + (x &&& y) = x + y := by
  rw [BitVec.add_comm]
  exact Carbon.BV.and_add_or x y

theorem bv2nat_nonneg {w : Nat} (x : BitVec w) : (0 : Int) ≤ (x.toNat : Int) :=
  Int.natCast_nonneg x.toNat

theorem bv2nat_le_max {w : Nat} (x : BitVec w) : (x.toNat : Int) ≤ ((2 ^ w - 1 : Nat) : Int) := by
  have hlt : x.toNat < 2 ^ w := x.isLt
  have hpos : 0 < 2 ^ w := Nat.two_pow_pos w
  omega

theorem bv2nat_const {w : Nat} (c : Nat) :
    ((BitVec.ofNat w c).toNat : Int) = ((c % 2 ^ w : Nat) : Int) := by
  simp [BitVec.toNat_ofNat]

theorem bv2nat_add_nowrap {w : Nat} (a b : BitVec w)
    (h : (a.toNat : Int) + (b.toNat : Int) < ((2 ^ w : Nat) : Int)) :
    ((a + b).toNat : Int) = (a.toNat : Int) + (b.toNat : Int) := by
  have hlt : a.toNat + b.toNat < 2 ^ w := by omega
  have hnat : (a + b).toNat = a.toNat + b.toNat := by
    rw [BitVec.toNat_add, Nat.mod_eq_of_lt hlt]
  omega

theorem bv2nat_add_wrap {w : Nat} (a b : BitVec w)
    (h : ¬((a.toNat : Int) + (b.toNat : Int) < ((2 ^ w : Nat) : Int))) :
    ((a + b).toNat : Int) = (a.toNat : Int) + (b.toNat : Int) - ((2 ^ w : Nat) : Int) := by
  have ha : a.toNat < 2 ^ w := a.isLt
  have hb : b.toNat < 2 ^ w := b.isLt
  have hge : 2 ^ w ≤ a.toNat + b.toNat := by omega
  have hsub : a.toNat + b.toNat - 2 ^ w < 2 ^ w := by omega
  have hnat : (a + b).toNat = a.toNat + b.toNat - 2 ^ w := by
    rw [BitVec.toNat_add, Nat.mod_eq_sub_mod hge, Nat.mod_eq_of_lt hsub]
  omega

theorem bv2nat_sub_noborrow {w : Nat} (a b : BitVec w)
    (h : (b.toNat : Int) ≤ (a.toNat : Int)) :
    ((a - b).toNat : Int) = (a.toNat : Int) - (b.toNat : Int) := by
  have hle : b ≤ a := BitVec.le_def.mpr (by omega)
  have hnat : (a - b).toNat = a.toNat - b.toNat := BitVec.toNat_sub_of_le hle
  omega

theorem bv2nat_sub_borrow {w : Nat} (a b : BitVec w)
    (h : ¬((b.toNat : Int) ≤ (a.toNat : Int))) :
    ((a - b).toNat : Int) = (a.toNat : Int) + ((2 ^ w : Nat) : Int) - (b.toNat : Int) := by
  have ha : a.toNat < 2 ^ w := a.isLt
  have hb : b.toNat < 2 ^ w := b.isLt
  have hlt : a.toNat < b.toNat := by omega
  have hnat : (a - b).toNat = a.toNat + 2 ^ w - b.toNat := by
    rw [BitVec.toNat_sub]
    have h1 : 2 ^ w - b.toNat + a.toNat < 2 ^ w := by omega
    rw [Nat.mod_eq_of_lt h1]
    omega
  omega

theorem bv2nat_neg_zero {w : Nat} (a : BitVec w) (h : (a.toNat : Int) = 0) :
    ((-a).toNat : Int) = 0 := by
  have ha0 : a.toNat = 0 := by omega
  have hnat : (-a).toNat = 0 := by
    rw [BitVec.toNat_neg, ha0]
    simp
  omega

theorem bv2nat_neg_nonzero {w : Nat} (a : BitVec w) (h : (a.toNat : Int) ≠ 0) :
    ((-a).toNat : Int) = ((2 ^ w : Nat) : Int) - (a.toNat : Int) := by
  have ha : a.toNat < 2 ^ w := a.isLt
  have hpos : 0 < a.toNat := by omega
  have hnat : (-a).toNat = 2 ^ w - a.toNat := by
    rw [BitVec.toNat_neg, Nat.mod_eq_of_lt (by omega)]
  omega

theorem bv2nat_zeroExtend {w k : Nat} (x : BitVec w) :
    ((x.zeroExtend (w + k)).toNat : Int) = (x.toNat : Int) := by
  rw [BitVec.zeroExtend_eq_setWidth, BitVec.toNat_setWidth_of_le (Nat.le_add_right w k)]

theorem bv2nat_setWidth_ge {w v : Nat} (x : BitVec w) (hle : w ≤ v) :
    ((x.setWidth v).toNat : Int) = (x.toNat : Int) := by
  rw [BitVec.toNat_setWidth_of_le hle]

theorem bv2nat_extract_lo {w len : Nat} (x : BitVec w) :
    ((x.extractLsb' 0 len).toNat : Int) = (x.toNat : Int).emod ((2 ^ len : Nat) : Int) := by
  rw [BitVec.extractLsb'_toNat, Nat.shiftRight_zero]
  rfl

theorem bv2nat_extract {w lo len : Nat} (x : BitVec w) :
    ((x.extractLsb' lo len).toNat : Int) =
      ((x.toNat : Int).ediv ((2 ^ lo : Nat) : Int)).emod ((2 ^ len : Nat) : Int) := by
  rw [BitVec.extractLsb'_toNat, Nat.shiftRight_eq_div_pow]
  rfl

theorem bv2nat_concat {w1 w2 : Nat} (a : BitVec w1) (b : BitVec w2) :
    ((a ++ b).toNat : Int) = ((2 ^ w2 : Nat) : Int) * (a.toNat : Int) + (b.toNat : Int) := by
  rw [BitVec.toNat_append, Nat.shiftLeft_eq]
  have hdisj : a.toNat * 2 ^ w2 ||| b.toNat = a.toNat * 2 ^ w2 + b.toNat := by
    have h := Nat.shiftLeft_add_eq_or_of_lt (a := a.toNat) (b := b.toNat) (i := w2) b.isLt
    rw [Nat.shiftLeft_eq] at h
    exact h.symm
  rw [hdisj]
  have hcomm : a.toNat * 2 ^ w2 = 2 ^ w2 * a.toNat := Nat.mul_comm _ _
  rw [hcomm]
  rfl

theorem bv2nat_lshr_const {w k : Nat} (x : BitVec w) :
    ((x >>> k).toNat : Int) = (x.toNat : Int).ediv ((2 ^ k : Nat) : Int) := by
  rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
  rfl

theorem bv2nat_lshr_ge {w k : Nat} (x : BitVec w) (hk : w ≤ k) :
    ((x >>> k).toNat : Int) = 0 := by
  rw [BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
  have hx : x.toNat < 2 ^ w := x.isLt
  have hp : 2 ^ w ≤ 2 ^ k := Nat.pow_le_pow_right (by omega) hk
  rw [Nat.div_eq_of_lt (by omega)]
  rfl

theorem bv2nat_shl_const {w k : Nat} (x : BitVec w) :
    ((x <<< k).toNat : Int) =
      ((x.toNat : Int) * ((2 ^ k : Nat) : Int)).emod ((2 ^ w : Nat) : Int) := by
  rw [BitVec.toNat_shiftLeft, Nat.shiftLeft_eq]
  rfl

theorem bv2nat_shl_ge {w k : Nat} (x : BitVec w) (hk : w ≤ k) :
    ((x <<< k).toNat : Int) = 0 := by
  rw [BitVec.toNat_shiftLeft, Nat.shiftLeft_eq]
  have hdvd : 2 ^ w ∣ 2 ^ k := Nat.pow_dvd_pow 2 hk
  rcases hdvd with ⟨q, hq⟩
  rw [hq, ← Nat.mul_assoc, Nat.mul_comm x.toNat (2 ^ w), Nat.mul_assoc, Nat.mul_mod_right]
  rfl

theorem bv2nat_mask_pow2 {w k : Nat} (x : BitVec w) (hk : k ≤ w) :
    ((x &&& BitVec.ofNat w (2 ^ k - 1)).toNat : Int) =
      (x.toNat : Int).emod ((2 ^ k : Nat) : Int) := by
  have hlt : 2 ^ k - 1 < 2 ^ w := by
    have hp : 2 ^ k ≤ 2 ^ w := Nat.pow_le_pow_right (by omega) hk
    have hpos : 0 < 2 ^ k := Nat.two_pow_pos k
    omega
  rw [BitVec.toNat_and, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt, Nat.and_two_pow_sub_one_eq_mod]
  rfl

theorem bv2nat_align_pow2 {w k : Nat} (x : BitVec w) (hk : k ≤ w) :
    ((x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat : Int) =
      ((x.toNat : Int).ediv ((2 ^ k : Nat) : Int)) * ((2 ^ k : Nat) : Int) := by
  have hlt : 2 ^ k - 1 < 2 ^ w := by
    have hp : 2 ^ k ≤ 2 ^ w := Nat.pow_le_pow_right (by omega) hk
    have hpos : 0 < 2 ^ k := Nat.two_pow_pos k
    omega
  have hdisj : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))) &&& (x &&& BitVec.ofNat w (2 ^ k - 1)) = 0#w := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_not, BitVec.getLsbD_zero,
               decide_eq_true hi, Bool.true_and]
    cases x.getLsbD i <;> cases (BitVec.ofNat w (2 ^ k - 1)).getLsbD i <;> rfl
  have hor : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))) ||| (x &&& BitVec.ofNat w (2 ^ k - 1)) = x := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_or, BitVec.getLsbD_and, BitVec.getLsbD_not,
               decide_eq_true hi, Bool.true_and]
    cases x.getLsbD i <;> cases (BitVec.ofNat w (2 ^ k - 1)).getLsbD i <;> rfl
  have hlo : (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat = x.toNat % 2 ^ k := by
    rw [BitVec.toNat_and, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hlt, Nat.and_two_pow_sub_one_eq_mod]
  have hdm : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat &&& (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat = 0 := by
    have := congrArg BitVec.toNat hdisj
    rw [BitVec.toNat_and, BitVec.toNat_zero] at this
    exact this
  have hor_nat : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat ||| (x &&& BitVec.ofNat w (2 ^ k - 1)).toNat = x.toNat := by
    have := congrArg BitVec.toNat hor
    rw [BitVec.toNat_or] at this
    exact this
  have hsum_nat : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat + x.toNat % 2 ^ k = x.toNat := by
    let a := x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))
    let b := x &&& BitVec.ofNat w (2 ^ k - 1)
    have ha_lt : a.toNat < 2 ^ w := a.isLt
    have hb_lt : b.toNat < 2 ^ w := b.isLt
    have hpow : 2 ^ (w + 1) = 2 * 2 ^ w := by rw [Nat.pow_succ, Nat.mul_comm]
    have hsum_lt : a.toNat + b.toNat < 2 ^ (w + 1) := by omega
    have hdisj1 : a.setWidth (w + 1) &&& b.setWidth (w + 1) = 0#(w + 1) := by
      apply BitVec.eq_of_toNat_eq
      rw [BitVec.toNat_and, BitVec.toNat_setWidth_of_le (Nat.le_succ w),
          BitVec.toNat_setWidth_of_le (Nat.le_succ w), hdm, BitVec.toNat_zero]
    have hsum1 := Carbon.BV.toNat_or_eq_add_of_and_eq_zero hdisj1 (by
      rw [BitVec.toNat_setWidth_of_le (Nat.le_succ w), BitVec.toNat_setWidth_of_le (Nat.le_succ w)]
      exact hsum_lt)
    rw [BitVec.toNat_or, BitVec.toNat_setWidth_of_le (Nat.le_succ w),
        BitVec.toNat_setWidth_of_le (Nat.le_succ w), hor_nat, hlo] at hsum1
    exact hsum1.symm
  have hdiv : x.toNat = (x.toNat / 2 ^ k) * 2 ^ k + x.toNat % 2 ^ k := by
    rw [Nat.mul_comm]; exact (Nat.div_add_mod x.toNat (2 ^ k)).symm
  have hnat : (x &&& ~~~(BitVec.ofNat w (2 ^ k - 1))).toNat = (x.toNat / 2 ^ k) * 2 ^ k := by omega
  rw [hnat]
  rfl

theorem bv2nat_not {w : Nat} (x : BitVec w) :
    ((~~~x).toNat : Int) = ((2 ^ w - 1 : Nat) : Int) - (x.toNat : Int) := by
  have hx : x.toNat < 2 ^ w := x.isLt
  have hpos : 0 < 2 ^ w := Nat.two_pow_pos w
  rw [BitVec.toNat_not]
  omega

theorem bv2nat_mul_const {w : Nat} (x : BitVec w) (c : Nat) :
    ((x * BitVec.ofNat w c).toNat : Int) =
      ((x.toNat : Int) * ((c % 2 ^ w : Nat) : Int)).emod ((2 ^ w : Nat) : Int) := by
  rw [BitVec.toNat_mul, BitVec.toNat_ofNat]
  rfl

theorem bv2nat_int2bv {w : Nat} (n : Int) :
    ((BitVec.ofInt w n).toNat : Int) = n.emod ((2 ^ w : Nat) : Int) := by
  rw [BitVec.toNat_ofInt]
  have hnonneg : (0 : Int) ≤ n.emod ((2 ^ w : Nat) : Int) := by
    apply Int.emod_nonneg
    have : 0 < 2 ^ w := Nat.two_pow_pos w
    omega
  exact Int.toNat_of_nonneg hnonneg

theorem bv_eq_iff_toNat_int {w : Nat} (a b : BitVec w) :
    a = b ↔ (a.toNat : Int) = (b.toNat : Int) := by
  constructor
  · intro h; rw [h]
  · intro h; exact BitVec.eq_of_toNat_eq (by omega)

theorem bv_ult_iff_int {w : Nat} (a b : BitVec w) :
    (a < b) ↔ (a.toNat : Int) < (b.toNat : Int) := by
  rw [BitVec.lt_def]
  omega

theorem bv_ule_iff_int {w : Nat} (a b : BitVec w) :
    (a ≤ b) ↔ (a.toNat : Int) ≤ (b.toNat : Int) := by
  rw [BitVec.le_def]
  omega

private theorem two_mul_pow_pred {w : Nat} (hw : 0 < w) : 2 * 2 ^ (w - 1) = 2 ^ w := by
  cases w with
  | zero => omega
  | succ m => simp [Nat.pow_succ, Nat.mul_comm]

theorem bv2nat_signExtend_nonneg {w k : Nat} (x : BitVec w) (_hw : 0 < w)
    (h : (x.toNat : Int) < ((2 ^ (w - 1) : Nat) : Int)) :
    ((x.signExtend (w + k)).toNat : Int) = (x.toNat : Int) := by
  have hmsb : x.msb = false := by
    rw [BitVec.msb_eq_decide]
    have : ¬(2 ^ (w - 1) ≤ x.toNat) := by omega
    simp [this]
  rw [BitVec.signExtend_eq_setWidth_of_msb_false hmsb,
      BitVec.toNat_setWidth_of_le (Nat.le_add_right w k)]

theorem bv2nat_signExtend_neg {w k : Nat} (x : BitVec w) (hw : 0 < w)
    (h : ¬((x.toNat : Int) < ((2 ^ (w - 1) : Nat) : Int))) :
    ((x.signExtend (w + k)).toNat : Int) =
      (x.toNat : Int) + ((2 ^ (w + k) - 2 ^ w : Nat) : Int) := by
  have hge : 2 ^ (w - 1) ≤ x.toNat := by omega
  have hlt : x.toNat < 2 ^ w := x.isLt
  have hp : 2 * 2 ^ (w - 1) = 2 ^ w := two_mul_pow_pred hw
  have htoInt : x.toInt = (x.toNat : Int) - ((2 ^ w : Nat) : Int) := by
    rw [BitVec.toInt_eq_toNat_cond]
    have h2 : ¬(2 * x.toNat < 2 ^ w) := by omega
    simp [h2]
  have hsext : (x.signExtend (w + k)).toInt = x.toInt :=
    BitVec.toInt_signExtend_of_le (Nat.le_add_right w k)
  have hmsb : (x.signExtend (w + k)).msb = true := by
    rw [BitVec.msb_eq_toInt, hsext, htoInt, decide_eq_true (by omega)]
  have hsext_toInt : (x.signExtend (w + k)).toInt =
      ((x.signExtend (w + k)).toNat : Int) - ((2 ^ (w + k) : Nat) : Int) := by
    rw [BitVec.toInt_eq_toNat_cond]
    have h2 : ¬(2 * (x.signExtend (w + k)).toNat < 2 ^ (w + k)) := by
      rw [BitVec.msb_eq_decide] at hmsb
      simp only [decide_eq_true_eq] at hmsb
      have hpwk : 2 * 2 ^ (w + k - 1) = 2 ^ (w + k) := two_mul_pow_pred (by omega)
      omega
    simp [h2]
  have hpow_le : 2 ^ w ≤ 2 ^ (w + k) := Nat.pow_le_pow_right (by omega) (Nat.le_add_right w k)
  omega

theorem bv_or_msb_lt {w : Nat} (x : BitVec w) (hw : 0 < w)
    (h : (x.toNat : Int) < ((2 ^ (w - 1) : Nat) : Int)) :
    ((x ||| BitVec.ofNat w (2 ^ (w - 1))).toNat : Int) =
      (x.toNat : Int) + ((2 ^ (w - 1) : Nat) : Int) := by
  have hp : 2 * 2 ^ (w - 1) = 2 ^ w := two_mul_pow_pred hw
  have hpow_lt : 2 ^ (w - 1) < 2 ^ w := by
    have : 0 < 2 ^ (w - 1) := Nat.two_pow_pos (w - 1)
    omega
  have hbit_x : x.getLsbD (w - 1) = false := by
    rw [← BitVec.msb_eq_getLsbD_last, BitVec.msb_eq_decide]
    have : ¬(2 ^ (w - 1) ≤ x.toNat) := by omega
    simp [this]
  have hand : x &&& BitVec.ofNat w (2 ^ (w - 1)) = 0#w := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, decide_eq_true hi, Bool.true_and,
               Nat.testBit_two_pow]
    by_cases heq : w - 1 = i
    · subst heq; simp [hbit_x]
    · simp [heq]
  have hor := Carbon.BV.or_eq_add_of_and_eq_zero hand
  rw [hor, BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hpow_lt]
  have hsum_lt : x.toNat + 2 ^ (w - 1) < 2 ^ w := by omega
  rw [Nat.mod_eq_of_lt hsum_lt]
  omega

theorem bv_or_msb_ge {w : Nat} (x : BitVec w) (_hw : 0 < w)
    (h : ¬((x.toNat : Int) < ((2 ^ (w - 1) : Nat) : Int))) :
    ((x ||| BitVec.ofNat w (2 ^ (w - 1))).toNat : Int) = (x.toNat : Int) := by
  have hbit_x : x.getLsbD (w - 1) = true := by
    rw [← BitVec.msb_eq_getLsbD_last, BitVec.msb_eq_decide]
    have : 2 ^ (w - 1) ≤ x.toNat := by omega
    simp [this]
  have heq : x ||| BitVec.ofNat w (2 ^ (w - 1)) = x := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_or, BitVec.getLsbD_ofNat, decide_eq_true hi,
               Bool.true_and, Nat.testBit_two_pow]
    by_cases he : w - 1 = i
    · subst he; rw [hbit_x]; rfl
    · simp [he]
  rw [heq]

theorem bv_or_pow2_bit0_zero {w : Nat} (x : BitVec w) (hw : 0 < w)
    (h : (x.toNat : Int).emod 2 = 0) :
    ((x ||| BitVec.ofNat w 1).toNat : Int) = (x.toNat : Int) + 1 := by
  have hmod : x.toNat % 2 = 0 := by
    have : ((x.toNat % 2 : Nat) : Int) = (x.toNat : Int).emod 2 := rfl
    omega
  have hbit : x.getLsbD 0 = false := by
    rw [← BitVec.testBit_toNat, Nat.testBit_zero]
    simp [hmod]
  have hand : x &&& BitVec.ofNat w 1 = 0#w := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, decide_eq_true hi, Bool.true_and]
    cases i with
    | zero => simp [hbit]
    | succ n => simp [Nat.testBit_succ]
  have hor := Carbon.BV.or_eq_add_of_and_eq_zero hand
  have h1lt : 1 < 2 ^ w := by
    have : 2 ^ 1 ≤ 2 ^ w := Nat.pow_le_pow_right (by omega) hw
    omega
  have hxlt : x.toNat < 2 ^ w := x.isLt
  have heven_pow : 2 ∣ 2 ^ w := Nat.dvd_trans (by omega) (Nat.pow_dvd_pow 2 hw)
  have hsum_lt : x.toNat + 1 < 2 ^ w := by omega
  rw [hor, BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt h1lt, Nat.mod_eq_of_lt hsum_lt]
  omega

theorem bv_or_pow2_bit0_one {w : Nat} (x : BitVec w) (_hw : 0 < w)
    (h : ¬((x.toNat : Int).emod 2 = 0)) :
    ((x ||| BitVec.ofNat w 1).toNat : Int) = (x.toNat : Int) := by
  have hmod : x.toNat % 2 = 1 := by
    have : ((x.toNat % 2 : Nat) : Int) = (x.toNat : Int).emod 2 := rfl
    omega
  have hbit : x.getLsbD 0 = true := by
    rw [← BitVec.testBit_toNat, Nat.testBit_zero]
    simp [hmod]
  have heq : x ||| BitVec.ofNat w 1 = x := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_or, BitVec.getLsbD_ofNat, decide_eq_true hi, Bool.true_and]
    cases i with
    | zero => rw [hbit]; rfl
    | succ n => simp [Nat.testBit_succ]
  rw [heq]

theorem bv_or_pow2_zero {w k : Nat} (x : BitVec w) (hk : k < w)
    (h : ((x.toNat : Int).ediv ((2 ^ k : Nat) : Int)).emod 2 = 0) :
    ((x ||| BitVec.ofNat w (2 ^ k)).toNat : Int) = (x.toNat : Int) + ((2 ^ k : Nat) : Int) := by
  have hmod : (x.toNat / 2 ^ k) % 2 = 0 := by
    have : (((x.toNat / 2 ^ k) % 2 : Nat) : Int) =
        ((x.toNat : Int).ediv ((2 ^ k : Nat) : Int)).emod 2 := rfl
    omega
  have hbit : x.getLsbD k = false := by
    rw [← BitVec.testBit_toNat, Nat.testBit_eq_decide_div_mod_eq]
    simp [hmod]
  have hand : x &&& BitVec.ofNat w (2 ^ k) = 0#w := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_and, BitVec.getLsbD_ofNat, decide_eq_true hi, Bool.true_and,
               Nat.testBit_two_pow]
    by_cases he : k = i
    · subst he; simp [hbit]
    · simp [he]
  have hor := Carbon.BV.or_eq_add_of_and_eq_zero hand
  have hpk_lt : 2 ^ k < 2 ^ w := Nat.pow_lt_pow_right (by omega) hk
  have hxlt : x.toNat < 2 ^ w := x.isLt
  have hdiv_le : x.toNat / 2 ^ k + 2 ≤ 2 ^ (w - k) := by
    have hpow_mul : 2 ^ (w - k) * 2 ^ k = 2 ^ w := by
      rw [← Nat.pow_add, Nat.sub_add_cancel (by omega)]
    have hq_lt : x.toNat / 2 ^ k < 2 ^ (w - k) := by
      rw [Nat.div_lt_iff_lt_mul (Nat.two_pow_pos k), hpow_mul]
      exact hxlt
    have heven_pow : 2 ∣ 2 ^ (w - k) := by
      rw [show (2 : Nat) = 2 ^ 1 from rfl]
      exact Nat.pow_dvd_pow 2 (by omega)
    rcases heven_pow with ⟨m, hm⟩
    omega
  have hsum_lt : x.toNat + 2 ^ k < 2 ^ w := by
    have hpow_mul : 2 ^ (w - k) * 2 ^ k = 2 ^ w := by
      rw [← Nat.pow_add, Nat.sub_add_cancel (by omega)]
    have hdm := Nat.div_add_mod x.toNat (2 ^ k)
    have hrm := Nat.mod_lt x.toNat (Nat.two_pow_pos k)
    have hmul_le : (x.toNat / 2 ^ k + 2) * 2 ^ k ≤ 2 ^ (w - k) * 2 ^ k :=
      Nat.mul_le_mul_right (2 ^ k) hdiv_le
    rw [Nat.add_mul, hpow_mul] at hmul_le
    have hdm' : x.toNat = (x.toNat / 2 ^ k) * 2 ^ k + x.toNat % 2 ^ k := by
      rw [Nat.mul_comm]; exact hdm.symm
    omega
  rw [hor, BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hpk_lt, Nat.mod_eq_of_lt hsum_lt]
  omega

theorem bv_or_pow2_one {w k : Nat} (x : BitVec w) (_hk : k < w)
    (h : ¬(((x.toNat : Int).ediv ((2 ^ k : Nat) : Int)).emod 2 = 0)) :
    ((x ||| BitVec.ofNat w (2 ^ k)).toNat : Int) = (x.toNat : Int) := by
  have hmod : (x.toNat / 2 ^ k) % 2 = 1 := by
    have : (((x.toNat / 2 ^ k) % 2 : Nat) : Int) =
        ((x.toNat : Int).ediv ((2 ^ k : Nat) : Int)).emod 2 := rfl
    omega
  have hbit : x.getLsbD k = true := by
    rw [← BitVec.testBit_toNat, Nat.testBit_eq_decide_div_mod_eq]
    simp [hmod]
  have heq : x ||| BitVec.ofNat w (2 ^ k) = x := by
    apply BitVec.eq_of_getLsbD_eq
    intro i hi
    simp only [BitVec.getLsbD_or, BitVec.getLsbD_ofNat, decide_eq_true hi, Bool.true_and,
               Nat.testBit_two_pow]
    by_cases he : k = i
    · subst he; rw [hbit]; rfl
    · simp [he]
  rw [heq]
theorem knownBits_of_int_emod_zero {w k : Nat} {x : BitVec w}
    (h : (x.toNat : Int).emod ((2 ^ k : Nat) : Int) = 0) :
    KnownBits.Matches w { z := widthMask k, o := 0 } x := by
  have hnat : x.toNat % 2 ^ k = 0 := by
    have hcast : ((x.toNat % 2 ^ k : Nat) : Int) = (x.toNat : Int).emod ((2 ^ k : Nat) : Int) := rfl
    omega
  exact knownBits_of_mod_pow2_eq_zero hnat

/-! ## 4. Signed Comparison 4-Case Clauses (`bvslt` / `bvsle`) -/

private theorem toInt_of_lt_half {w : Nat} (x : BitVec w) (hw : 0 < w)
    (h : (x.toNat : Int) < ((2 ^ (w - 1) : Nat) : Int)) : x.toInt = (x.toNat : Int) := by
  rw [BitVec.toInt_eq_toNat_cond]
  have hp : 2 * 2 ^ (w - 1) = 2 ^ w := two_mul_pow_pred hw
  have h2 : 2 * x.toNat < 2 ^ w := by omega
  simp [h2]

private theorem toInt_of_ge_half {w : Nat} (x : BitVec w) (hw : 0 < w)
    (h : ((2 ^ (w - 1) : Nat) : Int) ≤ (x.toNat : Int)) :
    x.toInt = (x.toNat : Int) - ((2 ^ w : Nat) : Int) := by
  rw [BitVec.toInt_eq_toNat_cond]
  have hp : 2 * 2 ^ (w - 1) = 2 ^ w := two_mul_pow_pred hw
  have h2 : ¬(2 * x.toNat < 2 ^ w) := by omega
  simp [h2]

theorem bv_slt_neg_nonneg {w : Nat} (a b : BitVec w) (hw : 0 < w)
    (ha : ((2 ^ (w - 1) : Nat) : Int) ≤ (a.toNat : Int))
    (hb : ¬(((2 ^ (w - 1) : Nat) : Int) ≤ (b.toNat : Int))) :
    BitVec.slt a b = true := by
  rw [BitVec.slt_eq_decide, decide_eq_true_eq, toInt_of_ge_half a hw ha,
      toInt_of_lt_half b hw (by omega)]
  have ha_lt : a.toNat < 2 ^ w := a.isLt
  omega

theorem bv_slt_nonneg_neg {w : Nat} (a b : BitVec w) (hw : 0 < w)
    (ha : ¬(((2 ^ (w - 1) : Nat) : Int) ≤ (a.toNat : Int)))
    (hb : ((2 ^ (w - 1) : Nat) : Int) ≤ (b.toNat : Int)) :
    BitVec.slt a b = false := by
  rw [BitVec.slt_eq_decide, decide_eq_false_iff_not, toInt_of_lt_half a hw (by omega),
      toInt_of_ge_half b hw hb]
  have hb_lt : b.toNat < 2 ^ w := b.isLt
  omega

theorem bv_slt_same_sign_neg {w : Nat} (a b : BitVec w) (hw : 0 < w)
    (ha : ((2 ^ (w - 1) : Nat) : Int) ≤ (a.toNat : Int))
    (hb : ((2 ^ (w - 1) : Nat) : Int) ≤ (b.toNat : Int)) :
    (BitVec.slt a b = true) ↔ (a.toNat : Int) < (b.toNat : Int) := by
  rw [BitVec.slt_eq_decide, decide_eq_true_eq, toInt_of_ge_half a hw ha, toInt_of_ge_half b hw hb]
  omega

theorem bv_slt_same_sign_nonneg {w : Nat} (a b : BitVec w) (hw : 0 < w)
    (ha : ¬(((2 ^ (w - 1) : Nat) : Int) ≤ (a.toNat : Int)))
    (hb : ¬(((2 ^ (w - 1) : Nat) : Int) ≤ (b.toNat : Int))) :
    (BitVec.slt a b = true) ↔ (a.toNat : Int) < (b.toNat : Int) := by
  rw [BitVec.slt_eq_decide, decide_eq_true_eq,
      toInt_of_lt_half a hw (by omega), toInt_of_lt_half b hw (by omega)]

theorem bv_sle_neg_nonneg {w : Nat} (a b : BitVec w) (hw : 0 < w)
    (ha : ((2 ^ (w - 1) : Nat) : Int) ≤ (a.toNat : Int))
    (hb : ¬(((2 ^ (w - 1) : Nat) : Int) ≤ (b.toNat : Int))) :
    BitVec.sle a b = true := by
  rw [BitVec.sle_eq_decide, decide_eq_true_eq, toInt_of_ge_half a hw ha,
      toInt_of_lt_half b hw (by omega)]
  have ha_lt : a.toNat < 2 ^ w := a.isLt
  omega

theorem bv_sle_nonneg_neg {w : Nat} (a b : BitVec w) (hw : 0 < w)
    (ha : ¬(((2 ^ (w - 1) : Nat) : Int) ≤ (a.toNat : Int)))
    (hb : ((2 ^ (w - 1) : Nat) : Int) ≤ (b.toNat : Int)) :
    BitVec.sle a b = false := by
  rw [BitVec.sle_eq_decide, decide_eq_false_iff_not, toInt_of_lt_half a hw (by omega),
      toInt_of_ge_half b hw hb]
  have hb_lt : b.toNat < 2 ^ w := b.isLt
  omega

theorem bv_sle_same_sign_neg {w : Nat} (a b : BitVec w) (hw : 0 < w)
    (ha : ((2 ^ (w - 1) : Nat) : Int) ≤ (a.toNat : Int))
    (hb : ((2 ^ (w - 1) : Nat) : Int) ≤ (b.toNat : Int)) :
    (BitVec.sle a b = true) ↔ (a.toNat : Int) ≤ (b.toNat : Int) := by
  rw [BitVec.sle_eq_decide, decide_eq_true_eq, toInt_of_ge_half a hw ha, toInt_of_ge_half b hw hb]
  omega

theorem bv_sle_same_sign_nonneg {w : Nat} (a b : BitVec w) (hw : 0 < w)
    (ha : ¬(((2 ^ (w - 1) : Nat) : Int) ≤ (a.toNat : Int)))
    (hb : ¬(((2 ^ (w - 1) : Nat) : Int) ≤ (b.toNat : Int))) :
    (BitVec.sle a b = true) ↔ (a.toNat : Int) ≤ (b.toNat : Int) := by
  rw [BitVec.sle_eq_decide, decide_eq_true_eq,
      toInt_of_lt_half a hw (by omega), toInt_of_lt_half b hw (by omega)]

/-! ## 5. Farkas N-ary Multiplication, EUF Congruence, & Encoder Bridge Lemmas -/

theorem farkas_mul_step_right {a b c d v e : Int}
    (hab : a * b = c) (h1 : a * v = d) (h2 : b = e) :
    c * v = d * e := by
  rw [← hab, ← h1, ← h2, Int.mul_right_comm]

theorem ite_congr_smt {α : Sort _} {c1 c2 : Prop} {d1 : Decidable c1} {d2 : Decidable c2}
    {t1 t2 e1 e2 : α} (hc : c1 = c2) (ht : t1 = t2) (he : e1 = e2) :
    @ite α c1 d1 t1 e1 = @ite α c2 d2 t2 e2 := by
  subst hc; subst ht; subst he
  rw [Subsingleton.elim d1 d2]

theorem imp_congr_smt {a1 a2 b1 b2 : Prop} (ha : a1 = a2) (hb : b1 = b2) :
    (a1 → b1) = (a2 → b2) := by
  subst ha; subst hb; rfl

theorem bv_ofNatLT_eq_ofNat {w : Nat} (n : Nat) (h : n < 2 ^ w) :
    BitVec.ofNatLT n h = BitVec.ofNat w n := by
  apply BitVec.eq_of_toNat_eq
  simp [Nat.mod_eq_of_lt h]

theorem bv_cast_self {w : Nat} (h : w = w) (x : BitVec w) :
    BitVec.cast h x = x := rfl

theorem bv_allOnes_eq_ofNat (w : Nat) :
    BitVec.allOnes w = BitVec.ofNat w (2 ^ w - 1) := by
  apply BitVec.eq_of_toNat_eq
  have hpos : 0 < 2 ^ w := Nat.two_pow_pos w
  simp [Nat.mod_eq_of_lt (by omega : 2 ^ w - 1 < 2 ^ w)]

theorem bv_msb_eq_extract {w : Nat} (x : BitVec w) :
    x.msb = (BitVec.extractLsb' (w - 1) 1 x == BitVec.ofNat 1 1) := by
  rw [BitVec.msb_eq_getLsbD_last, BitVec.getLsbD_eq_extractLsb']

theorem bv_getLsbD_eq_decide_extract {w : Nat} (x : BitVec w) (i : Nat) :
    x.getLsbD i = (decide (i < w) && (BitVec.extractLsb' i 1 x == BitVec.ofNat 1 1)) := by
  by_cases h : i < w
  · rw [decide_eq_true h, Bool.true_and, BitVec.getLsbD_eq_extractLsb']
  · rw [decide_eq_false h, Bool.false_and]
    have hge : w ≤ i := Nat.le_of_not_lt h
    have hpow : 2 ^ w ≤ 2 ^ i := Nat.pow_le_pow_right (by omega) hge
    rw [← BitVec.testBit_toNat, Nat.testBit_lt_two_pow (Nat.lt_of_lt_of_le x.isLt hpow)]

theorem bv_getMsbD_eq_extract {w : Nat} (x : BitVec w) (i : Nat) :
    x.getMsbD i = (decide (i < w) && (BitVec.extractLsb' (w - 1 - i) 1 x == BitVec.ofNat 1 1)) := by
  rw [BitVec.getMsbD_eq_getLsbD, BitVec.getLsbD_eq_extractLsb']

theorem bv_extractLsb_eq_extractLsb' {w : Nat} (hi lo : Nat) (x : BitVec w) :
    BitVec.extractLsb hi lo x = BitVec.extractLsb' lo (hi - lo + 1) x := rfl

theorem bvsmt_cond_eq_ite {α : Type _} (c : Bool) (t e : α) :
    cond c t e = if c = true then t else e := by
  cases c <;> rfl

theorem decide_eq_true_self (b : Bool) [Decidable (b = true)] :
    decide (b = true) = b := by
  cases b <;> simp

theorem bool_beq_eq_beq_iff {α : Type _} [BEq α] [LawfulBEq α]
    {β : Type _} [BEq β] [LawfulBEq β] (a b : α) (c d : β) :
    ((a == b) = (c == d)) ↔ (a = b ↔ c = d) := by
  cases h1 : (a == b) <;> cases h2 : (c == d) <;> simp_all

theorem bv_toInt_eq_ite {w : Nat} (x : BitVec w) :
    x.toInt = if x.toNat < 2 ^ (w - 1) then (x.toNat : Int)
              else (x.toNat : Int) - ((2 ^ w : Nat) : Int) := by
  rw [BitVec.toInt_eq_toNat_cond]
  cases w with
  | zero =>
    have hx : x.toNat = 0 := by have := x.isLt; omega
    simp [hx]
  | succ k =>
    have hpow : 2 ^ (k + 1) = 2 * 2 ^ k := by rw [Nat.pow_succ]; omega
    have hiff : (2 * x.toNat < 2 ^ (k + 1)) ↔ (x.toNat < 2 ^ k) := by omega
    simp only [Nat.add_sub_cancel, hiff]

theorem int_ofNat_natAbs (a : Int) :
    (a.natAbs : Int) = if (0 : Int) ≤ a then a else -a := by
  split <;> omega

theorem int_ofNat_toNat (a : Int) :
    (a.toNat : Int) = if (0 : Int) ≤ a then a else 0 := by
  split <;> omega

theorem int_ofNat_ite {c : Prop} [Decidable c] (a b : Nat) :
    Int.ofNat (if c then a else b) = if c then Int.ofNat a else Int.ofNat b := by
  split <;> rfl

theorem int_natCast_ite {c : Prop} [Decidable c] (a b : Nat) :
    ((if c then a else b : Nat) : Int) = if c then (a : Int) else (b : Int) := by
  split <;> rfl

theorem nat_min_eq_ite (a b : Nat) :
    min a b = if a ≤ b then a else b := rfl

theorem int_min_eq_ite (a b : Int) :
    min a b = if a ≤ b then a else b := rfl

theorem nat_sub_eq_int_ite (a b : Nat) :
    ((a - b : Nat) : Int) = if (b : Int) ≤ (a : Int) then (a : Int) - (b : Int) else 0 := by
  split <;> omega

theorem fin_val_lt_int {n : Nat} (f : Fin n) :
    Int.ofNat f.val < Int.ofNat n :=
  Int.ofNat_lt.mpr f.isLt

theorem bool_toNat_eq_ite (b : Bool) :
    (b.toNat : Int) = if b = true then 1 else 0 := by
  cases b <;> rfl

/-! ## 6. `UInt8` / `UInt16` / `UInt32` / `UInt64` Bridge Lemmas -/

private theorem bv_mod_pow2_eq_and_mask {w k : Nat} (hk : k ≤ w) (b : BitVec w) :
    b % BitVec.ofNat w (2 ^ k) = b &&& BitVec.ofNat w (2 ^ k - 1) := by
  apply BitVec.eq_of_toNat_eq
  have hpow_le : 2 ^ k ≤ 2 ^ w := Nat.pow_le_pow_right (by omega) hk
  have hpos : 0 < 2 ^ k := Nat.two_pow_pos k
  have hm_lt : 2 ^ k - 1 < 2 ^ w := by omega
  by_cases hlt : 2 ^ k < 2 ^ w
  · rw [BitVec.toNat_umod, BitVec.toNat_and, BitVec.toNat_ofNat, BitVec.toNat_ofNat,
        Nat.mod_eq_of_lt hlt, Nat.mod_eq_of_lt hm_lt, Nat.and_two_pow_sub_one_eq_mod]
  · have heq : 2 ^ k = 2 ^ w := by omega
    rw [BitVec.toNat_umod, BitVec.toNat_and, BitVec.toNat_ofNat, BitVec.toNat_ofNat,
        heq, Nat.mod_self, Nat.mod_zero, Nat.mod_eq_of_lt (by omega : 2 ^ w - 1 < 2 ^ w),
        Nat.and_two_pow_sub_one_eq_mod, Nat.mod_eq_of_lt b.isLt]

theorem uint8_eq_iff (a b : UInt8) : (a = b) ↔ (a.toBitVec = b.toBitVec) :=
  UInt8.toBitVec_inj.symm

theorem uint16_eq_iff (a b : UInt16) : (a = b) ↔ (a.toBitVec = b.toBitVec) :=
  UInt16.toBitVec_inj.symm

theorem uint32_eq_iff (a b : UInt32) : (a = b) ↔ (a.toBitVec = b.toBitVec) :=
  UInt32.toBitVec_inj.symm

theorem uint64_eq_iff (a b : UInt64) : (a = b) ↔ (a.toBitVec = b.toBitVec) :=
  UInt64.toBitVec_inj.symm

theorem uint8_toNat_eq (a : UInt8) : a.toNat = a.toBitVec.toNat := rfl
theorem uint16_toNat_eq (a : UInt16) : a.toNat = a.toBitVec.toNat := rfl
theorem uint32_toNat_eq (a : UInt32) : a.toNat = a.toBitVec.toNat := rfl
theorem uint64_toNat_eq (a : UInt64) : a.toNat = a.toBitVec.toNat := rfl

theorem uint8_toBitVec_shiftLeft (a b : UInt8) :
    (a <<< b).toBitVec = a.toBitVec <<< (b.toBitVec &&& BitVec.ofNat 8 7) := by
  rw [UInt8.toBitVec_shiftLeft]
  exact congrArg (a.toBitVec <<< ·) (bv_mod_pow2_eq_and_mask (w := 8) (k := 3) (by omega) b.toBitVec)

theorem uint16_toBitVec_shiftLeft (a b : UInt16) :
    (a <<< b).toBitVec = a.toBitVec <<< (b.toBitVec &&& BitVec.ofNat 16 15) := by
  rw [UInt16.toBitVec_shiftLeft]
  exact congrArg (a.toBitVec <<< ·) (bv_mod_pow2_eq_and_mask (w := 16) (k := 4) (by omega) b.toBitVec)

theorem uint32_toBitVec_shiftLeft (a b : UInt32) :
    (a <<< b).toBitVec = a.toBitVec <<< (b.toBitVec &&& BitVec.ofNat 32 31) := by
  rw [UInt32.toBitVec_shiftLeft]
  exact congrArg (a.toBitVec <<< ·) (bv_mod_pow2_eq_and_mask (w := 32) (k := 5) (by omega) b.toBitVec)

theorem uint64_toBitVec_shiftLeft (a b : UInt64) :
    (a <<< b).toBitVec = a.toBitVec <<< (b.toBitVec &&& BitVec.ofNat 64 63) := by
  rw [UInt64.toBitVec_shiftLeft]
  exact congrArg (a.toBitVec <<< ·) (bv_mod_pow2_eq_and_mask (w := 64) (k := 6) (by omega) b.toBitVec)

theorem uint8_toBitVec_shiftRight (a b : UInt8) :
    (a >>> b).toBitVec = a.toBitVec >>> (b.toBitVec &&& BitVec.ofNat 8 7) := by
  rw [UInt8.toBitVec_shiftRight]
  exact congrArg (a.toBitVec >>> ·) (bv_mod_pow2_eq_and_mask (w := 8) (k := 3) (by omega) b.toBitVec)

theorem uint16_toBitVec_shiftRight (a b : UInt16) :
    (a >>> b).toBitVec = a.toBitVec >>> (b.toBitVec &&& BitVec.ofNat 16 15) := by
  rw [UInt16.toBitVec_shiftRight]
  exact congrArg (a.toBitVec >>> ·) (bv_mod_pow2_eq_and_mask (w := 16) (k := 4) (by omega) b.toBitVec)

theorem uint32_toBitVec_shiftRight (a b : UInt32) :
    (a >>> b).toBitVec = a.toBitVec >>> (b.toBitVec &&& BitVec.ofNat 32 31) := by
  rw [UInt32.toBitVec_shiftRight]
  exact congrArg (a.toBitVec >>> ·) (bv_mod_pow2_eq_and_mask (w := 32) (k := 5) (by omega) b.toBitVec)

theorem uint64_toBitVec_shiftRight (a b : UInt64) :
    (a >>> b).toBitVec = a.toBitVec >>> (b.toBitVec &&& BitVec.ofNat 64 63) := by
  rw [UInt64.toBitVec_shiftRight]
  exact congrArg (a.toBitVec >>> ·) (bv_mod_pow2_eq_and_mask (w := 64) (k := 6) (by omega) b.toBitVec)

theorem uint8_toBitVec_ite {c : Prop} [Decidable c] (t e : UInt8) :
    (if c then t else e).toBitVec = if c then t.toBitVec else e.toBitVec := by
  split <;> rfl

theorem uint16_toBitVec_ite {c : Prop} [Decidable c] (t e : UInt16) :
    (if c then t else e).toBitVec = if c then t.toBitVec else e.toBitVec := by
  split <;> rfl

theorem uint32_toBitVec_ite {c : Prop} [Decidable c] (t e : UInt32) :
    (if c then t else e).toBitVec = if c then t.toBitVec else e.toBitVec := by
  split <;> rfl

theorem uint64_toBitVec_ite {c : Prop} [Decidable c] (t e : UInt64) :
    (if c then t else e).toBitVec = if c then t.toBitVec else e.toBitVec := by
  split <;> rfl

theorem uint8_toBitVec_cond (c : Bool) (t e : UInt8) :
    (cond c t e).toBitVec = if c = true then t.toBitVec else e.toBitVec := by
  cases c <;> rfl

theorem uint16_toBitVec_cond (c : Bool) (t e : UInt16) :
    (cond c t e).toBitVec = if c = true then t.toBitVec else e.toBitVec := by
  cases c <;> rfl

theorem uint32_toBitVec_cond (c : Bool) (t e : UInt32) :
    (cond c t e).toBitVec = if c = true then t.toBitVec else e.toBitVec := by
  cases c <;> rfl

theorem uint64_toBitVec_cond (c : Bool) (t e : UInt64) :
    (cond c t e).toBitVec = if c = true then t.toBitVec else e.toBitVec := by
  cases c <;> rfl

theorem uint8_toBitVec_ofNatClamp (n : Nat) :
    (UInt8.ofNatClamp n).toBitVec =
      if (n : Int) < ((2 ^ 8 : Nat) : Int) then BitVec.ofInt 8 (n : Int) else BitVec.ofNat 8 (2 ^ 8 - 1) := by
  by_cases h : n < UInt8.size
  · have hi : (n : Int) < ((2 ^ 8 : Nat) : Int) := by
      change n < 2 ^ 8 at h; omega
    simp only [hi, ↓reduceIte]
    rw [UInt8.toBitVec_ofNatClamp_of_lt h, bv_ofNatLT_eq_ofNat, BitVec.ofInt_natCast]
  · have hge : UInt8.size ≤ n := Nat.le_of_not_lt h
    have hi : ¬((n : Int) < ((2 ^ 8 : Nat) : Int)) := by
      change 2 ^ 8 ≤ n at hge; omega
    simp only [hi, ↓reduceIte]
    rw [UInt8.toBitVec_ofNatClamp_of_le hge, bv_ofNatLT_eq_ofNat]

theorem uint16_toBitVec_ofNatClamp (n : Nat) :
    (UInt16.ofNatClamp n).toBitVec =
      if (n : Int) < ((2 ^ 16 : Nat) : Int) then BitVec.ofInt 16 (n : Int) else BitVec.ofNat 16 (2 ^ 16 - 1) := by
  by_cases h : n < UInt16.size
  · have hi : (n : Int) < ((2 ^ 16 : Nat) : Int) := by
      change n < 2 ^ 16 at h; omega
    simp only [hi, ↓reduceIte]
    rw [UInt16.toBitVec_ofNatClamp_of_lt h, bv_ofNatLT_eq_ofNat, BitVec.ofInt_natCast]
  · have hge : UInt16.size ≤ n := Nat.le_of_not_lt h
    have hi : ¬((n : Int) < ((2 ^ 16 : Nat) : Int)) := by
      change 2 ^ 16 ≤ n at hge; omega
    simp only [hi, ↓reduceIte]
    rw [UInt16.toBitVec_ofNatClamp_of_le hge, bv_ofNatLT_eq_ofNat]

theorem uint32_toBitVec_ofNatClamp (n : Nat) :
    (UInt32.ofNatClamp n).toBitVec =
      if (n : Int) < ((2 ^ 32 : Nat) : Int) then BitVec.ofInt 32 (n : Int) else BitVec.ofNat 32 (2 ^ 32 - 1) := by
  by_cases h : n < UInt32.size
  · have hi : (n : Int) < ((2 ^ 32 : Nat) : Int) := by
      change n < 2 ^ 32 at h; omega
    simp only [hi, ↓reduceIte]
    rw [UInt32.toBitVec_ofNatClamp_of_lt h, bv_ofNatLT_eq_ofNat, BitVec.ofInt_natCast]
  · have hge : UInt32.size ≤ n := Nat.le_of_not_lt h
    have hi : ¬((n : Int) < ((2 ^ 32 : Nat) : Int)) := by
      change 2 ^ 32 ≤ n at hge; omega
    simp only [hi, ↓reduceIte]
    rw [UInt32.toBitVec_ofNatClamp_of_le hge, bv_ofNatLT_eq_ofNat]

theorem uint64_toBitVec_ofNatClamp (n : Nat) :
    (UInt64.ofNatClamp n).toBitVec =
      if (n : Int) < ((2 ^ 64 : Nat) : Int) then BitVec.ofInt 64 (n : Int) else BitVec.ofNat 64 (2 ^ 64 - 1) := by
  by_cases h : n < UInt64.size
  · have hi : (n : Int) < ((2 ^ 64 : Nat) : Int) := by
      change n < 2 ^ 64 at h; omega
    simp only [hi, ↓reduceIte]
    rw [UInt64.toBitVec_ofNatClamp_of_lt h, bv_ofNatLT_eq_ofNat, BitVec.ofInt_natCast]
  · have hge : UInt64.size ≤ n := Nat.le_of_not_lt h
    have hi : ¬((n : Int) < ((2 ^ 64 : Nat) : Int)) := by
      change 2 ^ 64 ≤ n at hge; omega
    simp only [hi, ↓reduceIte]
    rw [UInt64.toBitVec_ofNatClamp_of_le hge, bv_ofNatLT_eq_ofNat]

end ProofLib.BV.BvSmtLemmas
