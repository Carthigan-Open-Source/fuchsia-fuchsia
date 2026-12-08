/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Process
public import ProofLib.Pure.Bytes

/-!
# Pure Syscall Payload & Page-Alignment Helpers (`ProofLib.Core.SyscallDefs`)

- **Layer / Role**: Untrusted pure helper library (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Pure byte-buffer transformations, validity predicates, and `pageAlignUp` arithmetic
  lemmas shared between `ProofLib.Core.ModelSyscalls` and public `ProofLib.Logic.Syscalls`.
-/

set_option autoImplicit false

@[expose] public section

namespace Arm64

/-- Compatibility alias for `Arm64.SIGABRT_MASK` (`sigmask(SIGABRT) = 1 << 5 = 0x20#64`). -/
abbrev SIGABRT_BIT : BitVec 64 := SIGABRT_MASK

end Arm64

namespace Carbon

open Arm64

/-! ## 1. `SYS_ppoll` Standard-Descriptor Payload Helpers -/

/-- Clear the 2-byte `revents` field (`+6..+8`) to `0#16` in each 8-byte `struct pollfd` entry of
    `bs`, matching `evalPpollEntries` on open `.stdio` / `.localFile` descriptors `{0, 1, 2}`. -/
def ppollClearRevents : List (BitVec 8) → List (BitVec 8)
  | b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: _ :: _ :: rest =>
    b0 :: b1 :: b2 :: b3 :: b4 :: b5 :: 0#8 :: 0#8 :: ppollClearRevents rest
  | bs => bs

@[simp] theorem length_ppollClearRevents (bs : List (BitVec 8)) :
    (ppollClearRevents bs).length = bs.length := by
  induction bs using ppollClearRevents.induct with
  | case1 b0 b1 b2 b3 b4 b5 b6 b7 rest ih =>
    simp [ppollClearRevents, ih]
  | case2 bs _ =>
    simp [ppollClearRevents]

/-- Validity of an `nfds`-entry `struct pollfd` buffer probing standard descriptors `{0, 1, 2}`
    with `events = 0`. -/
def ValidPpollStdioBuf (nfds : Nat) (bs : List (BitVec 8)) : Prop :=
  bs.length = nfds * 8 ∧
  ∀ i < nfds,
    (word32OfBytesLE bs (i * 8) = 0#32 ∨
     word32OfBytesLE bs (i * 8) = 1#32 ∨
     word32OfBytesLE bs (i * 8) = 2#32) ∧
    word16OfBytesLE bs (i * 8 + 4) = 0#16

/-! ## 2. `SYS_rt_sigaction` & `SYS_sigaltstack` Payload Helpers -/

@[simp] theorem length_sigAction_toBytes (sa : SigAction) :
    (SigAction.toBytes sa).length = 32 := by
  simp [SigAction.toBytes, leBytes64]

@[simp] theorem length_sigAltStack_toBytes (sas : SigAltStack) (sp : BitVec 64) :
    (sas.toBytes sp).length = 24 := by
  simp [SigAltStack.toBytes, leBytes64, leBytes32]

/-- Validity of a changeable `rt_sigaction` update (`1 ≤ signum ≤ 64`, not `SIGKILL`/`SIGSTOP`,
    and handler in `{SIG_DFL, SIG_IGN}` unless `signum ∈ {SIGSEGV, SIGBUS}`). -/
def ValidRtSigactionSet (signum : BitVec 32) (actBs : List (BitVec 8)) : Prop :=
  actBs.length = 32 ∧
  signum.sle 0#32 = false ∧
  signum.toNat ≤ 64 ∧
  signum ≠ LINUX_SIGKILL ∧
  signum ≠ LINUX_SIGSTOP ∧
  (word64OfBytesLE actBs 0 = SIG_DFL ∨
   word64OfBytesLE actBs 0 = SIG_IGN ∨
   signum = LINUX_SIGSEGV ∨
   signum = LINUX_SIGBUS)

/-- Update recorded kernel signal dispositions `acts` at `sig` with `newAct` (matching `CpuState.setSigAction`). -/
def updateSigActions (acts : BitVec 32 → SigAction) (sig : BitVec 32) (newAct : SigAction) :
    BitVec 32 → SigAction :=
  fun k => if k == sig then newAct else acts k

@[simp] theorem updateSigActions_self (acts : BitVec 32 → SigAction) (sig : BitVec 32)
    (newAct : SigAction) :
    updateSigActions acts sig newAct sig = newAct := by
  simp [updateSigActions]

@[simp] theorem updateSigActions_ne (acts : BitVec 32 → SigAction) {sig k : BitVec 32}
    (newAct : SigAction) (hne : k ≠ sig) :
    updateSigActions acts sig newAct k = acts k := by
  simp [updateSigActions, beq_false_of_ne hne]

/-- Kernel `SigAction` recorded by `execRtSigaction` from a 32-byte `struct k_sigaction` buffer `actBs`. -/
def evalRtSigactionUpdate (actBs : List (BitVec 8)) : SigAction :=
  { handler  := word64OfBytesLE actBs 0
    flags    := word64OfBytesLE actBs 8 &&& UAPI_SA_FLAGS
    restorer := word64OfBytesLE actBs 16
    mask     := word64OfBytesLE actBs 24 &&& ~~~SIG_UNBLOCKABLE_MASK }

/-- Updated `sigPending` bitmask recorded by `execRtSigaction` for a valid non-null 32-byte
    `struct k_sigaction` buffer `actBs` at `signum`: clears `SIGABRT_MASK` when installing
    `SIG_IGN` on `SIGABRT`. -/
def evalRtSigactionPending (signum : BitVec 32) (pend : BitVec 64) (actBs : List (BitVec 8)) :
    BitVec 64 :=
  if signum == LINUX_SIGABRT && word64OfBytesLE actBs 0 == SIG_IGN then
    pend &&& ~~~SIGABRT_MASK
  else
    pend

@[simp] theorem evalRtSigactionPending_zero (signum : BitVec 32) (actBs : List (BitVec 8)) :
    evalRtSigactionPending signum 0#64 actBs = 0#64 := by
  unfold evalRtSigactionPending
  split <;> simp

theorem evalRtSigactionPending_eq_of_no_abrt_ign {signum : BitVec 32} {pend : BitVec 64}
    {actBs : List (BitVec 8)}
    (_hsig_pos : signum.sle 0#32 = false)
    (_hsig_le : signum.toNat ≤ 64)
    (_hpend : pend &&& ~~~SIGABRT_BIT = 0#64)
    (hnoflush : signum ≠ LINUX_SIGABRT ∨ word64OfBytesLE actBs 0 ≠ SIG_IGN) :
    evalRtSigactionPending signum pend actBs = pend := by
  unfold evalRtSigactionPending
  rcases hnoflush with hne_abrt | hne_ign
  · simp [beq_eq_false_iff_ne.mpr hne_abrt]
  · simp [beq_eq_false_iff_ne.mpr hne_ign]

/-- Validity of `how` (`SIG_BLOCK = 0`, `SIG_UNBLOCK = 1`, `SIG_SETMASK = 2`) in `rt_sigprocmask`. -/
def ValidRtSigprocmaskHow (how : BitVec 32) : Prop :=
  how = 0#32 ∨ how = 1#32 ∨ how = 2#32

/-- Updated `sigMask` recorded by `execRtSigprocmask` for a valid non-null 8-byte `sigset_t`
    buffer `setBs` under `how ∈ {0 (SIG_BLOCK), 1 (SIG_UNBLOCK), 2 (SIG_SETMASK)}`. -/
def evalRtSigprocmaskUpdate (how : BitVec 32) (mask : BitVec 64) (setBs : List (BitVec 8)) :
    BitVec 64 :=
  let m := word64OfBytesLE setBs 0
  (if how == 0#32 then mask ||| m
   else if how == 1#32 then mask &&& ~~~m
   else m) &&& ~~~SIG_UNBLOCKABLE_MASK

@[simp] theorem evalRtSigprocmaskUpdate_block (mask : BitVec 64) (setBs : List (BitVec 8)) :
    evalRtSigprocmaskUpdate 0#32 mask setBs =
      (mask ||| word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK := rfl

@[simp] theorem evalRtSigprocmaskUpdate_unblock (mask : BitVec 64) (setBs : List (BitVec 8)) :
    evalRtSigprocmaskUpdate 1#32 mask setBs =
      (mask &&& ~~~word64OfBytesLE setBs 0) &&& ~~~SIG_UNBLOCKABLE_MASK := rfl

@[simp] theorem evalRtSigprocmaskUpdate_setmask (mask : BitVec 64) (setBs : List (BitVec 8)) :
    evalRtSigprocmaskUpdate 2#32 mask setBs =
      word64OfBytesLE setBs 0 &&& ~~~SIG_UNBLOCKABLE_MASK := rfl

/-- Updated `SigAltStack` recorded by `execSigaltstack` for a valid non-null 24-byte `ussBs`. -/
def evalSigAltStackUpdate (ussBs : List (BitVec 8)) : SigAltStack :=
  let ssSp    := word64OfBytesLE ussBs 0
  let ssFlags := word32OfBytesLE ussBs 8
  let ssSize  := word64OfBytesLE ussBs 16
  if (ssFlags &&& ~~~SS_AUTODISARM) == SS_DISABLE then
    { sp := 0#64, size := 0#64, ssFlags }
  else
    { sp := ssSp, size := ssSize, ssFlags }

/-- Validity of a non-null 24-byte `stack_t` update buffer `ussBs` against current `(sas, sp)`. -/
def ValidSigAltStackSet (sas : SigAltStack) (sp : BitVec 64) (ussBs : List (BitVec 8)) : Prop :=
  ussBs.length = 24 ∧
  sas.onSigStack sp = false ∧
  let ssSp    := word64OfBytesLE ussBs 0
  let ssFlags := word32OfBytesLE ussBs 8
  let ssSize  := word64OfBytesLE ussBs 16
  let ssMode  := ssFlags &&& ~~~SS_AUTODISARM
  ssMode = SS_DISABLE ∨
  ((ssMode = SS_ONSTACK ∨ ssMode = 0#32) ∧
   (MINSIGSTKSZ ≤ ssSize.toNat ∨ sas = { sp := ssSp, size := ssSize, ssFlags }))

/-! ## 3. `pageAlignUp` Arithmetic Helpers -/

theorem pageAlignUp_mod (n : Nat) : pageAlignUp n % PAGE_SIZE = 0 := by
  unfold pageAlignUp PAGE_SIZE
  omega

theorem le_pageAlignUp (n : Nat) : n ≤ pageAlignUp n := by
  unfold pageAlignUp PAGE_SIZE
  omega

theorem pageAlignUp_pos {n : Nat} (h : 0 < n) : 0 < pageAlignUp n := by
  have hle := le_pageAlignUp n
  omega

theorem pageAlignUp_mono {m n : Nat} (h : m ≤ n) : pageAlignUp m ≤ pageAlignUp n := by
  unfold pageAlignUp PAGE_SIZE
  omega

theorem pageAlignUp_eq_self {n : Nat} (h : n % PAGE_SIZE = 0) : pageAlignUp n = n := by
  unfold pageAlignUp PAGE_SIZE at *
  omega

@[simp] theorem pageAlignUp_zero : pageAlignUp 0 = 0 := rfl

/-! ## 3a. `untaggedAddr` Canonical User-VA Simplification -/

@[simp] theorem untaggedAddr_of_le_userVaLimit {x : BitVec 64}
    (h : x.toNat ≤ USER_VA_LIMIT) :
    untaggedAddr x = x := by
  have hlt56 : x.toNat < 2 ^ 56 :=
    Nat.lt_of_le_of_lt h (show USER_VA_LIMIT < 2 ^ 56 by decide)
  unfold untaggedAddr
  split
  · rfl
  · apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_and]
    change x.toNat &&& (2 ^ 56 - 1) = x.toNat
    rw [Nat.and_two_pow_sub_one_eq_mod, Nat.mod_eq_of_lt hlt56]

@[simp] theorem untaggedAddr_of_lt_userVaLimit {x : BitVec 64}
    (h : x.toNat < USER_VA_LIMIT) :
    untaggedAddr x = x :=
  untaggedAddr_of_le_userVaLimit (Nat.le_of_lt h)

/-! ## 3b. `SYS_madvise` Validation & Behavioral / THP / Coredump / Fork Hint Predicates -/

/-- Whether `advice` (a 64-bit sign-extended `int behavior` from `W2`) passes Linux `7.3`'s upfront
    `madvise_behavior_valid` check (`0..4`, `8..25`, `100..103`; `mm/madvise.c:1527-1568`). -/
def isMadviseBehaviorValid (advice : BitVec 64) : Bool :=
  BitVec.ult advice 5#64 ||
  (!BitVec.ult advice 8#64 && BitVec.ult advice 26#64) ||
  (!BitVec.ult advice 100#64 && BitVec.ult advice 104#64)

@[simp] theorem isMadviseBehaviorValid_dontneed : isMadviseBehaviorValid MADV_DONTNEED = true := rfl
@[simp] theorem isMadviseBehaviorValid_free : isMadviseBehaviorValid MADV_FREE = true := rfl
@[simp] theorem isMadviseBehaviorValid_wipeonfork : isMadviseBehaviorValid MADV_WIPEONFORK = true := rfl

/-- Whether `advice` is one of the behavioral, transparent-hugepage, coredump, or fork-inheritance
    `madvise` hints modeled as an intra-process memory-preserving no-op on mapped non-frozen ranges
    in `execMadvise` (`MADV_NORMAL = 0`, `MADV_RANDOM = 1`, `MADV_SEQUENTIAL = 2`,
    `MADV_WILLNEED = 3`, `MADV_HUGEPAGE = 14`, `MADV_NOHUGEPAGE = 15`, `MADV_DONTDUMP = 16`,
    `MADV_DODUMP = 17`, `MADV_KEEPONFORK = 19`). -/
def isMadviseNoopHint (advice : BitVec 64) : Bool :=
  advice == MADV_NORMAL || advice == MADV_RANDOM || advice == MADV_SEQUENTIAL ||
  advice == MADV_WILLNEED || advice == MADV_HUGEPAGE || advice == MADV_NOHUGEPAGE ||
  advice == MADV_DONTDUMP || advice == MADV_DODUMP || advice == MADV_KEEPONFORK

@[simp] theorem isMadviseNoopHint_normal : isMadviseNoopHint MADV_NORMAL = true := rfl
@[simp] theorem isMadviseNoopHint_random : isMadviseNoopHint MADV_RANDOM = true := rfl
@[simp] theorem isMadviseNoopHint_sequential : isMadviseNoopHint MADV_SEQUENTIAL = true := rfl
@[simp] theorem isMadviseNoopHint_willneed : isMadviseNoopHint MADV_WILLNEED = true := rfl
@[simp] theorem isMadviseNoopHint_hugepage : isMadviseNoopHint MADV_HUGEPAGE = true := rfl
@[simp] theorem isMadviseNoopHint_nohugepage : isMadviseNoopHint MADV_NOHUGEPAGE = true := rfl
@[simp] theorem isMadviseNoopHint_dontdump : isMadviseNoopHint MADV_DONTDUMP = true := rfl
@[simp] theorem isMadviseNoopHint_dodump : isMadviseNoopHint MADV_DODUMP = true := rfl
@[simp] theorem isMadviseNoopHint_keeponfork : isMadviseNoopHint MADV_KEEPONFORK = true := rfl

theorem isMadviseBehaviorValid_of_isMadviseNoopHint {advice : BitVec 64}
    (h : isMadviseNoopHint advice = true) :
    isMadviseBehaviorValid advice = true := by
  unfold isMadviseNoopHint at h
  simp only [Bool.or_eq_true, beq_iff_eq] at h
  rcases h with (((((((rfl | rfl) | rfl) | rfl) | rfl) | rfl) | rfl) | rfl) | rfl <;> decide

theorem isMadviseNoopHint_ne_dontneed_free_wipe {advice : BitVec 64}
    (h : isMadviseNoopHint advice = true) :
    (advice == MADV_DONTNEED) = false ∧
    (advice == MADV_FREE) = false ∧
    (advice == MADV_WIPEONFORK) = false := by
  unfold isMadviseNoopHint at h
  simp only [Bool.or_eq_true, beq_iff_eq] at h
  rcases h with (((((((rfl | rfl) | rfl) | rfl) | rfl) | rfl) | rfl) | rfl) | rfl <;> decide

theorem isMadviseNoopHint_ne_dontneed_free {advice : BitVec 64}
    (h : isMadviseNoopHint advice = true) :
    (advice == MADV_DONTNEED) = false ∧ (advice == MADV_FREE) = false :=
  let ⟨h1, h2, _⟩ := isMadviseNoopHint_ne_dontneed_free_wipe h
  ⟨h1, h2⟩

/-! ## 4. Virtual-Address Slot Granularity (`VaGranularity`) -/

/-- Granularity of unmapped virtual-address slot credits (`vaSlotsAt` / `vmaTokenAt`):
    - `gib64` (default): `64 GiB` (`2 ^ 36` B) slots across `4094` user VA windows (`3998` initial
      supply at `execve`), supporting individual `mmap`s up to `64 GiB`.
    - `gib2`: `2 GiB` (`2 ^ 31` B) slots across `131068` user VA windows (`130800` initial supply at
      `execve`), supporting `≥ 65400` simultaneous VMAs of size `≤ 2 GiB`.
    - `gib1`: `1 GiB` (`2 ^ 30` B) slots across `262140` user VA windows (`261600` initial supply at
      `execve`), supporting `≥ 130800` simultaneous VMAs of size `≤ 1 GiB + 128 KiB`.
    - `mib512`: `512 MiB` (`2 ^ 29` B) slots across `524284` user VA windows (`523200` initial
      supply at `execve`), supporting `≥ 261600` simultaneous VMAs of size `≤ 512 MiB`.
    - `mib256`: `256 MiB` (`2 ^ 28` B) slots across `1048572` user VA windows (`1046400` initial
      supply at `execve`), supporting `≥ 523200` simultaneous VMAs of size `≤ 256 MiB`.
    - `mib64`: `64 MiB` (`2 ^ 26` B) slots across `4194300` user VA windows (`4190000` initial
      supply at `execve`), supporting `≥ 2095000` simultaneous VMAs of size `≤ 64 MiB`. -/
inductive VaGranularity where
  | gib64
  | gib2
  | gib1
  | mib512
  | mib256
  | mib64
  deriving DecidableEq, Repr, Inhabited, BEq

namespace VaGranularity

/-- Size in bytes of a single virtual-address slot. -/
def slotBytes : VaGranularity → Nat
  | .gib64  => 2 ^ 36
  | .gib2   => 2 ^ 31
  | .gib1   => 2 ^ 30
  | .mib512 => 2 ^ 29
  | .mib256 => 2 ^ 28
  | .mib64  => 2 ^ 26

/-- Total number of user virtual-address slots tracked at granularity `g`. -/
def numSlots : VaGranularity → Nat
  | .gib64  => 4094
  | .gib2   => 131068
  | .gib1   => 262140
  | .mib512 => 524284
  | .mib256 => 1048572
  | .mib64  => 4194300

/-- Number of reserved low virtual-address slots skipped below the allocatable `mmap` pool. -/
def lowerSkip : VaGranularity → Nat
  | .gib64  => 3
  | .gib2   => 127
  | .gib1   => 255
  | .mib512 => 511
  | .mib256 => 1023
  | .mib64  => 4095

/-- Initial number of unmapped virtual-address slot credits available after `execve`. -/
def initSupply : VaGranularity → Nat
  | .gib64  => 3998
  | .gib2   => 130800
  | .gib1   => 261600
  | .mib512 => 523200
  | .mib256 => 1046400
  | .mib64  => 4190000

theorem slotBytes_pos (g : VaGranularity) : 0 < g.slotBytes := by
  cases g <;> decide

/-- Maximum page-aligned virtual-address mapping size supported by a standard `2`-slot anonymous
    `mmap` / `mremap` at granularity `g`. Matches `g.slotBytes` everywhere except `.gib1` and
    `.mib256`, where the interval-gap VA model adds `2 ^ 17` (`128 KiB`) of headroom so exact
    `1 GiB` / `256 MiB` allocations plus page-aligned metadata fit alongside all simultaneous VMAs. -/
def maxVmaBytes : VaGranularity → Nat
  | .gib64  => 2 ^ 36
  | .gib2   => 2 ^ 31
  | .gib1   => 2 ^ 30 + 2 ^ 17
  | .mib512 => 2 ^ 29
  | .mib256 => 2 ^ 28 + 2 ^ 17
  | .mib64  => 2 ^ 26

theorem slotBytes_le_maxVmaBytes (g : VaGranularity) : g.slotBytes ≤ g.maxVmaBytes := by
  cases g <;> decide

theorem maxVmaBytes_pos (g : VaGranularity) : 0 < g.maxVmaBytes := by
  cases g <;> decide

theorem maxVmaBytes_le_2_36 (g : VaGranularity) : g.maxVmaBytes ≤ 2 ^ 36 := by
  cases g <;> decide

end VaGranularity

end Carbon
