/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic

/-!
# `SYS_madvise` & `SYS_mmap(MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS)` Rules (`ProofLib.Process.MmapFixed`)

- **Layer / Role**: Untrusted VM syscall proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose & Key Exports**:
  1. `SYS_madvise` (`233`) separation-logic rules matching the exact trusted semantics in
     `Arm64/Trusted/Syscalls/Mm/Madvise.lean`:
     - `Reaches.step_sys_madvise_dontneed_in_ctx` (`MADV_DONTNEED = 4`: zeroes an owned RW anonymous
       region in place to `ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size`,
       returns `0`, `0` `physMem` delta).
     - `Reaches.step_sys_madvise_free_in_ctx` (`MADV_FREE = 8`: transitions an owned RW anonymous
       region to `ptsToLazyFree rb.x0 size ∗ anonRange rb.x0 size`, returns `0`, `0` `physMem`
       delta), paired with store recovery `step_mem_write_lazyFree_in_ctx` clearing `lazyFree` back
       to `ptsTo`.
     - `Reaches.step_sys_madvise_noop_in_ctx` (`isMadviseNoopHint` covering `{0, 1, 2, 3, 14, 15, 16, 17}`,
       including `MADV_HUGEPAGE = 14` and `MADV_NOHUGEPAGE = 15`: preserves `MunmapRegion P` and
       `physMem`, returns `0`) and `Reaches.step_sys_madvise_zero_in_ctx` (`len = 0`).
  2. `SYS_mmap(MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS)` (`222`) commit/decommit rules matching
     `Arm64/Trusted/Syscalls/Mm/Mmap.lean`:
     - `Reaches.step_sys_mmap_fixed_rw_zero_in_ctx` (and `PROT_NONE` commit specialization
       `Reaches.step_sys_mmap_fixed_commit_zero_in_ctx`): transitions `MunmapRegion P` to
       zero-initialized `ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size`
       consuming `physMem (size - refund)` and `0` `vaSlots`.
     - `Reaches.step_sys_mmap_fixed_prot_none_in_ctx` (and RW decommit specialization
       `Reaches.step_sys_mmap_fixed_decommit_in_ctx`): transitions `MunmapRegion P` to
       `protNoneRange rb.x0 size ∗ anonRange rb.x0 size` refunding `physMem refund`.
-/

set_option autoImplicit false

public section

namespace Carbon

open Arm64
open Arm64.Process hiding pageAlignUp

/-- Execute a memory-writing instruction (`STR`, `STP`, `STRB`, `STRH`, `STR Qn`, etc.) onto
    `MADV_FREE` writable bytes `ptsToLazyFree addr newBs.length` from persistent code context `ctx`
    with frame `R`, clearing `lazyFree` and producing `ptsTo addr .full newBs`. -/
theorem step_mem_write_lazyFree_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : ∀ s : State,
      s.status = .Running →
      s.pc = pc →
      MachineRegs.ofState s = rb →
      s.mem.canWrite addr newBs.length = true →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem.writeBytes addr newBs ∧
      s'.tpidrEl0 = s.tpidrEl0 ∧
      s'.brkStart = s.brkStart ∧
      s'.brk = s.brk ∧
      s'.physMemAvail = s.physMemAvail ∧
      s'.fs = s.fs ∧
      s'.trace = s.trace ∧
      s'.sigActions = s.sigActions ∧
      s'.sigAltStack = s.sigAltStack ∧
      s'.sigMask = s.sigMask ∧
      s'.sigPending = s.sigPending ∧
      s'.exclFails = s.exclFails)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToLazyFree addr newBs.length ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsToLazyFree addr newBs.length ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsToLazyFree addr newBs.length) ∗ R) by ac_rfl]
  refine Reaches.step_code_in_ctx (nextPc := nextPc)
    (Q := regsOwn rb' ∗ ptsTo addr .full newBs) hcode
    (Reaches.step_mem_write_lazyFree halign hdec heval) ?_
  rw [show (ctx ∗ (regsOwn rb' ∗ ptsTo addr .full newBs) ∗ R) =
      (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) by ac_rfl]
  exact hcont

namespace Reaches

/-- Alias of `Carbon.step_mem_write_lazyFree_in_ctx` inside `Carbon.Reaches`. -/
theorem step_mem_write_lazyFree_in_ctx {onExit : ProcessOutcome → Prop} {pc nextPc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {word : BitVec 32} {inst : Instr} {rb rb' : MachineRegs}
    {addr : BitVec 64} {newBs : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 word))
    (halign : pc.toNat % 4 = 0)
    (hdec : Arm64.decode word = some inst)
    (heval : ∀ s : State,
      s.status = .Running →
      s.pc = pc →
      MachineRegs.ofState s = rb →
      s.mem.canWrite addr newBs.length = true →
      let s' := Program.pureMem.evalInst inst s
      s'.status = .Running ∧
      s'.pc = nextPc ∧
      MachineRegs.ofState s' = rb' ∧
      s'.mem = s.mem.writeBytes addr newBs ∧
      s'.tpidrEl0 = s.tpidrEl0 ∧
      s'.brkStart = s.brkStart ∧
      s'.brk = s.brk ∧
      s'.physMemAvail = s.physMemAvail ∧
      s'.fs = s.fs ∧
      s'.trace = s.trace ∧
      s'.sigActions = s.sigActions ∧
      s'.sigAltStack = s.sigAltStack ∧
      s'.sigMask = s.sigMask ∧
      s'.sigPending = s.sigPending ∧
      s'.exclFails = s.exclFails)
    (hcont : Reaches onExit nextPc (ctx ∗ regsOwn rb' ∗ ptsTo addr .full newBs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsToLazyFree addr newBs.length ∗ R) post :=
  Carbon.step_mem_write_lazyFree_in_ctx hcode halign hdec heval hcont

/-! ## 1. `SYS_madvise` (`233`) in Persistent Code Context -/

/-- `SYS_madvise` (`233`) with any `advice` whose sign-extended 32-bit `W2` value fails Linux `7.3`'s
    upfront `madvise_behavior_valid` check (`isMadviseBehaviorValid ((rb.x2.truncate 32).signExtend 64) = false`):
    returns `-EINVAL` immediately before alignment, length, or VMA checks, preserving memory and `physMem`. -/
theorem step_sys_madvise_invalid_advice_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hinv : isMadviseBehaviorValid ((rb.x2.truncate 32).signExtend 64) = false)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := -EINVAL } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode (step_sys_madvise_invalid_advice halign hnr hinv) hcont

/-- `SYS_madvise` (`233`) with `len = 0` (`rb.x1 = 0#64`) and any modeled `advice`: returns `0`
    without modifying memory or `physMem`. -/
theorem step_sys_madvise_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_DONTNEED ∨ rb.x2 = MADV_FREE ∨ rb.x2 = MADV_WIPEONFORK ∨
      isMadviseNoopHint rb.x2 = true)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen0 : rb.x1 = 0#64)
    (hlim : rb.x0.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode (step_sys_madvise_zero halign hnr hadv hpg hlen0 hlim) hcont

/-- `SYS_madvise` (`233`) with any non-destructive hint (`isMadviseNoopHint rb.x2 = true`, covering
    `MADV_NORMAL = 0`, `MADV_RANDOM = 1`, `MADV_SEQUENTIAL = 2`, `MADV_WILLNEED = 3`,
    `MADV_HUGEPAGE = 14`, `MADV_NOHUGEPAGE = 15`, `MADV_DONTDUMP = 16`, `MADV_DODUMP = 17`) on
    `MunmapRegion P`: returns `0` preserving `P` and `physMem`. -/
theorem step_sys_madvise_noop_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : isMadviseNoopHint rb.x2 = true)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ P ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ P ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ R) = (ctx ∗ (regsOwn rb ∗ P) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_madvise_noop halign hnr hadv hpg hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ P) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ P ∗ R) by ac_rfl]
  exact hcont

/-- Specialization of `step_sys_madvise_noop_in_ctx` to `ptsTo rb.x0 .full bs`. -/
theorem step_sys_madvise_noop_ptsTo_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : isMadviseNoopHint rb.x2 = true)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs : bs.length = Arm64.pageAlignUp rb.x1.toNat)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x0 .full bs ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗ R) post := by
  have hle64 : bs.length ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_noop_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (hbs ▸ MunmapRegion.ptsTo rb.x0 bs hle64) hcont

/-- Specialization of `step_sys_madvise_noop_in_ctx` to `ptsToUninit rb.x0 size`. -/
theorem step_sys_madvise_noop_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : isMadviseNoopHint rb.x2 = true)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_noop_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (MunmapRegion.uninit rb.x0 _ hle64) hcont

/-- Specialization of `step_sys_madvise_noop_in_ctx` to `ptsToLazyFree rb.x0 size`. -/
theorem step_sys_madvise_noop_lazyFree_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : isMadviseNoopHint rb.x2 = true)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       ptsToLazyFree rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToLazyFree rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_noop_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (MunmapRegion.lazyFree rb.x0 _ hle64) hcont

/-- Specialization of `step_sys_madvise_noop_in_ctx` to `protNoneRange rb.x0 size`. -/
theorem step_sys_madvise_noop_protNone_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : isMadviseNoopHint rb.x2 = true)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_noop_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (MunmapRegion.protNone rb.x0 _ hle64) hcont

/-- `SYS_madvise` (`233`) with `MADV_WIPEONFORK` (`18`) on an owned anonymous mapped region
    `MunmapRegion P rb.x0 size refund ∗ anonRange rb.x0 size`: returns `0` preserving `P`,
    `anonRange`, and `physMem`. -/
theorem step_sys_madvise_wipeonfork_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_WIPEONFORK)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ P ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ P ∗ anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  let size := Arm64.pageAlignUp rb.x1.toNat
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ anonRange rb.x0 size ∗ R) =
      (ctx ∗ (regsOwn rb ∗ P ∗ anonRange rb.x0 size) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_madvise_wipeonfork halign hnr hadv hpg hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ P ∗ anonRange rb.x0 size) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ P ∗ anonRange rb.x0 size ∗ R) by ac_rfl]
  exact hcont

/-- Specialization of `step_sys_madvise_wipeonfork_in_ctx` to `ptsTo rb.x0 .full bs`. -/
theorem step_sys_madvise_wipeonfork_ptsTo_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_WIPEONFORK)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs : bs.length = Arm64.pageAlignUp rb.x1.toNat)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ ptsTo rb.x0 .full bs ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : bs.length ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_wipeonfork_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (hbs ▸ MunmapRegion.ptsTo rb.x0 bs hle64) hcont

/-- Specialization of `step_sys_madvise_wipeonfork_in_ctx` to `ptsToUninit rb.x0 size`. -/
theorem step_sys_madvise_wipeonfork_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_WIPEONFORK)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_wipeonfork_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (MunmapRegion.uninit rb.x0 _ hle64) hcont

/-- `SYS_madvise` (`233`) with `MADV_DONTNEED` (`4`) on an owned RW anonymous region
    `MunmapRegion P rb.x0 size size ∗ anonRange rb.x0 size`: zeroes `[rb.x0, rb.x0 + size)` in place
    to `ptsTo rb.x0 .full (List.replicate size 0#8)`, preserves `anonRange` and `physMem`, and
    returns `0`. -/
theorem step_sys_madvise_dontneed_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_DONTNEED)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) (Arm64.pageAlignUp rb.x1.toNat))
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ P ∗ anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  let size := Arm64.pageAlignUp rb.x1.toNat
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ anonRange rb.x0 size ∗ R) =
      (ctx ∗ (regsOwn rb ∗ P ∗ anonRange rb.x0 size) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_madvise_dontneed halign hnr hadv hpg hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size ∗ R) by ac_rfl]
  exact hcont

/-- Specialization of `step_sys_madvise_dontneed_in_ctx` to `ptsTo rb.x0 .full bs`. -/
theorem step_sys_madvise_dontneed_ptsTo_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_DONTNEED)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs : bs.length = Arm64.pageAlignUp rb.x1.toNat)
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : bs.length ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_dontneed_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (hbs ▸ MunmapRegion.ptsTo rb.x0 bs hle64) hcont

/-- Specialization of `step_sys_madvise_dontneed_in_ctx` to `ptsToUninit rb.x0 size`. -/
theorem step_sys_madvise_dontneed_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_DONTNEED)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_dontneed_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (MunmapRegion.uninit rb.x0 _ hle64) hcont

/-- Specialization of `step_sys_madvise_dontneed_in_ctx` to `ptsToLazyFree rb.x0 size`. -/
theorem step_sys_madvise_dontneed_lazyFree_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_DONTNEED)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToLazyFree rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_dontneed_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (MunmapRegion.lazyFree rb.x0 _ hle64) hcont

/-- `SYS_madvise` (`233`) with `MADV_FREE` (`8`) on an owned RW anonymous region
    `MunmapRegion P rb.x0 size size ∗ anonRange rb.x0 size`: marks `[rb.x0, rb.x0 + size)` as
    `ptsToLazyFree rb.x0 size`, preserves `anonRange` and `physMem`, and returns `0`. -/
theorem step_sys_madvise_free_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_FREE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) (Arm64.pageAlignUp rb.x1.toNat))
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsToLazyFree rb.x0 size ∗ anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ P ∗ anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  let size := Arm64.pageAlignUp rb.x1.toNat
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ anonRange rb.x0 size ∗ R) =
      (ctx ∗ (regsOwn rb ∗ P ∗ anonRange rb.x0 size) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_madvise_free halign hnr hadv hpg hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        ptsToLazyFree rb.x0 size ∗ anonRange rb.x0 size) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        ptsToLazyFree rb.x0 size ∗ anonRange rb.x0 size ∗ R) by ac_rfl]
  exact hcont

/-- Specialization of `step_sys_madvise_free_in_ctx` to `ptsTo rb.x0 .full bs`. -/
theorem step_sys_madvise_free_ptsTo_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {bs : List (BitVec 8)} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_FREE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hbs : bs.length = Arm64.pageAlignUp rb.x1.toNat)
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsToLazyFree rb.x0 size ∗ anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full bs ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : bs.length ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_free_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (hbs ▸ MunmapRegion.ptsTo rb.x0 bs hle64) hcont

/-- Specialization of `step_sys_madvise_free_in_ctx` to `ptsToUninit rb.x0 size`. -/
theorem step_sys_madvise_free_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_FREE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsToLazyFree rb.x0 size ∗ anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_free_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (MunmapRegion.uninit rb.x0 _ hle64) hcont

/-- Specialization of `step_sys_madvise_free_in_ctx` to `ptsToLazyFree rb.x0 size`. -/
theorem step_sys_madvise_free_lazyFree_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MADVISE)
    (hadv : rb.x2 = MADV_FREE)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsToLazyFree rb.x0 size ∗ anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToLazyFree rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  exact step_sys_madvise_free_in_ctx hcode halign hnr hadv hpg hlen_pos hlim
    (MunmapRegion.lazyFree rb.x0 _ hle64) hcont

/-! ## 2. `SYS_mmap(MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS)` Commit & Decommit Rules -/

/-- `MAP_FIXED` anonymous `SYS_mmap` (`222`) with `PROT_READ | PROT_WRITE` overwriting
    `MunmapRegion P rb.x0 size refund`: consumes `0` `vaSlots` and net `physMem (size - refund)`,
    returns `rb.x0`, and yields zero-initialized `ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size`. -/
theorem step_sys_mmap_fixed_rw_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON_FIXED)
    (hoff0 : rb.x5 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hmin : MMAP_MIN_ADDR ≤ rb.x0.toNat)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
         ptsTo rb.x0 .full (List.replicate size 0#8) ∗
         anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ P ∗ physMem (Arm64.pageAlignUp rb.x1.toNat - refund) ∗ R) post := by
  let size := Arm64.pageAlignUp rb.x1.toNat
  rw [show (ctx ∗ regsOwn rb ∗ P ∗ physMem (size - refund) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ P ∗ physMem (size - refund)) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_mmap_fixed_rw_zero halign hnr hprot hflags hoff0 hpg hmin hlen_pos hlim hreg) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x0 } ∗
        ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
        ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size ∗ R) by ac_rfl]
  exact hcont

/-- Commit specialization of `step_sys_mmap_fixed_rw_zero_in_ctx`: transitions an owned
    `PROT_NONE` reservation `protNoneRange rb.x0 size` to RW zero-initialized bytes
    `ptsTo rb.x0 .full (List.replicate size 0#8) ∗ anonRange rb.x0 size`, consuming `physMem size`
    and `0` `vaSlots`. -/
theorem step_sys_mmap_fixed_commit_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hprot : rb.x2 = MMAP_PROT_RW)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON_FIXED)
    (hoff0 : rb.x5 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hmin : MMAP_MIN_ADDR ≤ rb.x0.toNat)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
         ptsTo rb.x0 .full (List.replicate size 0#8) ∗
         anonRange rb.x0 size ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       physMem (Arm64.pageAlignUp rb.x1.toNat) ∗ R) post := by
  have hle64 : Arm64.pageAlignUp rb.x1.toNat ≤ 2 ^ 64 := by
    have : USER_VA_LIMIT = 2 ^ 48 := rfl; omega
  simpa only [Nat.sub_zero] using
    step_sys_mmap_fixed_rw_zero_in_ctx hcode halign hnr hprot hflags hoff0 hpg hmin hlen_pos hlim
      (MunmapRegion.protNone rb.x0 _ hle64) hcont

/-- Snake-case alias of `step_sys_mmap_fixed_protNone_in_ctx`: transitions `MunmapRegion P` to
    `protNoneRange rb.x0 size ∗ anonRange rb.x0 size` under `MAP_FIXED | MAP_PRIVATE | MAP_ANONYMOUS`
    with `PROT_NONE`, refunding `physMem refund` and consuming `0` `vaSlots`. -/
theorem step_sys_mmap_fixed_prot_none_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {refund : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON_FIXED)
    (hoff0 : rb.x5 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hmin : MMAP_MIN_ADDR ≤ rb.x0.toNat)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) refund)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
       protNoneRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗
       anonRange rb.x0 (Arm64.pageAlignUp rb.x1.toNat) ∗ physMem refund ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ P ∗ R) post :=
  step_sys_mmap_fixed_protNone_in_ctx hcode halign hnr hprot hflags hoff0 hpg hmin hlen_pos hlim
    hreg hcont

/-- Decommit specialization of `step_sys_mmap_fixed_prot_none_in_ctx`: transitions an owned RW
    region (`ptsTo`, `ptsToUninit`, `ptsToLazyFree`, or composition) of size `size` to
    `protNoneRange rb.x0 size ∗ anonRange rb.x0 size`, refunding `physMem size`. -/
theorem step_sys_mmap_fixed_decommit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx P R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_MMAP)
    (hprot : rb.x2 = MMAP_PROT_NONE)
    (hflags : rb.x3 = MMAP_FLAGS_PRIVATE_ANON_FIXED)
    (hoff0 : rb.x5 = 0#64)
    (hpg : rb.x0.toNat % PAGE_SIZE = 0)
    (hmin : MMAP_MIN_ADDR ≤ rb.x0.toNat)
    (hlen_pos : 0 < rb.x1.toNat)
    (hlim : rb.x0.toNat + Arm64.pageAlignUp rb.x1.toNat ≤ USER_VA_LIMIT)
    (hreg : MunmapRegion P rb.x0 (Arm64.pageAlignUp rb.x1.toNat) (Arm64.pageAlignUp rb.x1.toNat))
    (hcont :
      let size := Arm64.pageAlignUp rb.x1.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x0 } ∗
         protNoneRange rb.x0 size ∗ anonRange rb.x0 size ∗ physMem size ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ P ∗ R) post :=
  step_sys_mmap_fixed_prot_none_in_ctx hcode halign hnr hprot hflags hoff0 hpg hmin hlen_pos hlim
    hreg hcont

end Reaches

end Carbon
