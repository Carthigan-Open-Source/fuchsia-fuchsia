/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import Lean

/-!
# Linear Functional Lemmas for `List.sum`, `map`, `filter`, `flatMap` (`ProofLib.Solvers.ListSumLemmas`)

- **Layer / Role**: Untrusted pure list-functional lemma foundation (`ProofLib:Proof`, zero
  Mathlib imports, zero extra axioms).
- **Purpose**: Provides linear homomorphism identities (`sum_map_const`, `sum_map_add`,
  `sum_map_mul_left`, `sum_map_mul_right`, `sum_flatMap`, `length_flatMap`), filter/slice
  partition identities and bounds (`sum_filter_add_not`, `sum_map_filter_add_not`,
  `sum_take_add_drop`, `sum_map_sub_le`, `sum_map_filter_sub_le`), and pointwise monotonicity
  lemmas (`sum_map_le_sum_map`, `sum_map_le_length_mul`) used by `list_sum_solve`.
-/

set_option autoImplicit false

/-- Curated structural `List.sum` / `map` / `flatMap` normalization simp set for `list_sum_solve`. -/
register_simp_attr list_sum_simp

public section

namespace Carbon.Solvers

universe u v

/-! ## 1. Linear Homomorphisms on `List.sum` -/

theorem sum_map_const {α : Type u} (xs : List α) (c : Nat) :
    (xs.map fun _ => c).sum = xs.length * c := by
  induction xs with
  | nil => simp
  | cons _ xs ih =>
    simp only [List.map_cons, List.sum_cons, List.length_cons, ih, Nat.add_mul, Nat.one_mul]
    omega

theorem sum_map_one {α : Type u} (xs : List α) :
    (xs.map fun _ => 1).sum = xs.length := by
  rw [sum_map_const, Nat.mul_one]

theorem sum_map_add {α : Type u} (xs : List α) (f g : α → Nat) :
    (xs.map fun x => f x + g x).sum = (xs.map f).sum + (xs.map g).sum := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    simp only [List.map_cons, List.sum_cons, ih]
    omega

theorem sum_map_mul_left {α : Type u} (xs : List α) (c : Nat) (f : α → Nat) :
    (xs.map fun x => c * f x).sum = c * (xs.map f).sum := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    simp only [List.map_cons, List.sum_cons, ih, Nat.mul_add]

theorem sum_map_mul_right {α : Type u} (xs : List α) (f : α → Nat) (c : Nat) :
    (xs.map fun x => f x * c).sum = (xs.map f).sum * c := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    simp only [List.map_cons, List.sum_cons, ih, Nat.add_mul]

theorem sum_map_compose {α : Type u} {β : Type v} (xs : List α) (f : α → β) (g : β → Nat) :
    ((xs.map f).map g).sum = (xs.map fun x => g (f x)).sum := by
  rw [List.map_map]
  rfl

theorem sum_flatMap_eq {α : Type u} (xs : List α) (f : α → List Nat) :
    (xs.flatMap f).sum = (xs.map fun x => (f x).sum).sum := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    simp only [List.flatMap_cons, List.sum_append, List.map_cons, List.sum_cons, ih]

theorem length_flatMap_eq {α : Type u} {β : Type v} (xs : List α) (f : α → List β) :
    (xs.flatMap f).length = (xs.map fun x => (f x).length).sum := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    simp only [List.flatMap_cons, List.length_append, List.map_cons, List.sum_cons, ih]

theorem sum_replicate_eq (n c : Nat) :
    (List.replicate n c).sum = n * c := by
  induction n with
  | zero => simp
  | succ n ih =>
    simp only [List.replicate_succ, List.sum_cons, ih, Nat.add_mul, Nat.one_mul]
    omega

/-! ## 2. Filter, Partition, & Slice Bounds -/

theorem sum_filter_add_not (xs : List Nat) (p : Nat → Bool) :
    (xs.filter p).sum + (xs.filter fun x => !p x).sum = xs.sum := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    cases hp : p x <;> simp [hp] <;> omega

theorem sum_filter_le (xs : List Nat) (p : Nat → Bool) :
    (xs.filter p).sum ≤ xs.sum := by
  have h := sum_filter_add_not xs p
  omega

theorem sum_map_filter_add_not {α : Type u} (xs : List α) (p : α → Bool) (f : α → Nat) :
    ((xs.filter p).map f).sum + ((xs.filter fun x => !p x).map f).sum = (xs.map f).sum := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    cases hp : p x <;> simp [hp] <;> omega

theorem sum_map_filter_le {α : Type u} (xs : List α) (p : α → Bool) (f : α → Nat) :
    ((xs.filter p).map f).sum ≤ (xs.map f).sum := by
  have h := sum_map_filter_add_not xs p f
  omega

theorem length_filter_add_not {α : Type u} (xs : List α) (p : α → Bool) :
    (xs.filter p).length + (xs.filter fun x => !p x).length = xs.length := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    cases hp : p x <;> simp [hp] <;> omega

theorem sum_take_add_drop (xs : List Nat) (n : Nat) :
    (xs.take n).sum + (xs.drop n).sum = xs.sum := by
  rw [← List.sum_append, List.take_append_drop]

theorem sum_map_take_add_drop {α : Type u} (xs : List α) (f : α → Nat) (n : Nat) :
    ((xs.take n).map f).sum + ((xs.drop n).map f).sum = (xs.map f).sum := by
  rw [← List.sum_append, ← List.map_append, List.take_append_drop]

/-! ## 3. Pointwise Monotonicity & Subtraction Bounds -/

theorem sum_map_le_sum_map {α : Type u} (xs : List α) (f g : α → Nat)
    (h : ∀ x ∈ xs, f x ≤ g x) :
    (xs.map f).sum ≤ (xs.map g).sum := by
  induction xs with
  | nil => simp
  | cons x xs ih =>
    simp only [List.map_cons, List.sum_cons]
    have hx : f x ≤ g x := h x (List.Mem.head _)
    have hxs : (xs.map f).sum ≤ (xs.map g).sum :=
      ih fun y hy => h y (List.Mem.tail _ hy)
    omega

theorem sum_map_le_length_mul {α : Type u} (xs : List α) (f : α → Nat) (c : Nat)
    (h : ∀ x ∈ xs, f x ≤ c) :
    (xs.map f).sum ≤ xs.length * c := by
  rw [← sum_map_const xs c]
  exact sum_map_le_sum_map xs f (fun _ => c) h

theorem sum_map_sub_le {α : Type u} (xs : List α) (f g : α → Nat) :
    (xs.map fun x => f x - g x).sum ≤ (xs.map f).sum :=
  sum_map_le_sum_map xs (fun x => f x - g x) f (fun _ _ => Nat.sub_le _ _)

theorem sum_map_filter_sub_le {α : Type u} (xs : List α) (p : α → Bool) (f g : α → Nat) :
    ((xs.filter p).map fun x => f x - g x).sum ≤ (xs.map f).sum :=
  Nat.le_trans (sum_map_sub_le (xs.filter p) f g) (sum_map_filter_le xs p f)

theorem mem_le_sum (xs : List Nat) {x : Nat} (hx : x ∈ xs) : x ≤ xs.sum := by
  induction xs with
  | nil => cases hx
  | cons y ys ih =>
    simp only [List.sum_cons]
    cases hx with
    | head => omega
    | tail _ hmem =>
      have h := ih hmem
      omega

theorem mem_map_le_sum {α : Type u} (xs : List α) (f : α → Nat) {x : α} (hx : x ∈ xs) :
    f x ≤ (xs.map f).sum := by
  exact mem_le_sum (xs.map f) (List.mem_map_of_mem hx)

end Carbon.Solvers
