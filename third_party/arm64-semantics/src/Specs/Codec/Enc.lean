/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Codec.Codec

/-!
# Non-Deterministic Encoding Monad (`Specs.Codec.Enc`)

- **Role:** `Role::Spec` (trusted, 0 theorems, 0 `Arm64.*` imports).
- **Purpose:** Monadic combinator layer for writing non-deterministic wire encoders in `do`
  notation (`emit`, `pick`, `pickCanon`, `or` / `<|>`, `check`, `checkCanon`, `limit`), composing
  them with executable inner decoders/decompressors (`encodeBy`, `capture`), and opting per
  standard into **permissive** (`CodecSpec.permissive`) vs. **canonical** (`CodecSpec.canonical`)
  decoding.
- **Monotonicity by construction:** `EncCtx` is inspected only positively by `checkCanon`,
  `pickCanon`, and `limit`, so `canon = true` always refines `canon = false` and
  `lim = true` always refines `lim = false`.
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Codec

/-- Mode switches threaded through an `Enc` computation:
    - `canon = false`: permissive wire grammar; `canon = true`: canonical/deterministic encoding.
    - `lim = false`: unbounded standard validity; `lim = true`: within library profile limits. -/
structure EncCtx where
  canon : Bool := false
  lim   : Bool := false

/-- Non-deterministic encoding monad over semantic values `α`.
    `m.runs ctx a w` holds when `m` in mode `ctx` yields value `a` and emits wire bytes `w`. -/
structure Enc (α : Type) where
  runs : EncCtx → α → Bytes → Prop

namespace Enc

instance : Monad Enc where
  pure a   := ⟨fun _ x w => x = a ∧ w = []⟩
  bind m f := ⟨fun ctx b w => ∃ a w₁ w₂, m.runs ctx a w₁ ∧ (f a).runs ctx b w₂ ∧ w = w₁ ++ w₂⟩

/-- Unconditionally fail (reject). -/
def fail {α : Type} : Enc α :=
  ⟨fun _ _ _ => False⟩

instance {α : Type} : Inhabited (Enc α) := ⟨fail⟩

/-- Emit literal wire bytes `bs`. -/
def emit (bs : Bytes) : Enc Unit :=
  ⟨fun _ _ w => w = bs⟩

/-- Enforce a validity condition `p` in all modes. -/
def check (p : Prop) : Enc Unit :=
  ⟨fun _ _ w => p ∧ w = []⟩

/-- Enforce `p` only in canonical mode (`ctx.canon = true`). -/
def checkCanon (p : Prop) : Enc Unit :=
  ⟨fun ctx _ w => (ctx.canon = true → p) ∧ w = []⟩

/-- Enforce a library resource/profile cap `p` when `ctx.lim = true`. -/
def limit (p : Prop) : Enc Unit :=
  ⟨fun ctx _ w => (ctx.lim = true → p) ∧ w = []⟩

/-- Non-deterministically pick any `a : α` satisfying `valid a` (permitted in all modes). -/
def pick {α : Type} (valid : α → Prop := fun _ => True) : Enc α :=
  ⟨fun _ a w => valid a ∧ w = []⟩

/-- Pick `c` in canonical mode, or any `a` satisfying `valid a` in permissive mode. -/
def pickCanon {α : Type} (c : α) (valid : α → Prop) : Enc α :=
  ⟨fun ctx a w => valid a ∧ (ctx.canon = true → a = c) ∧ w = []⟩

/-- Non-deterministically run either `a` or `b` (symmetric union in all modes). -/
def or {α : Type} (a b : Enc α) : Enc α :=
  ⟨fun ctx x w => a.runs ctx x w ∨ b.runs ctx x w⟩

instance {α : Type} : OrElse (Enc α) where
  orElse a b := Enc.or a (b ())

/-- Run `m` off-wire, returning `(a, subWire)` while emitting `[]` so the caller can frame, CRC,
    or chunk-split `subWire` before calling `emit`. -/
def capture {α : Type} (m : Enc α) : Enc (α × Bytes) :=
  ⟨fun ctx p w => m.runs ctx p.1 p.2 ∧ w = []⟩

/-- Lift a value-indexed encoder `f : α → Enc Unit` into `Enc α`. -/
def ofFn {α : Type} (f : α → Enc Unit) : Enc α :=
  ⟨fun ctx a w => (f a).runs ctx () w⟩

/-- Encode `a` via any byte stream `w` that `dec` decodes to `a` (for hybrid outer-encoder +
    inner-decompressor formats). -/
def encodeBy {α : Type} (dec : Bytes → Option α) (a : α) : Enc Unit :=
  ⟨fun _ _ w => dec w = some a⟩

end Enc

/-- Build a **permissive** `CodecSpec` (`canon = false`) from `e : Enc α`: `decode` accepts all
    standard-valid wire encodings produced by `e` within `decodeLimit`. -/
def CodecSpec.permissive {α : Type}
    (e : Enc α)
    (dump : α → Bytes)
    (examples : List (Bytes × α))
    (budget : Budget := {})
    (encodeLimit : Bytes → Prop := fun _ => True) : CodecSpec α where
  Encodes := e.runs { canon := false, lim := false }
  dump := dump
  isCanonical := false
  budget := budget
  decodeLimit := e.runs { canon := false, lim := true }
  encodeLimit := encodeLimit
  examples := examples

/-- Build a **canonical** `CodecSpec` (`canon = true`) from `e : Enc α`: `decode` rejects
    non-canonical encodings, `encode` emits only canonical encodings, and `CodecSpec.Covers`
    enforces both `decode ∘ encode = id` (`v₁ = v₂`) and uniqueness of wire encoding (`w₁ = w₂`). -/
def CodecSpec.canonical {α : Type}
    (e : Enc α)
    (dump : α → Bytes)
    (examples : List (Bytes × α))
    (budget : Budget := {})
    (encodeLimit : Bytes → Prop := fun _ => True) : CodecSpec α where
  Encodes := e.runs { canon := true, lim := false }
  dump := dump
  isCanonical := true
  budget := budget
  decodeLimit := e.runs { canon := true, lim := true }
  encodeLimit := encodeLimit
  examples := examples

end Specs.Codec
