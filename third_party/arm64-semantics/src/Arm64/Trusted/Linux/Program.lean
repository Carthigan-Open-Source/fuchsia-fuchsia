/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.ISA.Semantics
public import Arm64.Trusted.Linux.State

/-!
# Linux AArch64 Program Abbreviation (`Arm64.Trusted.Linux.Program`)

- **Layer / Role**: `Arm64` Trusted Computing Base (`Role::Spec`, `CoreInitOnly`, definitions only,
  0 theorems, 0 `Syscalls` imports).
- **Purpose & Key Exports**: Specializes `CpuProgram` to Linux user-space state
  (`abbrev Program := CpuProgram LinuxOsState LinuxVmMeta`) and re-exports `CpuProgram.*` under
  `namespace Program`. Linux syscall-configured constructors (`Program.linux`, `execInstLinux`,
  `execInst`) live in `Arm64/Trusted/Syscalls.lean`.
-/

@[expose] public section

namespace Arm64

/-- A read-only AArch64 code image specialized to Linux user-space `State`
    (`CpuProgram LinuxOsState LinuxVmMeta`). -/
abbrev Program := CpuProgram LinuxOsState LinuxVmMeta

end Arm64
