/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Dsl.SepLogic

/-!
# Rust ABI `Option` and `Result` Encoders (`Specs.Dsl.RustAbi`)

- **Role:** Opt-in library specification vocabulary (`Lib::Specs`, `Role::Spec`, `0` `ProofLib` /
  `Iris` imports, `0` theorems). Isolated via `LIBRARY_SPEC_MODULES`.
- **Purpose:** Typed return-value encodings (`RetEnc`) and in-memory predicates for common
  `Option<T>` and `Result<T, E>` layouts under `rustc 1.98.1` (`aarch64-unknown-linux-musl` /
  `aarch64-unknown-linux-gnu`).
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Dsl.RustAbi

open Arm64 Specs.Dsl
open scoped Specs.Dsl

/-- A typed Rust return-value encoding: `holds sf v` says exit state `sf` returns the Rust value
    represented by `v : α` under the AArch64 ABI. -/
structure RetEnc (α : Type) where
  holds : ∀ {OsExt VmExt : Type}, CpuState OsExt VmExt → α → Prop

/-! ## `ScalarPair` `Option<intN>` (tag register + payload register) -/

/-- `Option<u64>` / `Option<i64>` / `Option<usize>`: LLVM `{ i64, i64 }`.
    `none ↔ X0 = 0` (`X1` unconstrained), `some v ↔ X0 = 1 ∧ X1 = v`. -/
def optionU64 : RetEnc (Option (BitVec 64)) where
  holds sf
    | none => sf.readReg64 .x0 = 0#64
    | some v => sf.readReg64 .x0 = 1#64 ∧ sf.readReg64 .x1 = v

/-- `Option<u32>` / `Option<i32>`: LLVM `{ i32, i32 }` (`W0` tag, `W1` payload). -/
def optionU32 : RetEnc (Option (BitVec 32)) where
  holds sf
    | none => sf.readReg32 .x0 = 0#32
    | some v => sf.readReg32 .x0 = 1#32 ∧ sf.readReg32 .x1 = v

/-- `Option<u16>` / `Option<i16>`: LLVM `{ i16, i16 }` (`W0[15:0]` tag, `W1[15:0]` payload). -/
def optionU16 : RetEnc (Option (BitVec 16)) where
  holds sf
    | none => (sf.readReg32 .x0).truncate 16 = 0#16
    | some v => (sf.readReg32 .x0).truncate 16 = 1#16 ∧ (sf.readReg32 .x1).truncate 16 = v

/-- `Option<u8>` / `Option<i8>`: LLVM `{ i1, i8 }` (`W0[0]` tag, `W1[7:0]` payload). -/
def optionU8 : RetEnc (Option (BitVec 8)) where
  holds sf
    | none => (sf.readReg32 .x0).truncate 1 = 0#1
    | some v => (sf.readReg32 .x0).truncate 1 = 1#1 ∧ (sf.readReg32 .x1).truncate 8 = v

/-! ## Niche-encoded `Option` in one register -/

/-- `Option<&T>` / `Option<&mut T>` / `Option<Box<T>>` / `Option<NonNull<T>>` /
    `Option<NonZeroU64>`: null niche in `X0`. -/
def optionNonNull64 : RetEnc (Option (BitVec 64)) where
  holds sf
    | none => sf.readReg64 .x0 = 0#64
    | some p => p ≠ 0#64 ∧ sf.readReg64 .x0 = p

/-- `Option<NonZeroU32>`: zero niche in `W0`. -/
def optionNonZero32 : RetEnc (Option (BitVec 32)) where
  holds sf
    | none => sf.readReg32 .x0 = 0#32
    | some v => v ≠ 0#32 ∧ sf.readReg32 .x0 = v

/-- `Option<&[T]>` / `Option<&str>`: null niche in data pointer `X0`, length in `X1`. -/
def optionSlice : RetEnc (Option (BitVec 64 × BitVec 64)) where
  holds sf
    | none => sf.readReg64 .x0 = 0#64
    | some (p, n) => p ≠ 0#64 ∧ sf.readReg64 .x0 = p ∧ sf.readReg64 .x1 = n

/-! ## `ScalarPair` `Result<T, E>` (`0` = `Ok`, `1` = `Err`) -/

/-- `Result<u64, u64>` (also `usize`/`i64`): LLVM `{ i64, i64 }`. -/
def resultU64 : RetEnc (Except (BitVec 64) (BitVec 64)) where
  holds sf
    | .ok v => sf.readReg64 .x0 = 0#64 ∧ sf.readReg64 .x1 = v
    | .error e => sf.readReg64 .x0 = 1#64 ∧ sf.readReg64 .x1 = e

/-- `Result<u64, ()>` (also `usize`/`i64`): LLVM `{ i64, i64 }`; `X1` unconstrained on `Err`. -/
def resultU64Unit : RetEnc (Except Unit (BitVec 64)) where
  holds sf
    | .ok v => sf.readReg64 .x0 = 0#64 ∧ sf.readReg64 .x1 = v
    | .error () => sf.readReg64 .x0 = 1#64

/-- `Result<u32, u32>` (also `i32`): LLVM `{ i32, i32 }`. -/
def resultU32 : RetEnc (Except (BitVec 32) (BitVec 32)) where
  holds sf
    | .ok v => sf.readReg32 .x0 = 0#32 ∧ sf.readReg32 .x1 = v
    | .error e => sf.readReg32 .x0 = 1#32 ∧ sf.readReg32 .x1 = e

/-- `Result<(), u32>`: LLVM `{ i32, i32 }`; `W1` unconstrained on `Ok`. -/
def resultUnitU32 : RetEnc (Except (BitVec 32) Unit) where
  holds sf
    | .ok () => sf.readReg32 .x0 = 0#32
    | .error e => sf.readReg32 .x0 = 1#32 ∧ sf.readReg32 .x1 = e

/-- `Result<u8, E>`: LLVM `{ i1, i8 }`. -/
def resultU8 : RetEnc (Except (BitVec 8) (BitVec 8)) where
  holds sf
    | .ok v => (sf.readReg32 .x0).truncate 1 = 0#1 ∧ (sf.readReg32 .x1).truncate 8 = v
    | .error e => (sf.readReg32 .x0).truncate 1 = 1#1 ∧ (sf.readReg32 .x1).truncate 8 = e

/-! ## In-memory `Option` (sret buffers and struct fields) -/

/-- `Option<T>` of size `size` at `p` with a `usize::MAX` capacity niche at offset 0. -/
def optionCapNicheAt {α : Type} (size : Nat) (inner : BitVec 64 → α → SepProp)
    (p : BitVec 64) : Option α → SepProp
  | none => (p ↦₆₄ 0xffff_ffff_ffff_ffff#64) ∗ memRegion (p + 8#64) (size - 8)
  | some x => inner p x

/-- `Option<T>` at `p` with an explicit 8-byte tag word (`0` = `None`, `1` = `Some`). -/
def optionTagged64At {α : Type} (payloadSize : Nat) (inner : BitVec 64 → α → SepProp)
    (p : BitVec 64) : Option α → SepProp
  | none => (p ↦₆₄ 0#64) ∗ memRegion (p + 8#64) payloadSize
  | some x => (p ↦₆₄ 1#64) ∗ inner (p + 8#64) x

end Specs.Dsl.RustAbi
