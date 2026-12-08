/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.Syscalls
public import ProofLib.Process.ElfInit
public import ProofLib.Process.FastElf
public import ProofLib.Process.StaticCarve
public import ProofLib.Process.Brk
public import ProofLib.Process.MmapFixed

/-!
# Whole-Process Adequacy, Static ELF Carving, & VM Syscalls (`ProofLib.Process`)

Umbrella module for whole-process adequacy, ELF64 segment carving, exclusive `SYS_brk` growth,
`SYS_madvise`, and `MAP_FIXED` anonymous `SYS_mmap` rules:
- `ProofLib.Process.ElfInit`: `ElfRunsTo` / `ElfCorrect` / `ElfSafe` adequacy and `ExecveStackLayout`.
- `ProofLib.Process.FastElf` & `ProofLib.Process.StaticCarve`: $O(N)$ `SliceTree` / `ByteTree`
  `memPool` carving and `elab_static_carve`.
- `ProofLib.Process.Brk`: deterministic zero-filled `SYS_brk` growth (`step_sys_brk_grow_zero_det_in_ctx`)
  and `brkUnmapped`-seeded process adequacy (`elfRunsTo_of_loadState_reaches_brk`).
- `ProofLib.Process.MmapFixed`: `SYS_madvise` (`MADV_DONTNEED`, `MADV_FREE`, `isMadviseNoopHint`)
  and `SYS_mmap(MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS)` commit/decommit rules.
-/
