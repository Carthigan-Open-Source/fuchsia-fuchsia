/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import Lean

/-!
# Verified Conditional, `Bool`↔`Prop`, & Monadic Inversion Lemmas (`ProofLib.Solvers.CondNormLemmas`)

- **Layer / Role**: Untrusted pure logic & monadic lemma foundation (`ProofLib:Proof`, zero extra
  axioms, zero ISA/SepProp imports).
- **Purpose**: Registers `@[cond_norm_simp]` and provides non-unfolding `Bool`↔`Prop` reflection,
  `Option.bind` / `Except.bind` / `Prod` / `Bool.and` inversion, and `cond`/`ite`/`dite` helper
  lemmas used by `cond_norm` and `cond_solve`.
-/

set_option autoImplicit false

/-- Curated non-unfolding `Bool`↔`Prop`, `ite`/`dite`/`cond`, and `Option`/`Except`/`Prod`
    simplification set used by `cond_norm` and `cond_solve`. -/
register_simp_attr cond_norm_simp

public section

namespace Carbon.Solvers

universe u v w

/-! ## 1. `Option` Bind & Structural Lemmas -/

theorem option_bind_some_eq {α β : Type u} (a : α) (f : α → Option β) :
    (some a >>= f) = f a :=
  rfl

theorem option_bind_none_eq {α β : Type u} (f : α → Option β) :
    ((none : Option α) >>= f) = none :=
  rfl

theorem option_bind_eq_some_iff {α β : Type u}
    (m : Option α) (f : α → Option β) (b : β) :
    (m >>= f) = some b ↔ ∃ a, m = some a ∧ f a = some b := by
  cases m with
  | none => simp [Bind.bind, Option.bind]
  | some a => simp [Bind.bind, Option.bind]

theorem option_bind_direct_eq_some_iff {α : Type u} {β : Type v}
    (m : Option α) (f : α → Option β) (b : β) :
    Option.bind m f = some b ↔ ∃ a, m = some a ∧ f a = some b := by
  cases m with
  | none => simp [Option.bind]
  | some a => simp [Option.bind]

theorem option_map_eq_some_iff {α : Type u} {β : Type v}
    (f : α → β) (m : Option α) (b : β) :
    Option.map f m = some b ↔ ∃ a, m = some a ∧ f a = b := by
  cases m with
  | none => simp
  | some a => simp [eq_comm]

theorem option_some_ne_none_eq {α : Type u} (a : α) :
    (some a = none) = False := by
  simp

theorem option_none_ne_some_eq {α : Type u} (a : α) :
    (none = some a) = False := by
  simp

theorem ite_some_none_eq_some_iff {α : Type u} (c : Prop) [Decidable c] (a b : α) :
    ((if c then some a else none) = some b) ↔ c ∧ a = b := by
  by_cases hc : c <;> simp [hc]

theorem ite_none_some_eq_some_iff {α : Type u} (c : Prop) [Decidable c] (a b : α) :
    ((if c then none else some a) = some b) ↔ ¬c ∧ a = b := by
  by_cases hc : c <;> simp [hc]

theorem ite_ok_error_eq_ok_iff {ε : Type u} {α : Type v} (c : Prop) [Decidable c]
    (a b : α) (e : ε) :
    ((if c then Except.ok a else Except.error e) = Except.ok b) ↔ c ∧ a = b := by
  by_cases hc : c <;> simp [hc]

theorem ite_error_ok_eq_ok_iff {ε : Type u} {α : Type v} (c : Prop) [Decidable c]
    (a b : α) (e : ε) :
    ((if c then Except.error e else Except.ok a) = Except.ok b) ↔ ¬c ∧ a = b := by
  by_cases hc : c <;> simp [hc]

theorem cond_split_decidable (p q : Prop) [Decidable p] (h1 : p → q) (h2 : ¬p → q) : q :=
  if h : p then h1 h else h2 h

theorem ite_of_pos {α : Sort u} {c : Prop} [Decidable c] (h : c) (t e : α) :
    (if c then t else e) = t := by
  simp [h]

theorem ite_of_neg {α : Sort u} {c : Prop} [Decidable c] (h : ¬c) (t e : α) :
    (if c then t else e) = e := by
  simp [h]

theorem dite_of_pos {α : Sort u} {c : Prop} [Decidable c] (h : c) (t : c → α) (e : ¬c → α) :
    (if hc : c then t hc else e hc) = t h := by
  simp [h]

theorem dite_of_neg {α : Sort u} {c : Prop} [Decidable c] (h : ¬c) (t : c → α) (e : ¬c → α) :
    (if hc : c then t hc else e hc) = e h := by
  simp [h]

/-! ## 2. `Except` Bind & Structural Lemmas -/

theorem except_bind_ok_eq {ε : Type u} {α β : Type v}
    (a : α) (f : α → Except ε β) :
    ((Except.ok a : Except ε α) >>= f) = f a :=
  rfl

theorem except_bind_error_eq {ε : Type u} {α β : Type v}
    (e : ε) (f : α → Except ε β) :
    ((Except.error e : Except ε α) >>= f) = Except.error e :=
  rfl

theorem except_bind_eq_ok_iff {ε : Type u} {α β : Type v}
    (m : Except ε α) (f : α → Except ε β) (b : β) :
    (m >>= f) = Except.ok b ↔ ∃ a, m = Except.ok a ∧ f a = Except.ok b := by
  cases m with
  | error e => simp [Bind.bind, Except.bind]
  | ok a => simp [Bind.bind, Except.bind]

theorem except_bind_direct_eq_ok_iff {ε : Type u} {α : Type v} {β : Type w}
    (m : Except ε α) (f : α → Except ε β) (b : β) :
    Except.bind m f = Except.ok b ↔ ∃ a, m = Except.ok a ∧ f a = Except.ok b := by
  cases m with
  | error e => simp [Except.bind]
  | ok a => simp [Except.bind]

theorem except_ok_inj_eq {ε : Type u} {α : Type v} (a b : α) :
    ((Except.ok a : Except ε α) = Except.ok b) = (a = b) := by
  simp

theorem except_error_inj_eq {ε : Type u} {α : Type v} (e₁ e₂ : ε) :
    ((Except.error e₁ : Except ε α) = Except.error e₂) = (e₁ = e₂) := by
  simp

theorem except_ok_ne_error_eq {ε : Type u} {α : Type v} (a : α) (e : ε) :
    ((Except.ok a : Except ε α) = Except.error e) = False := by
  simp

theorem except_error_ne_ok_eq {ε : Type u} {α : Type v} (e : ε) (a : α) :
    ((Except.error e : Except ε α) = Except.ok a) = False := by
  simp

theorem except_map_ok_eq {ε : Type u} {α : Type v} {β : Type w} (f : α → β) (a : α) :
    Except.map f (Except.ok a : Except ε α) = Except.ok (f a) :=
  rfl

theorem except_map_error_eq {ε : Type u} {α : Type v} {β : Type w} (f : α → β) (e : ε) :
    Except.map f (Except.error e : Except ε α) = Except.error e :=
  rfl

/-! ## 3. `Bool` & `cond` Helpers -/

theorem bool_true_eq_false_eq : (true = false) = False := by decide
theorem bool_false_eq_true_eq : (false = true) = False := by decide

theorem cond_eq_left_of_true {α : Type u} {b : Bool} (h : b = true) (t e : α) :
    cond b t e = t := by
  subst h; rfl

theorem cond_eq_right_of_false {α : Type u} {b : Bool} (h : b = false) (t e : α) :
    cond b t e = e := by
  subst h; rfl

end Carbon.Solvers
