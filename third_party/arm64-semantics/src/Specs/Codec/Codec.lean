/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

/-!
# Polarity-Split Codec Specifications (`Specs.Codec.Codec`)

- **Role:** `Role::Spec` (trusted, 0 theorems, 0 `Arm64.*` imports).
- **Design Principle:**
  1. **Encoder-monad (`CodecSpec.permissive` / `CodecSpec.canonical` in [`Enc.lean`](Enc.lean))** for
     wire formats, containers, and document standards: write a monadic wire encoder `e : Enc α` in
     `do` notation (`emit`, `pick`, `pickCanon`, `prefer`, `check`, `checkCanon`, `limit`), defining
     decoding relationally without concrete-syntax byte parsers in `Spec/`.
  2. **Decompressor-first (`CodecSpec.ofDecompress`)** for compression standards: decompression
     `decompress : Bytes → Option α` is executable, defining compression relationally
     (`decompress wire = some v`).
  3. **Command-script state machines (`CmdCli.ApiSpec.toCodec` in [`CmdCli.lean`](CmdCli.lean))**
     for stateful and stateless APIs.
  4. **Sparse `Config` parameterization** for implementation-defined dialect options: parameterize
     `spec (cfg : Config)` by a small `Config` struct and branch on `cfg` sparingly at narrow
     semantic points.
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Codec

/-- Byte strings, matching `ProcessInputs.stdin` and `ProcessOutcome.stdout`. -/
abbrev Bytes := List (BitVec 8)

/-- Exit status for rejected input (malformed encoding or exceeded resource/profile limit). -/
def rejectCode : BitVec 64 := 1#64

/-- Exit status when `stdin.length` exceeds `budget.maxIn`. -/
def stdinTooLongCode : BitVec 64 := 2#64

/-- CLI mode selected by `argv[1]`. -/
inductive Mode where
  | decode
  | encode
  deriving DecidableEq

/-- I/O size caps and physical-memory budget for one CLI run.
    Global defaults: 16 MiB `maxIn`/`maxOut`, 256 MiB base + 32 B per I/O cap byte. -/
structure Budget where
  maxIn : Nat := 2 ^ 24
  maxOut : Nat := 2 ^ 24
  memBase : Nat := 2 ^ 28
  memPerByte : Nat := 32

/-- Unified relational specification over semantic domain `α`, consumed by [`Cli.lean`](Cli.lean).
    Construct via `CodecSpec.permissive` / `CodecSpec.canonical` ([`Enc.lean`](Enc.lean)),
    `CodecSpec.ofDecompress` (compression), or `CmdCli.ApiSpec.toCodec` ([`CmdCli.lean`](CmdCli.lean)). -/
structure CodecSpec (α : Type) where
  Encodes : α → Bytes → Prop
  dump : α → Bytes
  isCanonical : Bool := false
  deterministic : Bool := true
  budget : Budget := {}
  decodeLimit : α → Bytes → Prop := fun _ _ => True
  encodeLimit : Bytes → Prop := fun _ => True
  examples : List (Bytes × α)

/-- **Decompressor-first constructor** (for compression standards): defines `Encodes` from an
    executable `decompress : Bytes → Option α` (compression is specified relationally by inversion). -/
def CodecSpec.ofDecompress {α : Type}
    (decompress : Bytes → Option α)
    (dump : α → Bytes)
    (examples : List (Bytes × α))
    (budget : Budget := {})
    (decodeLimit : α → Bytes → Prop := fun _ _ => True)
    (encodeLimit : Bytes → Prop := fun _ => True) : CodecSpec α where
  Encodes := fun v w => decompress w = some v
  dump := dump
  budget := budget
  decodeLimit := decodeLimit
  encodeLimit := encodeLimit
  examples := examples

/-- `wire` encodes some semantic value `v` whose canonical dump is `out`. -/
def CodecSpec.DecodesTo {α : Type} (s : CodecSpec α) (wire out : Bytes) : Prop :=
  ∃ v : α, s.Encodes v wire ∧ s.dump v = out

/-- `wire` decodes unambiguously to canonical dump `out`: `out` is a valid decoding of `wire` and
    every valid decoding of `wire` produces `out`. -/
def CodecSpec.Unambiguous {α : Type} (s : CodecSpec α) (wire out : Bytes) : Prop :=
  s.DecodesTo wire out ∧ ∀ out', s.DecodesTo wire out' → out' = out

/-- Non-vacuity, example conformance, and (when `s.isCanonical = true`) canonical partial bijection:
    every `(wire, v)` in `s.examples` is a valid, unambiguous encoding within all decode and encode
    budgets, at least one example has a non-empty canonical dump, `2 ^ 16 ≤ maxIn ≤ maxOut`, peak
    memory fits in `2 ^ 34` bytes (16 GiB), and opting into `isCanonical = true` enforces both
    `decode ∘ encode = id` (`v₁ = v₂`) and uniqueness of wire encoding (`w₁ = w₂`). -/
def CodecSpec.Covers {α : Type} (s : CodecSpec α) : Prop :=
  (∃ ex ∈ s.examples, s.dump ex.2 ≠ []) ∧
  (∀ ex ∈ s.examples,
    let (w, v) := ex
    let d := s.dump v
    s.Encodes v w ∧ (s.deterministic = true → s.Unambiguous w d) ∧
    w.length ≤ s.budget.maxIn ∧ w.length ≤ s.budget.maxOut ∧
    s.decodeLimit v w ∧
    d.length ≤ s.budget.maxIn ∧ d.length ≤ s.budget.maxOut ∧ s.encodeLimit d) ∧
  (s.isCanonical = true →
    (∀ v₁ v₂ w, s.Encodes v₁ w → s.Encodes v₂ w → v₁ = v₂) ∧
    (∀ v w₁ w₂, s.Encodes v w₁ → s.Encodes v w₂ → w₁ = w₂)) ∧
  2 ^ 16 ≤ s.budget.maxIn ∧ s.budget.maxIn ≤ s.budget.maxOut ∧
  s.budget.memBase + s.budget.memPerByte * (s.budget.maxIn + s.budget.maxOut) ≤ 2 ^ 34

end Specs.Codec
