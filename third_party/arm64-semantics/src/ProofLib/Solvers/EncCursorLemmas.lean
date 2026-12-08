/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Codec.Enc
public meta import Lean

/-!
# Verified Encoder Combinator & Prefix-Cursor Algebra (`ProofLib.Solvers.EncCursorLemmas`)

- **Layer / Role**: Untrusted pure codec & prefix-cursor lemma foundation (`ProofLib:Proof`,
  zero `Arm64.*`/`Iris` imports, zero extra axioms).
- **Purpose**: Registers the extensible `@[enc_cursor_simp]` attribute and proves:
  1. Complete `*_iff` and fused `*_bind_runs_iff` rules for `Specs.Codec.Enc` combinators
     (`pure`, `bind`, `seqRight`, `fail`, `emit`, `check`, `checkCanon`, `limit`, `pick`,
     `pickCanon`, `or`/`<|>`, `capture`, `ofFn`, `encodeBy`).
  2. Polymorphic `List`-based wire-framing & prefix-cursor lemmas (length-matched append
     cancellation, `take`/`drop` prefix/middle extraction, and `Option`/`Except` cursor-monad
     bind inversion and telescoping).
-/

set_option autoImplicit false

/-- Extensible simplification set for `enc_cursor_norm`, `enc_cursor_solve`, and `cursor_solve`.
    Downstream codecs may tag their own relational-encoder `*_iff` rules with `@[enc_cursor_simp]`
    or pass them locally via `enc_cursor_solve [my_rule]`. -/
register_simp_attr enc_cursor_simp

public section

namespace Carbon.Solvers

open Specs.Codec

universe u v w

/-! ## 1. `Specs.Codec.Enc` Combinator `*_iff` Rules -/

theorem enc_pure_runs_iff {α : Type} (ctx : EncCtx) (a x : α) (w : Bytes) :
    (pure a : Enc α).runs ctx x w ↔ x = a ∧ w = [] :=
  Iff.rfl

theorem enc_bind_runs_iff {α β : Type} (ctx : EncCtx)
    (m : Enc α) (f : α → Enc β) (b : β) (w : Bytes) :
    (m >>= f).runs ctx b w ↔
      ∃ a w₁ w₂, m.runs ctx a w₁ ∧ (f a).runs ctx b w₂ ∧ w = w₁ ++ w₂ :=
  Iff.rfl

theorem enc_seqRight_runs_iff {α β : Type} (ctx : EncCtx)
    (m : Enc α) (n : Enc β) (b : β) (w : Bytes) :
    (m *> n).runs ctx b w ↔ (m >>= fun _ => n).runs ctx b w :=
  Iff.rfl

theorem enc_fail_runs_iff {α : Type} (ctx : EncCtx) (a : α) (w : Bytes) :
    (Enc.fail : Enc α).runs ctx a w ↔ False :=
  Iff.rfl

theorem enc_emit_runs_iff (ctx : EncCtx) (bs : Bytes) (u : Unit) (w : Bytes) :
    (Enc.emit bs).runs ctx u w ↔ w = bs :=
  Iff.rfl

theorem enc_check_runs_iff (ctx : EncCtx) (p : Prop) (u : Unit) (w : Bytes) :
    (Enc.check p).runs ctx u w ↔ p ∧ w = [] :=
  Iff.rfl

theorem enc_checkCanon_runs_iff (ctx : EncCtx) (p : Prop) (u : Unit) (w : Bytes) :
    (Enc.checkCanon p).runs ctx u w ↔ (ctx.canon = true → p) ∧ w = [] :=
  Iff.rfl

theorem enc_limit_runs_iff (ctx : EncCtx) (p : Prop) (u : Unit) (w : Bytes) :
    (Enc.limit p).runs ctx u w ↔ (ctx.lim = true → p) ∧ w = [] :=
  Iff.rfl

theorem enc_pick_runs_iff {α : Type} (ctx : EncCtx) (valid : α → Prop) (a : α) (w : Bytes) :
    (Enc.pick valid).runs ctx a w ↔ valid a ∧ w = [] :=
  Iff.rfl

theorem enc_pickCanon_runs_iff {α : Type} (ctx : EncCtx) (c : α) (valid : α → Prop)
    (a : α) (w : Bytes) :
    (Enc.pickCanon c valid).runs ctx a w ↔ valid a ∧ (ctx.canon = true → a = c) ∧ w = [] :=
  Iff.rfl

theorem enc_or_runs_iff {α : Type} (ctx : EncCtx) (a b : Enc α) (x : α) (w : Bytes) :
    (Enc.or a b).runs ctx x w ↔ a.runs ctx x w ∨ b.runs ctx x w :=
  Iff.rfl

theorem enc_orElse_runs_iff {α : Type} (ctx : EncCtx) (a b : Enc α) (x : α) (w : Bytes) :
    (a <|> b).runs ctx x w ↔ a.runs ctx x w ∨ b.runs ctx x w :=
  Iff.rfl

theorem enc_capture_runs_iff {α : Type} (ctx : EncCtx) (m : Enc α) (p : α × Bytes) (w : Bytes) :
    (Enc.capture m).runs ctx p w ↔ m.runs ctx p.1 p.2 ∧ w = [] :=
  Iff.rfl

theorem enc_ofFn_runs_iff {α : Type} (ctx : EncCtx) (f : α → Enc Unit) (a : α) (w : Bytes) :
    (Enc.ofFn f).runs ctx a w ↔ (f a).runs ctx () w :=
  Iff.rfl

theorem enc_encodeBy_runs_iff {α : Type} (ctx : EncCtx) (dec : Bytes → Option α)
    (a : α) (u : Unit) (w : Bytes) :
    (Enc.encodeBy dec a).runs ctx u w ↔ dec w = some a :=
  Iff.rfl

/-! ## 2. Fused `Specs.Codec.Enc` Bind Rules (Eliminate Intermediate `w₁`/`w₂` Witnesses) -/

theorem enc_pure_bind_runs_iff {α β : Type} (ctx : EncCtx)
    (a : α) (f : α → Enc β) (b : β) (w : Bytes) :
    ((pure a : Enc α) >>= f).runs ctx b w ↔ (f a).runs ctx b w := by
  constructor
  · rintro ⟨a', w₁, w₂, ⟨rfl, rfl⟩, hf, rfl⟩
    simpa using hf
  · intro hf
    exact ⟨a, [], w, ⟨rfl, rfl⟩, hf, by simp⟩

theorem enc_fail_bind_runs_iff {α β : Type} (ctx : EncCtx)
    (f : α → Enc β) (b : β) (w : Bytes) :
    ((Enc.fail : Enc α) >>= f).runs ctx b w ↔ False := by
  constructor
  · rintro ⟨_, _, _, hfail, _, _⟩
    exact hfail
  · intro h
    exact h.elim

theorem enc_emit_bind_runs_iff {β : Type} (ctx : EncCtx)
    (bs : Bytes) (f : Unit → Enc β) (b : β) (w : Bytes) :
    (Enc.emit bs >>= f).runs ctx b w ↔ ∃ w₂, (f ()).runs ctx b w₂ ∧ w = bs ++ w₂ := by
  constructor
  · rintro ⟨⟨⟩, w₁, w₂, rfl, hf, rfl⟩
    exact ⟨w₂, hf, rfl⟩
  · rintro ⟨w₂, hf, rfl⟩
    exact ⟨(), bs, w₂, rfl, hf, rfl⟩

theorem enc_check_bind_runs_iff {β : Type} (ctx : EncCtx)
    (p : Prop) (f : Unit → Enc β) (b : β) (w : Bytes) :
    (Enc.check p >>= f).runs ctx b w ↔ p ∧ (f ()).runs ctx b w := by
  constructor
  · rintro ⟨⟨⟩, w₁, w₂, ⟨hp, rfl⟩, hf, rfl⟩
    exact ⟨hp, by simpa using hf⟩
  · rintro ⟨hp, hf⟩
    exact ⟨(), [], w, ⟨hp, rfl⟩, hf, by simp⟩

theorem enc_checkCanon_bind_runs_iff {β : Type} (ctx : EncCtx)
    (p : Prop) (f : Unit → Enc β) (b : β) (w : Bytes) :
    (Enc.checkCanon p >>= f).runs ctx b w ↔ (ctx.canon = true → p) ∧ (f ()).runs ctx b w := by
  constructor
  · rintro ⟨⟨⟩, w₁, w₂, ⟨hp, rfl⟩, hf, rfl⟩
    exact ⟨hp, by simpa using hf⟩
  · rintro ⟨hp, hf⟩
    exact ⟨(), [], w, ⟨hp, rfl⟩, hf, by simp⟩

theorem enc_limit_bind_runs_iff {β : Type} (ctx : EncCtx)
    (p : Prop) (f : Unit → Enc β) (b : β) (w : Bytes) :
    (Enc.limit p >>= f).runs ctx b w ↔ (ctx.lim = true → p) ∧ (f ()).runs ctx b w := by
  constructor
  · rintro ⟨⟨⟩, w₁, w₂, ⟨hp, rfl⟩, hf, rfl⟩
    exact ⟨hp, by simpa using hf⟩
  · rintro ⟨hp, hf⟩
    exact ⟨(), [], w, ⟨hp, rfl⟩, hf, by simp⟩

theorem enc_pick_bind_runs_iff {α β : Type} (ctx : EncCtx)
    (valid : α → Prop) (f : α → Enc β) (b : β) (w : Bytes) :
    (Enc.pick valid >>= f).runs ctx b w ↔ ∃ a, valid a ∧ (f a).runs ctx b w := by
  constructor
  · rintro ⟨a, w₁, w₂, ⟨hv, rfl⟩, hf, rfl⟩
    exact ⟨a, hv, by simpa using hf⟩
  · rintro ⟨a, hv, hf⟩
    exact ⟨a, [], w, ⟨hv, rfl⟩, hf, by simp⟩

theorem enc_pickCanon_bind_runs_iff {α β : Type} (ctx : EncCtx)
    (c : α) (valid : α → Prop) (f : α → Enc β) (b : β) (w : Bytes) :
    (Enc.pickCanon c valid >>= f).runs ctx b w ↔
      ∃ a, valid a ∧ (ctx.canon = true → a = c) ∧ (f a).runs ctx b w := by
  constructor
  · rintro ⟨a, w₁, w₂, ⟨hv, hc, rfl⟩, hf, rfl⟩
    exact ⟨a, hv, hc, by simpa using hf⟩
  · rintro ⟨a, hv, hc, hf⟩
    exact ⟨a, [], w, ⟨hv, hc, rfl⟩, hf, by simp⟩

theorem enc_capture_bind_runs_iff {α β : Type} (ctx : EncCtx)
    (m : Enc α) (f : α × Bytes → Enc β) (b : β) (w : Bytes) :
    (Enc.capture m >>= f).runs ctx b w ↔
      ∃ a sub, m.runs ctx a sub ∧ (f (a, sub)).runs ctx b w := by
  constructor
  · rintro ⟨⟨a, sub⟩, w₁, w₂, ⟨hm, rfl⟩, hf, rfl⟩
    exact ⟨a, sub, hm, by simpa using hf⟩
  · rintro ⟨a, sub, hm, hf⟩
    exact ⟨(a, sub), [], w, ⟨hm, rfl⟩, hf, by simp⟩

theorem enc_bind_assoc_runs_iff {α β γ : Type} (ctx : EncCtx)
    (m : Enc α) (f : α → Enc β) (g : β → Enc γ) (c : γ) (w : Bytes) :
    ((m >>= f) >>= g).runs ctx c w ↔ (m >>= fun a => f a >>= g).runs ctx c w := by
  constructor
  · rintro ⟨b, w₁₂, w₃, ⟨a, w₁, w₂, hm, hf, rfl⟩, hg, rfl⟩
    exact ⟨a, w₁, w₂ ++ w₃, hm, ⟨b, w₂, w₃, hf, hg, rfl⟩, by simp [List.append_assoc]⟩
  · rintro ⟨a, w₁, w₂₃, hm, ⟨b, w₂, w₃, hf, hg, rfl⟩, rfl⟩
    exact ⟨b, w₁ ++ w₂, w₃, ⟨a, w₁, w₂, hm, hf, rfl⟩, hg, by simp [List.append_assoc]⟩

theorem enc_bind_pure_right_runs_iff {α : Type} (ctx : EncCtx)
    (m : Enc α) (a : α) (w : Bytes) :
    (m >>= fun x => pure x).runs ctx a w ↔ m.runs ctx a w := by
  constructor
  · rintro ⟨x, w₁, w₂, hm, ⟨rfl, rfl⟩, rfl⟩
    simpa using hm
  · intro hm
    exact ⟨a, w, [], hm, ⟨rfl, rfl⟩, by simp⟩

/-! ## 3. Polymorphic Prefix-Cursor & Wire-Framing Algebra -/

theorem append_inj_of_length_eq_left {α : Type u} {w₁ r₁ w₂ r₂ : List α}
    (h : w₁ ++ r₁ = w₂ ++ r₂) (hlen : w₁.length = w₂.length) :
    w₁ = w₂ ∧ r₁ = r₂ :=
  List.append_inj h hlen

theorem append_inj_of_length_eq_right {α : Type u} {w₁ r₁ w₂ r₂ : List α}
    (h : w₁ ++ r₁ = w₂ ++ r₂) (hlen : r₁.length = r₂.length) :
    w₁ = w₂ ∧ r₁ = r₂ :=
  List.append_inj' h hlen

theorem take_append_of_length_eq {α : Type u} {n : Nat} {w r : List α}
    (hlen : w.length = n) :
    (w ++ r).take n = w := by
  subst hlen
  exact List.take_left

theorem drop_append_of_length_eq {α : Type u} {n : Nat} {w r : List α}
    (hlen : w.length = n) :
    (w ++ r).drop n = r := by
  subst hlen
  exact List.drop_left

theorem take_drop_append_middle {α : Type u} {n₁ n₂ : Nat} {w₁ w₂ r : List α}
    (h₁ : w₁.length = n₁) (h₂ : w₂.length = n₂) :
    ((w₁ ++ w₂ ++ r).drop n₁).take n₂ = w₂ := by
  rw [List.append_assoc, drop_append_of_length_eq h₁, take_append_of_length_eq h₂]

theorem drop_drop_append_middle {α : Type u} {n₁ n₂ : Nat} {w₁ w₂ r : List α}
    (h₁ : w₁.length = n₁) (h₂ : w₂.length = n₂) :
    ((w₁ ++ w₂ ++ r).drop n₁).drop n₂ = r := by
  rw [List.append_assoc, drop_append_of_length_eq h₁, drop_append_of_length_eq h₂]

theorem prefix_split_eq_iff {α : Type u} {n : Nat} (w r buf : List α) (hlen : w.length = n) :
    w ++ r = buf ↔ n ≤ buf.length ∧ buf.take n = w ∧ buf.drop n = r := by
  constructor
  · rintro rfl
    refine ⟨by simp [hlen], take_append_of_length_eq hlen, drop_append_of_length_eq hlen⟩
  · rintro ⟨_, htake, hdrop⟩
    rw [← htake, ← hdrop, List.take_append_drop]

theorem option_cursor_bind_eq_some_iff {α β : Type u} {γ : Type u}
    (m : Option (α × List γ)) (f : α × List γ → Option (β × List γ))
    (b : β) (rest : List γ) :
    (m >>= f) = some (b, rest) ↔
      ∃ a mid, m = some (a, mid) ∧ f (a, mid) = some (b, rest) := by
  cases m with
  | none => simp [Bind.bind, Option.bind]
  | some p =>
    rcases p with ⟨a, mid⟩
    constructor
    · intro h
      exact ⟨a, mid, rfl, h⟩
    · rintro ⟨a', mid', hEq, hf⟩
      injection hEq with hPair
      injection hPair with ha hmid
      subst ha; subst hmid
      exact hf

theorem except_cursor_bind_eq_ok_iff {ε : Type u} {α β γ : Type v}
    (m : Except ε (α × List γ)) (f : α × List γ → Except ε (β × List γ))
    (b : β) (rest : List γ) :
    (m >>= f) = Except.ok (b, rest) ↔
      ∃ a mid, m = Except.ok (a, mid) ∧ f (a, mid) = Except.ok (b, rest) := by
  cases m with
  | error e => simp [Bind.bind, Except.bind]
  | ok p =>
    rcases p with ⟨a, mid⟩
    constructor
    · intro h
      exact ⟨a, mid, rfl, h⟩
    · rintro ⟨a', mid', hEq, hf⟩
      injection hEq with hPair
      injection hPair with ha hmid
      subst ha; subst hmid
      exact hf

theorem option_cursor_bind_some {α β : Type u} (a : α) (f : α → Option β) :
    ((some a : Option α) >>= f) = f a :=
  rfl

theorem option_cursor_bind_none {α β : Type u} (f : α → Option β) :
    ((none : Option α) >>= f) = none :=
  rfl

theorem except_cursor_bind_ok {ε : Type u} {α β : Type v} (a : α) (f : α → Except ε β) :
    ((Except.ok a : Except ε α) >>= f) = f a :=
  rfl

theorem except_cursor_bind_error {ε : Type u} {α β : Type v} (e : ε) (f : α → Except ε β) :
    ((Except.error e : Except ε α) >>= f) = Except.error e :=
  rfl

theorem option_cursor_telescoping {α β γ : Type u}
    {p₁ : List γ → Option (α × List γ)}
    {p₂ : α → List γ → Option (β × List γ)}
    {w₁ w₂ r : List γ} {a : α} {b : β}
    (h₁ : p₁ (w₁ ++ (w₂ ++ r)) = some (a, w₂ ++ r))
    (h₂ : p₂ a (w₂ ++ r) = some (b, r)) :
    (p₁ (w₁ ++ w₂ ++ r) >>= fun x => p₂ x.1 x.2) = some (b, r) := by
  rw [List.append_assoc, h₁]
  exact h₂

end Carbon.Solvers
