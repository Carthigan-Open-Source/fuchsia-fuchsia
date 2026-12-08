/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.Core
public import ProofLib.Logic.SepProp
public import ProofLib.Logic.World
public import ProofLib.Logic.Hoare
public import ProofLib.Logic.Syscalls
public import ProofLib.Logic.SyscallsFs
public import ProofLib.Logic.ABI
public import ProofLib.Logic.Generic

/-!
# Sealed ARM64 Separation Logic, Hoare Combinators, & AAPCS64 ABI (`ProofLib.Logic`)

- **Layer / Role**: Untrusted proof infrastructure umbrella (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Re-exports the sealed separation-logic assertion type `SepProp`, dynamic ghost
  state, machine ownership atoms, CPS `Reaches`/`ExecAt`/`ReachesAt` Hoare logic, pure-instruction
  evaluator step bridge, and AAPCS64 subroutine contracts (`AbiSpec`, `AbiCallOk`).
-/
