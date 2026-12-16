/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic.Syscalls

/-!
# Persistent-Code-Context Oracle, VFS, & Vectored I/O Syscall Rules (`ProofLib.Logic.SyscallsFs`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Ergonomic `*_in_ctx` continuation combinators for oracle-backed syscalls
  (`SYS_getrandom`, `SYS_clock_gettime`), descriptor-control/metadata/seek syscalls (`SYS_close`,
  `SYS_ioctl`, `SYS_fcntl`, `SYS_fstat`, `SYS_lseek`), working-directory `SYS_openat`, `.localFile`
  `SYS_read`/`SYS_write`, and vectored `SYS_writev`, unpacking existential query indices and
  allocated descriptor numbers directly into caller continuations.
-/

set_option autoImplicit false

public section

namespace Carbon

open Arm64
open Arm64.Process

namespace Reaches

/-! ## 1. `SYS_close` (`57`) & `SYS_ioctl` (`29`) -/

theorem step_sys_ioctl_file_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dq : Dfrac} {entry : FdEntry}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_IOCTL)
    (hnonneg : (rb.x0.truncate 32).slt 0#32 = false)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hkind : entry.kind = .localFile)
    (hcmd : isTtyOnlyIoctl (rb.x1.truncate 32) = true := by decide +revert)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := -ENOTTY } ∗ fdOwn fd dq entry ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ fdOwn fd dq entry ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd dq entry ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd dq entry) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_ioctl_file halign hnr hnonneg hfd hkind hcmd) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := -ENOTTY } ∗ fdOwn fd dq entry) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := -ENOTTY } ∗ fdOwn fd dq entry ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_close_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {entry : FdEntry}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_CLOSE)
    (hnonneg : (rb.x0.truncate 32).slt 0#32 = false)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hrange : 3 ≤ fd.toNat ∧ fd.toNat < FsState.maxOpenFds)
    (hkind : entry.kind = .localFile ∨ entry.kind = .localDir)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ fdCredit 1 ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ fdOwn fd .full entry ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full entry ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full entry) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_close halign hnr hnonneg hfd hrange hkind) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ fdCredit 1) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ fdCredit 1 ∗ R) by ac_rfl]
  exact hcont

/-! ## 2. `SYS_getrandom` (`278`) & `SYS_clock_gettime` (`113`) -/

theorem step_sys_getrandom_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dq : Dfrac} {o : Oracle} {lb : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_GETRANDOM)
    (hflags_mask : rb.x2.truncate 32 &&& ~~~GRND_KNOWN_MASK = 0#32)
    (hflags_excl :
      rb.x2.truncate 32 &&& (GRND_RANDOM ||| GRND_INSECURE) ≠ (GRND_RANDOM ||| GRND_INSECURE))
    (hcount : rb.x1.toNat ≤ MAX_RW_COUNT)
    (hpos : 0 < rb.x1.toNat := by omega)
    (hcont : ∀ q : Nat, lb ≤ q →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x1 } ∗
         ptsTo rb.x0 .full ((List.range rb.x1.toNat).map (o.getrandom q)) ∗
         oracleOwn dq o ∗ oracleIdxOwn (q + 1) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 rb.x1.toNat ∗ oracleOwn dq o ∗ oracleIdxOwn lb ∗ R)
      post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x0 rb.x1.toNat ∗ oracleOwn dq o ∗ oracleIdxOwn lb ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsToUninit rb.x0 rb.x1.toNat ∗ oracleOwn dq o ∗ oracleIdxOwn lb) ∗ R)
      by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_getrandom_uninit halign hnr hflags_mask hflags_excl hcount hpos) ?_
  refine exists_in_ctx fun q => ?_
  refine pure_in_ctx fun hq => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x1 } ∗
        ptsTo rb.x0 .full ((List.range rb.x1.toNat).map (o.getrandom q)) ∗
        oracleOwn dq o ∗ oracleIdxOwn (q + 1)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := rb.x1 } ∗
        ptsTo rb.x0 .full ((List.range rb.x1.toNat).map (o.getrandom q)) ∗
        oracleOwn dq o ∗ oracleIdxOwn (q + 1) ∗ R) by ac_rfl]
  exact hcont q hq

theorem step_sys_getrandom_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {oldBytes : List (BitVec 8)} {dq : Dfrac} {o : Oracle} {lb : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_GETRANDOM)
    (hflags_mask : rb.x2.truncate 32 &&& ~~~GRND_KNOWN_MASK = 0#32)
    (hflags_excl :
      rb.x2.truncate 32 &&& (GRND_RANDOM ||| GRND_INSECURE) ≠ (GRND_RANDOM ||| GRND_INSECURE))
    (hcount : rb.x1.toNat ≤ MAX_RW_COUNT)
    (hlen : oldBytes.length = rb.x1.toNat)
    (hpos : 0 < rb.x1.toNat := by omega)
    (hcont : ∀ q : Nat, lb ≤ q →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x1 } ∗
         ptsTo rb.x0 .full ((List.range rb.x1.toNat).map (o.getrandom q)) ∗
         oracleOwn dq o ∗ oracleIdxOwn (q + 1) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full oldBytes ∗ oracleOwn dq o ∗ oracleIdxOwn lb ∗ R)
      post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x0 .full oldBytes ∗ oracleOwn dq o ∗ oracleIdxOwn lb ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo rb.x0 .full oldBytes ∗ oracleOwn dq o ∗ oracleIdxOwn lb) ∗ R)
      by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_getrandom halign hnr hflags_mask hflags_excl hcount hlen hpos) ?_
  refine exists_in_ctx fun q => ?_
  refine pure_in_ctx fun hq => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x1 } ∗
        ptsTo rb.x0 .full ((List.range rb.x1.toNat).map (o.getrandom q)) ∗
        oracleOwn dq o ∗ oracleIdxOwn (q + 1)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := rb.x1 } ∗
        ptsTo rb.x0 .full ((List.range rb.x1.toNat).map (o.getrandom q)) ∗
        oracleOwn dq o ∗ oracleIdxOwn (q + 1) ∗ R) by ac_rfl]
  exact hcont q hq

theorem step_sys_getrandom_zero_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_GETRANDOM)
    (hflags_mask : rb.x2.truncate 32 &&& ~~~GRND_KNOWN_MASK = 0#32)
    (hflags_excl :
      rb.x2.truncate 32 &&& (GRND_RANDOM ||| GRND_INSECURE) ≠ (GRND_RANDOM ||| GRND_INSECURE))
    (hcount0 : rb.x1 = 0#64)
    (hva : rb.x0.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode
    (step_sys_getrandom_zero halign hnr hflags_mask hflags_excl hcount0 hva) hcont

theorem step_sys_clock_gettime_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dq : Dfrac} {o : Oracle} {lb : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_CLOCK_GETTIME)
    (hclk : (rb.x0.truncate 32).toNat ≤ 7)
    (hcont : ∀ q : Nat, lb ≤ q →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsTo rb.x1 .full (encodeTimespec (o.clockGettime q)) ∗
         oracleOwn dq o ∗ oracleIdxOwn (q + 1) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x1 16 ∗ oracleOwn dq o ∗ oracleIdxOwn lb ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsToUninit rb.x1 16 ∗ oracleOwn dq o ∗ oracleIdxOwn lb ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsToUninit rb.x1 16 ∗ oracleOwn dq o ∗ oracleIdxOwn lb) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_clock_gettime_uninit halign hnr hclk) ?_
  refine exists_in_ctx fun q => ?_
  refine pure_in_ctx fun hq => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        ptsTo rb.x1 .full (encodeTimespec (o.clockGettime q)) ∗
        oracleOwn dq o ∗ oracleIdxOwn (q + 1)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        ptsTo rb.x1 .full (encodeTimespec (o.clockGettime q)) ∗
        oracleOwn dq o ∗ oracleIdxOwn (q + 1) ∗ R) by ac_rfl]
  exact hcont q hq

theorem step_sys_clock_gettime_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {oldBytes : List (BitVec 8)} {dq : Dfrac} {o : Oracle} {lb : Nat}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_CLOCK_GETTIME)
    (hclk : (rb.x0.truncate 32).toNat ≤ 7)
    (hlen : oldBytes.length = 16)
    (hcont : ∀ q : Nat, lb ≤ q →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
         ptsTo rb.x1 .full (encodeTimespec (o.clockGettime q)) ∗
         oracleOwn dq o ∗ oracleIdxOwn (q + 1) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 .full oldBytes ∗ oracleOwn dq o ∗ oracleIdxOwn lb ∗ R)
      post := by
  rw [show (ctx ∗ regsOwn rb ∗ ptsTo rb.x1 .full oldBytes ∗ oracleOwn dq o ∗ oracleIdxOwn lb ∗ R) =
      (ctx ∗ (regsOwn rb ∗ ptsTo rb.x1 .full oldBytes ∗ oracleOwn dq o ∗ oracleIdxOwn lb) ∗ R)
      by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_clock_gettime halign hnr hclk hlen) ?_
  refine exists_in_ctx fun q => ?_
  refine pure_in_ctx fun hq => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        ptsTo rb.x1 .full (encodeTimespec (o.clockGettime q)) ∗
        oracleOwn dq o ∗ oracleIdxOwn (q + 1)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        ptsTo rb.x1 .full (encodeTimespec (o.clockGettime q)) ∗
        oracleOwn dq o ∗ oracleIdxOwn (q + 1) ∗ R) by ac_rfl]
  exact hcont q hq

/-! ## 3. `SYS_fcntl` (`25`), `SYS_fstat` (`80`), & `SYS_lseek` (`62`) -/

theorem step_sys_fcntl_getfd_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dq : Dfrac} {desc : FdEntry}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_FCNTL)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat)
    (hfd_lt : fd.toNat < 2 ^ 31)
    (hcmd : rb.x1.truncate 32 = F_GETFD_W32)
    (hkind : desc.kind = .localFile ∨ desc.kind = .localDir)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := if desc.cloexec then 1#64 else 0#64 } ∗
       fdOwn fd dq desc ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ fdOwn fd dq desc ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd dq desc ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd dq desc) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_fcntl_getfd halign hnr hfd hfd_pos hfd_lt hcmd hkind) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := if desc.cloexec then 1#64 else 0#64 } ∗ fdOwn fd dq desc) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := if desc.cloexec then 1#64 else 0#64 } ∗ fdOwn fd dq desc ∗ R)
      by ac_rfl]
  exact hcont

theorem step_sys_fcntl_setfd_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {desc : FdEntry}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_FCNTL)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat)
    (hfd_lt : fd.toNat < 2 ^ 31)
    (hcmd : rb.x1.truncate 32 = F_SETFD_W32)
    (hkind : desc.kind = .localFile ∨ desc.kind = .localDir)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
       fdOwn fd .full { desc with cloexec := (rb.x2 &&& 1#64) != 0#64 } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_fcntl_setfd halign hnr hfd hfd_pos hfd_lt hcmd hkind) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗
        fdOwn fd .full { desc with cloexec := (rb.x2 &&& 1#64) != 0#64 }) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗
        fdOwn fd .full { desc with cloexec := (rb.x2 &&& 1#64) != 0#64 } ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_fcntl_neg_ebadf_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_FCNTL)
    (hneg : (rb.x0.truncate 32).slt 0#32 = true)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := -EBADF } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode (step_sys_fcntl_neg_ebadf halign hnr hneg) hcont

theorem step_sys_fstat_file_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dqFd dqFs : Dfrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_FSTAT)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat)
    (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile ∨ desc.kind = .localDir)
    (hcont :
      let entry :=
        if desc.kind == .localDir then FsEntry.dir
        else (({ entries := entries } : FsState).files desc.path).getD (.file [])
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
         ptsTo rb.x1 .full (encodeLinuxStat entry) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
       ptsToUninit rb.x1 128 ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
        ptsToUninit rb.x1 128 ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
        ptsToUninit rb.x1 128) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_fstat_file_uninit halign hnr hfd hfd_pos hfd_lt hkind) ?_
  let entry :=
    if desc.kind == .localDir then FsEntry.dir
    else (({ entries := entries } : FsState).files desc.path).getD (.file [])
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
      ptsTo rb.x1 .full (encodeLinuxStat entry)) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 .full (encodeLinuxStat entry)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 .full (encodeLinuxStat entry) ∗ R)
      by ac_rfl]
  exact hcont

theorem step_sys_fstat_file_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dqFd dqFs : Dfrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {oldBytes : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_FSTAT)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat)
    (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile ∨ desc.kind = .localDir)
    (hlen : oldBytes.length = 128)
    (hcont :
      let entry :=
        if desc.kind == .localDir then FsEntry.dir
        else (({ entries := entries } : FsState).files desc.path).getD (.file [])
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
         ptsTo rb.x1 .full (encodeLinuxStat entry) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
       ptsTo rb.x1 .full oldBytes ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 .full oldBytes ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 .full oldBytes) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode (step_sys_fstat_file halign hnr hfd hfd_pos hfd_lt hkind hlen) ?_
  let entry :=
    if desc.kind == .localDir then FsEntry.dir
    else (({ entries := entries } : FsState).files desc.path).getD (.file [])
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
      ptsTo rb.x1 .full (encodeLinuxStat entry)) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := 0#64 } ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 .full (encodeLinuxStat entry)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := 0#64 } ∗ fdOwn fd dqFd desc ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 .full (encodeLinuxStat entry) ∗ R)
      by ac_rfl]
  exact hcont

theorem step_sys_fstat_neg_ebadf_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_FSTAT)
    (hneg : (rb.x0.truncate 32).slt 0#32 = true)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := -EBADF } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode (step_sys_fstat_neg_ebadf halign hnr hneg) hcont

theorem step_sys_lseek_set_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {desc : FdEntry} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_LSEEK)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat)
    (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile)
    (hwhence : rb.x2.truncate 32 = SEEK_SET_W32)
    (hoff : rb.x1.toNat < FS_SAFE_MAX_FILESIZE)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 rb.x1.toNat } ∗
       fdOwn fd .full { desc with offset := rb.x1.toNat } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_lseek_set halign hnr hfd hfd_pos hfd_lt hkind hwhence hoff) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 rb.x1.toNat } ∗
        fdOwn fd .full { desc with offset := rb.x1.toNat }) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 rb.x1.toNat } ∗
        fdOwn fd .full { desc with offset := rb.x1.toNat } ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_lseek_cur_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {desc : FdEntry} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_LSEEK)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat)
    (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile)
    (hwhence : rb.x2.truncate 32 = SEEK_CUR_W32)
    (hnew_nonneg : 0 ≤ (desc.offset : Int) + rb.x1.toInt)
    (hnew_lt : (desc.offset : Int) + rb.x1.toInt < (FS_SAFE_MAX_FILESIZE : Int))
    (hcont :
      let newPos := ((desc.offset : Int) + rb.x1.toInt).toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 newPos } ∗
         fdOwn fd .full { desc with offset := newPos } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_lseek_cur halign hnr hfd hfd_pos hfd_lt hkind hwhence hnew_nonneg hnew_lt) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 ((desc.offset : Int) + rb.x1.toInt).toNat } ∗
        fdOwn fd .full { desc with offset := ((desc.offset : Int) + rb.x1.toInt).toNat }) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 ((desc.offset : Int) + rb.x1.toInt).toNat } ∗
        fdOwn fd .full { desc with offset := ((desc.offset : Int) + rb.x1.toInt).toNat } ∗ R)
      by ac_rfl]
  exact hcont

theorem step_sys_lseek_file_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dqFs : Dfrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {base : Nat} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_LSEEK)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat)
    (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile)
    (hbase : lseekBaseOffset entries desc (rb.x2.truncate 32) = some base)
    (hnew_nonneg : 0 ≤ (base : Int) + rb.x1.toInt)
    (hnew_lt : (base : Int) + rb.x1.toInt < (FS_SAFE_MAX_FILESIZE : Int))
    (hcont :
      let newPos := ((base : Int) + rb.x1.toInt).toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 newPos } ∗
         fdOwn fd .full { desc with offset := newPos } ∗
         fsEntries dqFs entries ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_lseek_file halign hnr hfd hfd_pos hfd_lt hkind hbase hnew_nonneg hnew_lt) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 ((base : Int) + rb.x1.toInt).toNat } ∗
        fdOwn fd .full { desc with offset := ((base : Int) + rb.x1.toInt).toNat } ∗
        fsEntries dqFs entries) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 ((base : Int) + rb.x1.toInt).toNat } ∗
        fdOwn fd .full { desc with offset := ((base : Int) + rb.x1.toInt).toNat } ∗
        fsEntries dqFs entries ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_lseek_end_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dqFs : Dfrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_LSEEK)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_pos : 0 < fd.toNat)
    (hfd_lt : fd.toNat < 2 ^ 31)
    (hkind : desc.kind = .localFile)
    (hwhence : rb.x2.truncate 32 = SEEK_END_W32)
    (hnew_nonneg :
      0 ≤ ((({ entries := entries } : FsState).fileBytes desc.path).length : Int) + rb.x1.toInt)
    (hnew_lt :
      ((({ entries := entries } : FsState).fileBytes desc.path).length : Int) + rb.x1.toInt <
        (FS_SAFE_MAX_FILESIZE : Int))
    (hcont :
      let fileLen := (({ entries := entries } : FsState).fileBytes desc.path).length
      let newPos := ((fileLen : Int) + rb.x1.toInt).toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 newPos } ∗
         fdOwn fd .full { desc with offset := newPos } ∗
         fsEntries dqFs entries ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_lseek_end halign hnr hfd hfd_pos hfd_lt hkind hwhence hnew_nonneg hnew_lt) ?_
  let fileLen := (({ entries := entries } : FsState).fileBytes desc.path).length
  let newPos := ((fileLen : Int) + rb.x1.toInt).toNat
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 newPos } ∗
      fdOwn fd .full { desc with offset := newPos } ∗
      fsEntries dqFs entries) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 newPos } ∗
        fdOwn fd .full { desc with offset := newPos } ∗
        fsEntries dqFs entries) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 newPos } ∗
        fdOwn fd .full { desc with offset := newPos } ∗
        fsEntries dqFs entries ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_lseek_neg_ebadf_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_LSEEK)
    (hneg : (rb.x0.truncate 32).slt 0#32 = true)
    (hcont : Reaches onExit (pc + 4#64) (ctx ∗ regsOwn { rb with x0 := -EBADF } ∗ R) post) :
    Reaches onExit pc (ctx ∗ regsOwn rb ∗ R) post :=
  step_code_in_ctx hcode (step_sys_lseek_neg_ebadf halign hnr hneg) hcont

/-! ## 4. `SYS_openat` (`56`), `.localFile` `read`/`write`, & `SYS_writev` (`66`) -/

theorem step_sys_openat_rdonly_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dqFs dqPath : Dfrac}
    {entries : FsPath → Option FsEntry} {pathBytes content : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_OPENAT)
    (hdfd : rb.x0.truncate 32 = AT_FDCWD_W32)
    (hflags : rb.x2.truncate 32 &&& ~~~OPEN_AUX_MASK = 0#32)
    (hnul : 0#8 ∉ pathBytes)
    (hplen : pathBytes.length < PATH_MAX)
    (hpath : ValidRelFilePath (cStringOfBytes pathBytes))
    (hfile : entries (normalizePath (cStringOfBytes pathBytes)) = some (.file content))
    (hanc : ancestorWalkErrno? { entries := entries } (cStringOfBytes pathBytes) = none := by rfl)
    (hcont : ∀ fd : Nat, 3 ≤ fd → fd < FsState.maxOpenFds →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 fd } ∗
         fdOwn (BitVec.ofNat 64 fd) .full
           { path := cStringOfBytes pathBytes, accMode := .rdonly, append := false,
             cloexec := (rb.x2.truncate 32 &&& O_CLOEXEC_W32) != 0#32, offset := 0 } ∗
         fsEntries dqFs entries ∗
         ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
       ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8])) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_openat_rdonly halign hnr hdfd hflags hnul hplen hpath hfile hanc) ?_
  refine exists_in_ctx fun fd => ?_
  refine pure_in_ctx fun ⟨h3, hlt⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 fd } ∗
        fdOwn (BitVec.ofNat 64 fd) .full
          { path := cStringOfBytes pathBytes, accMode := .rdonly, append := false,
            cloexec := (rb.x2.truncate 32 &&& O_CLOEXEC_W32) != 0#32, offset := 0 } ∗
        fsEntries dqFs entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8])) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 fd } ∗
        fdOwn (BitVec.ofNat 64 fd) .full
          { path := cStringOfBytes pathBytes, accMode := .rdonly, append := false,
            cloexec := (rb.x2.truncate 32 &&& O_CLOEXEC_W32) != 0#32, offset := 0 } ∗
        fsEntries dqFs entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) by ac_rfl]
  exact hcont fd h3 hlt

theorem step_sys_openat_enoent_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dqFs dqPath : Dfrac}
    {entries : FsPath → Option FsEntry} {pathBytes : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_OPENAT)
    (hdfd : rb.x0.truncate 32 = AT_FDCWD_W32)
    (hflags_ok : checkOpenFlags (rb.x2.truncate 32) = none)
    (hnocreat : rb.x2.truncate 32 &&& O_CREAT_W32 = 0#32)
    (hnul : 0#8 ∉ pathBytes)
    (hplen : pathBytes.length < PATH_MAX)
    (hpath : ValidRelFilePath (cStringOfBytes pathBytes))
    (hmiss : entries (normalizePath (cStringOfBytes pathBytes)) = none)
    (hanc : ancestorWalkErrno? { entries := entries } (cStringOfBytes pathBytes) = none := by rfl)
    (hcont : Reaches onExit (pc + 4#64)
      (ctx ∗ regsOwn { rb with x0 := -ENOENT } ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
       ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
       ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8])) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_openat_enoent halign hnr hdfd hflags_ok hnocreat hnul hplen hpath hmiss hanc) ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := -ENOENT } ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8])) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := -ENOENT } ∗ fdCredit 1 ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_openat_wronly_creat_trunc_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dqPath : Dfrac}
    {entries : FsPath → Option FsEntry} {pathBytes : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_OPENAT)
    (hdfd : rb.x0.truncate 32 = AT_FDCWD_W32)
    (hflags : rb.x2.truncate 32 &&& ~~~OPEN_AUX_MASK = OPEN_WRONLY_CREAT_TRUNC_BASE)
    (hnul : 0#8 ∉ pathBytes)
    (hplen : pathBytes.length < PATH_MAX)
    (hpath : ValidRelFilePath (cStringOfBytes pathBytes))
    (hnotdir : entries (normalizePath (cStringOfBytes pathBytes)) ≠ some .dir)
    (hanc : ancestorWalkErrno? { entries := entries } (cStringOfBytes pathBytes) = none := by rfl)
    (hmode : rb.x3.truncate 32 &&& O_CREAT_OWNER_RW_MASK = O_CREAT_OWNER_RW_MASK := by decide +revert)
    (hcont : ∀ fd : Nat, 3 ≤ fd → fd < FsState.maxOpenFds →
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 fd } ∗
         fdOwn (BitVec.ofNat 64 fd) .full
           { path := cStringOfBytes pathBytes, accMode := .wronly, append := false,
             cloexec := (rb.x2.truncate 32 &&& O_CLOEXEC_W32) != 0#32, offset := 0 } ∗
         fsEntries .full
           (updateFsEntries entries (normalizePath (cStringOfBytes pathBytes)) (some (.file []))) ∗
         ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdCredit 1 ∗ fsEntries .full entries ∗
       ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdCredit 1 ∗ fsEntries .full entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdCredit 1 ∗ fsEntries .full entries ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8])) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_openat_wronly_creat_trunc halign hnr hdfd hflags hnul hplen hpath hnotdir hanc hmode)
    ?_
  refine exists_in_ctx fun fd => ?_
  refine pure_in_ctx fun ⟨h3, hlt⟩ => ?_
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 fd } ∗
        fdOwn (BitVec.ofNat 64 fd) .full
          { path := cStringOfBytes pathBytes, accMode := .wronly, append := false,
            cloexec := (rb.x2.truncate 32 &&& O_CLOEXEC_W32) != 0#32, offset := 0 } ∗
        fsEntries .full
          (updateFsEntries entries (normalizePath (cStringOfBytes pathBytes)) (some (.file []))) ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8])) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 fd } ∗
        fdOwn (BitVec.ofNat 64 fd) .full
          { path := cStringOfBytes pathBytes, accMode := .wronly, append := false,
            cloexec := (rb.x2.truncate 32 &&& O_CLOEXEC_W32) != 0#32, offset := 0 } ∗
        fsEntries .full
          (updateFsEntries entries (normalizePath (cStringOfBytes pathBytes)) (some (.file []))) ∗
        ptsTo rb.x1 dqPath (pathBytes ++ [0#8]) ∗ R) by ac_rfl]
  exact hcont fd h3 hlt

theorem step_sys_read_file_uninit_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dqFs : Dfrac}
    {desc : FdEntry} {entries : FsPath → Option FsEntry} {content : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_READ)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat)
    (hfd_lt : fd.toNat < FsState.maxOpenFds)
    (hkind : desc.kind = .localFile)
    (hreadable : desc.accMode.canRead = true)
    (hpath : (normalizePath desc.path).isEmpty = false)
    (hfile : entries (normalizePath desc.path) = some (.file content))
    (hlfs : desc.offset + rb.x2.toNat ≤ MAX_LFS_FILESIZE := by omega)
    (hmax : rb.x2.toNat ≤ MAX_RW_COUNT := by omega)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let chunk := (content.drop desc.offset).take rb.x2.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
         fdOwn fd .full { desc with offset := desc.offset + chunk.length } ∗
         fsEntries dqFs entries ∗
         ptsTo rb.x1 .full chunk ∗
         ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗
       ptsToUninit rb.x1 rb.x2.toNat ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗
        ptsToUninit rb.x1 rb.x2.toNat ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗
        ptsToUninit rb.x1 rb.x2.toNat) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_read_file_uninit halign hnr hfd hfd_3 hfd_lt hkind hreadable hpath hfile
      hlfs hmax hzero) ?_
  let chunk := (content.drop desc.offset).take rb.x2.toNat
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
      fdOwn fd .full { desc with offset := desc.offset + chunk.length } ∗
      fsEntries dqFs entries ∗
      ptsTo rb.x1 .full chunk ∗
      ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
        fdOwn fd .full { desc with offset := desc.offset + chunk.length } ∗
        fsEntries dqFs entries ∗
        ptsTo rb.x1 .full chunk ∗
        ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
        fdOwn fd .full { desc with offset := desc.offset + chunk.length } ∗
        fsEntries dqFs entries ∗
        ptsTo rb.x1 .full chunk ∗
        ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) ∗ R)
      by ac_rfl]
  exact hcont

theorem step_sys_read_file_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dqFs : Dfrac}
    {desc : FdEntry} {entries : FsPath → Option FsEntry} {content oldBuf : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_READ)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat)
    (hfd_lt : fd.toNat < FsState.maxOpenFds)
    (hkind : desc.kind = .localFile)
    (hreadable : desc.accMode.canRead = true)
    (hpath : (normalizePath desc.path).isEmpty = false)
    (hfile : entries (normalizePath desc.path) = some (.file content))
    (hlen : oldBuf.length = rb.x2.toNat)
    (hlfs : desc.offset + rb.x2.toNat ≤ MAX_LFS_FILESIZE := by omega)
    (hmax : rb.x2.toNat ≤ MAX_RW_COUNT := by omega)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let chunk := (content.drop desc.offset).take rb.x2.toNat
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
         fdOwn fd .full { desc with offset := desc.offset + chunk.length } ∗
         fsEntries dqFs entries ∗
         ptsTo rb.x1 .full chunk ∗
         ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗
       ptsTo rb.x1 .full oldBuf ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 .full oldBuf ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries dqFs entries ∗
        ptsTo rb.x1 .full oldBuf) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_read_file halign hnr hfd hfd_3 hfd_lt hkind hreadable hpath hfile hlen
      hlfs hmax hzero) ?_
  let chunk := (content.drop desc.offset).take rb.x2.toNat
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
      fdOwn fd .full { desc with offset := desc.offset + chunk.length } ∗
      fsEntries dqFs entries ∗
      ptsTo rb.x1 .full chunk ∗
      ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
        fdOwn fd .full { desc with offset := desc.offset + chunk.length } ∗
        fsEntries dqFs entries ∗
        ptsTo rb.x1 .full chunk ∗
        ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 chunk.length } ∗
        fdOwn fd .full { desc with offset := desc.offset + chunk.length } ∗
        fsEntries dqFs entries ∗
        ptsTo rb.x1 .full chunk ∗
        ptsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length) ∗ R)
      by ac_rfl]
  exact hcont

theorem step_sys_write_file_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dqBuf : Dfrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {content writeBytes : List (BitVec 8)}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_WRITE)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat)
    (hfd_lt : fd.toNat < FsState.maxOpenFds)
    (hkind : desc.kind = .localFile)
    (hwritable : desc.accMode.canWrite = true)
    (happend : desc.append = false)
    (hpath : (normalizePath desc.path).isEmpty = false)
    (hfile : entries (normalizePath desc.path) = some (.file content))
    (hlen : writeBytes.length = rb.x2.toNat)
    (hsafe : desc.offset + writeBytes.length ≤ FS_SAFE_MAX_FILESIZE := by omega)
    (hmax : writeBytes.length ≤ MAX_RW_COUNT := by omega)
    (hzero : writeBytes = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega)
    (hcont :
      let normPath := normalizePath desc.path
      let newContent := spliceFileWrite content desc.offset writeBytes
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := rb.x2 } ∗
         fdOwn fd .full { desc with offset := desc.offset + writeBytes.length } ∗
         fsEntries .full (updateFsEntries entries normPath (some (.file newContent))) ∗
         ptsTo rb.x1 dqBuf writeBytes ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries .full entries ∗
       ptsTo rb.x1 dqBuf writeBytes ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries .full entries ∗
        ptsTo rb.x1 dqBuf writeBytes ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries .full entries ∗
        ptsTo rb.x1 dqBuf writeBytes) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_write_file halign hnr hfd hfd_3 hfd_lt hkind hwritable happend hpath hfile hlen
      hsafe hmax hzero)
    ?_
  let normPath := normalizePath desc.path
  let newContent := spliceFileWrite content desc.offset writeBytes
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := rb.x2 } ∗
      fdOwn fd .full { desc with offset := desc.offset + writeBytes.length } ∗
      fsEntries .full (updateFsEntries entries normPath (some (.file newContent))) ∗
      ptsTo rb.x1 dqBuf writeBytes) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := rb.x2 } ∗
        fdOwn fd .full { desc with offset := desc.offset + writeBytes.length } ∗
        fsEntries .full (updateFsEntries entries normPath (some (.file newContent))) ∗
        ptsTo rb.x1 dqBuf writeBytes) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := rb.x2 } ∗
        fdOwn fd .full { desc with offset := desc.offset + writeBytes.length } ∗
        fsEntries .full (updateFsEntries entries normPath (some (.file newContent))) ∗
        ptsTo rb.x1 dqBuf writeBytes ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_writev_stdout_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dqFd dqIov : Dfrac} {desc : FdEntry}
    {outBytes : List (BitVec 8)} {segs : List (BitVec 64 × List (BitVec 8))} {Pbufs : SepProp}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_WRITEV)
    (hfd : rb.x0.truncate 32 = 1#32)
    (hiovcnt : (rb.x2.truncate 32).toNat = segs.length)
    (hmax_iov : segs.length ≤ UIO_MAXIOV)
    (hvec_va : segs ≠ [] → rb.x1.toNat + 16 * segs.length ≤ USER_VA_LIMIT)
    (htotal : (concatIovecBytes segs).length ≤ MAX_RW_COUNT)
    (hbufs : IovecReadable Pbufs segs)
    (hdesc : desc.kind ≠ .localFile ∨ desc.offset + (concatIovecBytes segs).length ≤ MAX_LFS_FILESIZE := by decide)
    (hcont :
      let written := concatIovecBytes segs
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
         fdOwn 1#64 dqFd desc ∗ stdoutStream (outBytes ++ written) ∗
         ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn 1#64 dqFd desc ∗ stdoutStream outBytes ∗
       ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn 1#64 dqFd desc ∗ stdoutStream outBytes ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn 1#64 dqFd desc ∗ stdoutStream outBytes ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_writev_stdout halign hnr hfd hiovcnt hmax_iov hvec_va htotal hbufs hdesc) ?_
  let written := concatIovecBytes segs
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
      fdOwn 1#64 dqFd desc ∗ stdoutStream (outBytes ++ written) ∗
      ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
        fdOwn 1#64 dqFd desc ∗ stdoutStream (outBytes ++ written) ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
        fdOwn 1#64 dqFd desc ∗ stdoutStream (outBytes ++ written) ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_writev_stderr_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {dqFd dqIov : Dfrac} {desc : FdEntry}
    {errBytes : List (BitVec 8)} {segs : List (BitVec 64 × List (BitVec 8))} {Pbufs : SepProp}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_WRITEV)
    (hfd : rb.x0.truncate 32 = 2#32)
    (hiovcnt : (rb.x2.truncate 32).toNat = segs.length)
    (hmax_iov : segs.length ≤ UIO_MAXIOV)
    (hvec_va : segs ≠ [] → rb.x1.toNat + 16 * segs.length ≤ USER_VA_LIMIT)
    (htotal : (concatIovecBytes segs).length ≤ MAX_RW_COUNT)
    (hbufs : IovecReadable Pbufs segs)
    (hdesc : desc.kind ≠ .localFile ∨ desc.offset + (concatIovecBytes segs).length ≤ MAX_LFS_FILESIZE := by decide)
    (hcont :
      let written := concatIovecBytes segs
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
         fdOwn 2#64 dqFd desc ∗ stderrStream (errBytes ++ written) ∗
         ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn 2#64 dqFd desc ∗ stderrStream errBytes ∗
       ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn 2#64 dqFd desc ∗ stderrStream errBytes ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn 2#64 dqFd desc ∗ stderrStream errBytes ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_writev_stderr halign hnr hfd hiovcnt hmax_iov hvec_va htotal hbufs hdesc) ?_
  let written := concatIovecBytes segs
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
      fdOwn 2#64 dqFd desc ∗ stderrStream (errBytes ++ written) ∗
      ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
        fdOwn 2#64 dqFd desc ∗ stderrStream (errBytes ++ written) ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
        fdOwn 2#64 dqFd desc ∗ stderrStream (errBytes ++ written) ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) by ac_rfl]
  exact hcont

theorem step_sys_writev_file_in_ctx {onExit : ProcessOutcome → Prop} {pc : BitVec 64}
    {ctx R : SepProp} [SepPersistent ctx]
    {rb : MachineRegs} {fd : BitVec 64} {dqIov : Dfrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {content : List (BitVec 8)}
    {segs : List (BitVec 64 × List (BitVec 8))} {Pbufs : SepProp}
    {post : BitVec 64 → SepProp}
    (hcode : ctx ⊢ codeAt pc (leBytes32 svc0InstrWord))
    (halign : pc.toNat % 4 = 0)
    (hnr : rb.x8 = SYS_WRITEV)
    (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat)
    (hfd_lt : fd.toNat < FsState.maxOpenFds)
    (hkind : desc.kind = .localFile)
    (hwritable : desc.accMode.canWrite = true)
    (happend : desc.append = false)
    (hpath : (normalizePath desc.path).isEmpty = false)
    (hfile : entries (normalizePath desc.path) = some (.file content))
    (hiovcnt : (rb.x2.truncate 32).toNat = segs.length)
    (hmax_iov : segs.length ≤ UIO_MAXIOV)
    (hvec_va : segs ≠ [] → rb.x1.toNat + 16 * segs.length ≤ USER_VA_LIMIT)
    (htotal : (concatIovecBytes segs).length ≤ MAX_RW_COUNT)
    (hsafe : desc.offset + (concatIovecBytes segs).length ≤ FS_SAFE_MAX_FILESIZE)
    (hbufs : IovecReadable Pbufs segs)
    (hcont :
      let written := concatIovecBytes segs
      let normPath := normalizePath desc.path
      let newContent := spliceFileWrite content desc.offset written
      Reaches onExit (pc + 4#64)
        (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
         fdOwn fd .full { desc with offset := desc.offset + written.length } ∗
         fsEntries .full (updateFsEntries entries normPath (some (.file newContent))) ∗
         ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) post) :
    Reaches onExit pc
      (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries .full entries ∗
       ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) post := by
  rw [show (ctx ∗ regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries .full entries ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) =
      (ctx ∗ (regsOwn rb ∗ fdOwn fd .full desc ∗ fsEntries .full entries ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) by ac_rfl]
  refine step_code_in_ctx hcode
    (step_sys_writev_file halign hnr hfd hfd_3 hfd_lt hkind hwritable happend hpath hfile
      hiovcnt hmax_iov hvec_va htotal hsafe hbufs) ?_
  let written := concatIovecBytes segs
  let normPath := normalizePath desc.path
  let newContent := spliceFileWrite content desc.offset written
  change Reaches onExit (pc + 4#64)
    (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
      fdOwn fd .full { desc with offset := desc.offset + written.length } ∗
      fsEntries .full (updateFsEntries entries normPath (some (.file newContent))) ∗
      ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) post
  rw [show (ctx ∗ (regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
        fdOwn fd .full { desc with offset := desc.offset + written.length } ∗
        fsEntries .full (updateFsEntries entries normPath (some (.file newContent))) ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs) ∗ R) =
      (ctx ∗ regsOwn { rb with x0 := BitVec.ofNat 64 written.length } ∗
        fdOwn fd .full { desc with offset := desc.offset + written.length } ∗
        fsEntries .full (updateFsEntries entries normPath (some (.file newContent))) ∗
        ptsTo rb.x1 dqIov (encodeIovecs segs) ∗ Pbufs ∗ R) by ac_rfl]
  exact hcont

end Reaches

end Carbon
