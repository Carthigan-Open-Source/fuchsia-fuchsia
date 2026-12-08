/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Codec.Codec
public import Arm64.Trusted.Process

/-!
# Relational `CodecSpec` `stdin` → `stdout` CLI Contract (`Specs.Codec.Cli`)

- **Role:** `Role::Spec` (trusted, 0 theorems).
- **Purpose:** Whole-process `Arm64.Process.ElfRunsTo` specification for static AArch64 Linux CLI
  executables implementing a [`CodecSpec`](Codec.lean):
  - `[_, "decode"]`: read `stdin` as wire bytes and write canonical decoded dump bytes to `stdout`
    (`CodecSpec.DecodeStmt`).
  - `[_, "encode"]`: read `stdin` as canonical dump bytes and write wire bytes that unambiguously
    decode back to `stdin` (`CodecSpec.EncodeStmt`).
  - Exit status `0` on success; `rejectCode` (`1`) when input is invalid or exceeds an output or
    profile limit; `stdinTooLongCode` (`2`) when `stdin.length` exceeds `budget.maxIn`; never
    terminated by a signal under the configured `Budget`.
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Codec

open Arm64 Arm64.Process

/-- The `argv[1]` byte string selecting `m`. -/
def Mode.arg : Mode → Bytes
  | .decode => bytesOfString "decode"
  | .encode => bytesOfString "encode"

/-- `inputs` runs the CLI as `[_, m.arg]`, selecting mode `m`. -/
def CliModeArgv (m : Mode) (inputs : ProcessInputs) : Prop :=
  inputs.argv.drop 1 = [m.arg]

/-- Available physical memory covers `b.memBase + b.memPerByte * (b.maxIn + b.maxOut)`. -/
def Budget.MemOk (b : Budget) (inputs : ProcessInputs) : Prop :=
  b.memBase + b.memPerByte * (b.maxIn + b.maxOut) ≤ inputs.physMemAvail

/-- Decode-mode postcondition for `s : CodecSpec α`: no signal; either exits `0` emitting a valid
    canonical dump of `stdin` (which must be unique whenever `s.deterministic = true`), exits `1`
    (`rejectCode`) when `stdin` is invalid or outside `decodeLimit` / `maxOut`, or exits `2`
    (`stdinTooLongCode`) when `s.budget.maxIn < stdin.length`. -/
def CodecSpec.DecodePost {α : Type} (s : CodecSpec α) (stdin : Bytes) (out : ProcessOutcome) : Prop :=
  out.signal = none ∧
  ((out.exitCode = 0#64 ∧ s.DecodesTo stdin out.stdout ∧
      (s.deterministic = true → s.Unambiguous stdin out.stdout)) ∨
   (out.exitCode = rejectCode ∧
     ¬ ∃ v, s.Encodes v stdin ∧ s.decodeLimit v stdin ∧
            (s.dump v).length ≤ s.budget.maxOut) ∨
   (out.exitCode = stdinTooLongCode ∧ s.budget.maxIn < stdin.length))

/-- Encode-mode postcondition for `s : CodecSpec α`: no signal; either exits `0` emitting wire bytes
    that unambiguously decode back to `stdin` (requiring an in-limit encoding whenever one exists,
    while allowing any standard-valid unambiguous bytes outside the decoder caps), exits `1`
    (`rejectCode`) when `stdin` has no valid in-limit encoding within `maxOut` (or lies outside
    `encodeLimit`), or exits `2` (`stdinTooLongCode`) when `s.budget.maxIn < stdin.length`. -/
def CodecSpec.EncodePost {α : Type} (s : CodecSpec α) (stdin : Bytes) (out : ProcessOutcome) : Prop :=
  out.signal = none ∧
  ((out.exitCode = 0#64 ∧ s.Unambiguous out.stdout stdin ∧
      ((∃ v w, s.dump v = stdin ∧ s.Encodes v w ∧ s.decodeLimit v w) →
        ∃ v, s.Encodes v out.stdout ∧ s.decodeLimit v out.stdout)) ∨
   (out.exitCode = rejectCode ∧
     ¬ (s.encodeLimit stdin ∧
        ∃ v w, s.dump v = stdin ∧ s.Encodes v w ∧
               s.decodeLimit v w ∧ w.length ≤ s.budget.maxOut)) ∨
   (out.exitCode = stdinTooLongCode ∧ s.budget.maxIn < stdin.length))

/-- Whole-binary `decode` statement for `elf` against `s`. -/
def CodecSpec.DecodeStmt {α : Type} (s : CodecSpec α) (elf : Bytes) : Prop :=
  s.Covers ∧
  ElfRunsTo elf
    (fun inputs => inputs.Valid ∧ CliModeArgv .decode inputs ∧ s.budget.MemOk inputs)
    (fun inputs => s.DecodePost inputs.stdin)
    (fun _ _ => False)
    Program.pureMem

/-- Whole-binary `encode` statement for `elf` against `s`. -/
def CodecSpec.EncodeStmt {α : Type} (s : CodecSpec α) (elf : Bytes) : Prop :=
  s.Covers ∧
  ElfRunsTo elf
    (fun inputs => inputs.Valid ∧ CliModeArgv .encode inputs ∧ s.budget.MemOk inputs)
    (fun inputs => s.EncodePost inputs.stdin)
    (fun _ _ => False)
    Program.pureMem

/-- Combined bidirectional (`decode` + `encode`) whole-binary statement for `elf` against `s`. -/
def CodecSpec.CodecStmt {α : Type} (s : CodecSpec α) (elf : Bytes) : Prop :=
  s.DecodeStmt elf ∧ s.EncodeStmt elf

end Specs.Codec
