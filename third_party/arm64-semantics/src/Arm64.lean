/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted

/-!
# `Arm64`: Top-Level Trusted Computing Base Umbrella Module

- **Layer / Role**: `Arm64` Trusted Computing Base (`Role::Spec`, definitions only, 0 theorems).
- **Purpose & Key Exports**: Re-exports `Arm64.Trusted`:
  1. `Arm64/Trusted/ISA/` & `Arm64/Trusted/Syscalls/` — AArch64 ISA and Linux syscall semantics.
  2. `Arm64/Trusted/Object/` — relocatable ELF relocations (`Reloc`).
  3. `Arm64/Trusted/Pure/`, `Arm64/Trusted/Spec/AsciiNum` & `Arm64/Trusted/Surface/Ascii` — byte,
     alignment, and ASCII helpers and string byte literals (`ascii!`, `asciic!`, `asciiCode!`).
  The ELF loader and whole-process semantics (`Arm64.Trusted.Process`) are imported only by
  binary specifications. The untrusted separation-logic program logic lives in `ProofLib/Logic/`,
  and the opt-in library specification DSL lives in `Specs/Dsl/`.
-/

public section
