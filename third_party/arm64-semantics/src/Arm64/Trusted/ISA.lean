/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Syntax
public import Arm64.Trusted.ISA.Decode
public import Arm64.Trusted.ISA.Memory
public import Arm64.Trusted.ISA.State
public import Arm64.Trusted.ISA.Float
public import Arm64.Trusted.ISA.Eval
public import Arm64.Trusted.ISA.Semantics

/-!
# Pure Architectural AArch64 ISA Umbrella (`Arm64.Trusted.ISA`)

- **Layer / Role**: `Arm64` Trusted Computing Base (`Role::Spec`, `CoreInitOnly`, definitions only,
  0 theorems, 0 Linux syscall or OS-state imports).
- **Purpose & Key Exports**: Re-exports the OS-independent AArch64 A64 instruction syntax, decoder,
  3-bit `(r, w, x)` virtual memory (`Perm`, `VmMeta`, `Mem`), architectural CPU state (`CpuState`),
  IEEE-754 scalar floating-point semantics, single-instruction evaluator (`execInstWithSvc`), and
  small-step operational semantics (`CpuProgram`, `Step`, `Steps`, `StepsUntil`).
-/

public section
