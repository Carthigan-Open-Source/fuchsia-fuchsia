/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Core.SyscallFsDefs
public import ProofLib.Core.ModelFsHelpers
import ProofLib.Core.Model

/-!
# Raw Linux AArch64 VFS File & Vectored I/O Syscall Soundness (`ProofLib.Core.ModelFileSyscalls`)

- **Layer / Role**: Internal engine syscall model (`ProofLib:Proof`, imported privately by `ProofLib.Logic.Core`).
- **Purpose**: Proves `RawStepAt4` soundness for `SYS_openat` (`56`), `.localFile` `SYS_read` (`63`) and
  `SYS_write` (`64`), and `SYS_writev` (`66`) on `stdout`, `stderr`, and `.localFile` descriptors.
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64 Arm64.Process

local infixr:65 " ⊙ " => Iris.CMRA.op
private local instance : Std.Associative (α := MachineFrag) Iris.CMRA.op := ⟨fun _ _ _ => Iris.CMRA.assoc.symm⟩
private local instance : Std.Commutative (α := MachineFrag) Iris.CMRA.op := ⟨fun _ _ => Iris.CMRA.comm⟩

/-! ## 1. `struct iovec` Fragment Ownership (`RawIovecReadable`) -/

/-- Every `(base, bs)` segment in `segs` lies within `USER_VA_LIMIT` and is backed by a readable
    `fragPtsTo base dq bs` sub-fragment of `fBufs` (supporting disjoint, `.discard`, or sub-slices). -/
def RawIovecReadable (fBufs : MachineFrag) (segs : List (BitVec 64 × List (BitVec 8))) : Prop :=
  ∀ seg ∈ segs, seg.1.toNat + seg.2.length ≤ USER_VA_LIMIT ∧ ∃ dq : Iris.DFrac, ∃ rest : MachineFrag, fBufs = fragPtsTo seg.1 dq seg.2 • rest
theorem RawIovecReadable.nil (fBufs : MachineFrag) : RawIovecReadable fBufs [] := fun _ h => nomatch h
theorem RawIovecReadable.frame_right {fBufs : MachineFrag} {segs : List (BitVec 64 × List (BitVec 8))}
    (g : MachineFrag) (h : RawIovecReadable fBufs segs) : RawIovecReadable (fBufs • g) segs := fun seg hmem => by
  obtain ⟨hva, dq, rest, hf⟩ := h seg hmem; exact ⟨hva, dq, rest • g, by rw [hf]; ac_rfl⟩
theorem RawIovecReadable.frame_left {fBufs : MachineFrag} {segs : List (BitVec 64 × List (BitVec 8))}
    (g : MachineFrag) (h : RawIovecReadable fBufs segs) : RawIovecReadable (g • fBufs) segs := by
  rw [show g • fBufs = fBufs • g by ac_rfl]; exact h.frame_right g
theorem RawIovecReadable.cons {fRest : MachineFrag} {base : BitVec 64} {dq : Iris.DFrac} {bs : List (BitVec 8)}
    {rest : List (BitVec 64 × List (BitVec 8))} (hva : base.toNat + bs.length ≤ USER_VA_LIMIT) (hrest : RawIovecReadable fRest rest) :
    RawIovecReadable (fragPtsTo base dq bs • fRest) ((base, bs) :: rest) := fun seg hmem => by
  rcases List.mem_cons.mp hmem with rfl | hm; · exact ⟨hva, dq, fRest, rfl⟩
  · exact (hrest.frame_left (fragPtsTo base dq bs)) seg hm
theorem RawIovecReadable.append {f1 f2 : MachineFrag} {s1 s2 : List (BitVec 64 × List (BitVec 8))}
    (h1 : RawIovecReadable f1 s1) (h2 : RawIovecReadable f2 s2) : RawIovecReadable (f1 • f2) (s1 ++ s2) := fun seg hmem => by
  rcases List.mem_append.mp hmem with hm1 | hm2; · exact (h1.frame_right f2) seg hm1
  · exact (h2.frame_left f1) seg hm2
/-- Separated `MachineFrag` bundle of `(base, dq, bytes)` segment buffers for `SYS_writev`. -/
def fragIovecBufs : List (BitVec 64 × Iris.DFrac × List (BitVec 8)) → MachineFrag
  | [] => {}
  | (base, dq, bs) :: rest => fragPtsTo base dq bs • fragIovecBufs rest
theorem rawIovecReadable_fragIovecBufs {iovs : List (BitVec 64 × Iris.DFrac × List (BitVec 8))}
    (hva : ∀ e ∈ iovs, e.1.toNat + e.2.2.length ≤ USER_VA_LIMIT) :
    RawIovecReadable (fragIovecBufs iovs) (iovs.map fun e => (e.1, e.2.2)) := by
  induction iovs with
  | nil => exact RawIovecReadable.nil _
  | cons e rest ih => exact RawIovecReadable.cons (hva _ List.mem_cons_self) (ih fun x hx => hva x (List.mem_cons_of_mem _ hx))

/-! ## 2. Internal Bitmask, Pathname, `allocFd`, & `MachineRelProp` Helpers -/

private theorem bv32_and_of_mask_eq {x m base c : BitVec 32} (hm : x &&& ~~~m = base) (hdisj : m &&& c = 0#32) : x &&& c = base &&& c := by
  ext i hi; have h0 := congrArg (fun v : BitVec 32 => v[i]) hm; have h1 := congrArg (fun v : BitVec 32 => v[i]) hdisj
  simp only [BitVec.getElem_and, BitVec.getElem_not, BitVec.getElem_zero] at h0 h1 ⊢
  revert h0 h1; cases x[i] <;> cases m[i] <;> cases base[i] <;> cases c[i] <;> decide
private theorem validRelFilePath_not_trailingNormSlash {p : String} (h : ValidRelFilePath p) : trailingNormSlash p = false := by
  have htrail := h.2.2.2.1; simp only [trailingDir, Bool.or_eq_false_iff] at htrail; simp [trailingNormSlash, htrail.1.2]
private theorem ancestorWalkErrno_walk_congr {fs1 fs2 : FsState} (h : fs1.entries = fs2.entries) :
    ∀ cur segs, ancestorWalkErrno?.walk fs1 cur segs = ancestorWalkErrno?.walk fs2 cur segs := by
  intro cur segs; induction segs generalizing cur with
  | nil => rfl
  | cons seg rest ih =>
    simp only [ancestorWalkErrno?.walk, FsState.getEntry, h]
    split
    · rfl
    · cases (if (if seg == "." then cur else cur ++ [seg]).isEmpty = true then some FsEntry.dir else fs2.entries (if seg == "." then cur else cur ++ [seg])) with
      | none => rfl | some e => cases e <;> simp [ih]
theorem ancestorWalkErrno_congr {fs1 fs2 : FsState} (h : fs1.entries = fs2.entries) (rawPath : String) :
    ancestorWalkErrno? fs1 rawPath = ancestorWalkErrno? fs2 rawPath := by
  simp only [ancestorWalkErrno?, ancestorWalkErrno_walk_congr h]
private theorem of_ancestorWalkErrno_eq_none {fs : FsState} {rawPath : String}
    (h : ancestorWalkErrno? fs rawPath = none) :
    strictAncestorWalkErrno? fs rawPath = none ∧
    ((splitSlash rawPath).filter (!·.isEmpty)).getLast?.any (·.length > NAME_MAX) = false := by
  unfold ancestorWalkErrno? at h
  change (match strictAncestorWalkErrno? fs rawPath with
    | some err => some err
    | none => if ((splitSlash rawPath).filter (!·.isEmpty)).getLast?.any (·.length > NAME_MAX) then some ENAMETOOLONG else none) = none at h
  cases hst : strictAncestorWalkErrno? fs rawPath with
  | some err => rw [hst] at h; cases h
  | none =>
    rw [hst] at h; dsimp only at h
    cases hlast : ((splitSlash rawPath).filter (!·.isEmpty)).getLast?.any (·.length > NAME_MAX) with
    | true => rw [hlast] at h; cases h
    | false => exact ⟨rfl, rfl⟩
private theorem canRead_succ {m : Memory} {ptr : BitVec 64} {n : Nat} (h : m.canRead ptr (n + 1) = true) :
    (m.perm ptr).r = true ∧ m.canRead ptr 1 = true ∧ m.canRead (ptr + 1#64) n = true := by
  unfold Mem.canRead at h ⊢; rw [Mem.allPerm, Mem.allMetaReadable] at h
  simp only [Bool.and_eq_true] at h ⊢; simp [Mem.allPerm, Mem.allMetaReadable, h.1.1, h.1.2, h.2.1, h.2.2]
private theorem readCStringAux_of_canRead (m : Memory) (ptr : BitVec 64) (rem : List (BitVec 8)) (fuel : Nat) (acc : List Char)
    (hnul : 0#8 ∉ rem) (hfuel : rem.length < fuel) (hcr : m.canRead ptr (rem.length + 1) = true)
    (hr8 : ∀ (j : Nat) (hj : j < (rem ++ [0#8]).length), m.read8 (ptr + BitVec.ofNat 64 j) = (rem ++ [0#8])[j]'hj) :
    readCStringAux m ptr fuel acc = .ok (String.ofList (acc.reverse ++ rem.map fun b => Char.ofNat b.toNat)) := by
  induction rem generalizing ptr fuel acc with
  | nil => cases fuel with | zero => omega | succ _ =>
    obtain ⟨hp0, hcr1, _⟩ := canRead_succ hcr; simp [readCStringAux, hp0, hcr1, show m.read8 ptr = 0#8 by simpa [BitVec.add_zero ptr] using hr8 0 (by simp)]
  | cons b bs ih => cases fuel with | zero => omega | succ fuel' =>
    obtain ⟨hp0, hcr1, hcr'⟩ := canRead_succ hcr
    simp only [readCStringAux, hp0, Bool.not_true, Bool.false_eq_true, ↓reduceIte, hcr1,
      show m.read8 ptr = b by simpa [BitVec.add_zero ptr] using hr8 0 (by simp), beq_false_of_ne (fun he : b = 0#8 => hnul (he ▸ List.mem_cons_self))]
    rw [ih (ptr + 1#64) fuel' (Char.ofNat b.toNat :: acc) (fun hm => hnul (List.mem_cons_of_mem _ hm)) (by simp at hfuel; omega) hcr'
      (fun j hj => by rw [bv_add_ofNat_add_local ptr 1 j, Nat.add_comm 1 j, hr8 (j + 1) (by simp at *; omega)]; simp)]
    simp [List.reverse_cons, List.append_assoc]
theorem readCString_of_fragPtsTo {s : State} {ptr : BitVec 64} {dq : Iris.DFrac} {pathBytes : List (BitVec 8)} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragPtsTo ptr dq (pathBytes ++ [0#8]) ⊙ bf)) (hnul : 0#8 ∉ pathBytes) (hplen : pathBytes.length < PATH_MAX) :
    readCString s.mem ptr = .ok (cStringOfBytes pathBytes) := by
  obtain ⟨_, hcanRead, _, hr8⟩ := canRead_and_readBytes_of_fragPtsTo hrel
  rw [show (pathBytes ++ [0#8]).length = pathBytes.length + 1 by simp] at hcanRead; unfold readCString cStringOfBytes
  simpa using readCStringAux_of_canRead s.mem ptr pathBytes PATH_MAX [] hnul hplen hcanRead hr8
private theorem countP_set_false_of_mem {l : List Nat} (hnd : l.Nodup) {p q : Nat → Bool} {i0 : Nat}
    (hmem : i0 ∈ l) (hp0 : p i0 = true) (hq0 : q i0 = false) (heq : ∀ i ∈ l, i ≠ i0 → q i = p i) : l.countP p = l.countP q + 1 := by
  induction l with | nil => nomatch hmem | cons a rest ih =>
    obtain ⟨ha_not_mem, hnd_rest⟩ := List.nodup_cons.mp hnd; by_cases hai : a = i0
    · subst hai; have hr : rest.countP p = rest.countP q := List.countP_congr (fun i hi => by rw [heq i (List.mem_cons_of_mem _ hi) (fun h => ha_not_mem (h ▸ hi))]); simp [hp0, hq0, hr]
    · have hih := ih hnd_rest ((List.mem_cons.mp hmem).resolve_left (Ne.symm hai)) (fun i hi => heq i (List.mem_cons_of_mem _ hi))
      simp only [List.countP_cons, heq a (List.mem_cons_self ..) hai, hih]; omega

theorem allocFd_of_fragFdCredit {s : State} {bf : MachineFrag} (hrel : MachineRelProp s (fragFdCredit 1 ⊙ bf)) :
    ∃ fd : Nat, (3 ≤ fd ∧ fd < FsState.maxOpenFds) ∧ s.fs.allocFd = some (BitVec.ofNat 64 fd) ∧ s.fs.fds (BitVec.ofNat 64 fd) = none := by
  have hfc : 1 ≤ freeDynamicFds s.fs := (machineRelProp_mono hrel ⟨bf, rfl⟩).2.2.2.2.2.2.2.2.1
  unfold freeDynamicFds at hfc; let p := fun i : Nat => s.fs.fds (BitVec.ofNat 64 (i + 3)) == none
  cases hfind : (List.range (FsState.maxOpenFds - 3)).find? p with
  | none => have := List.countP_eq_zero.mpr (List.find?_eq_none.mp hfind); change (List.range (FsState.maxOpenFds - 3)).countP p ≥ 1 at hfc; omega
  | some idx =>
    have hlt := List.mem_range.mp (List.mem_of_find?_eq_some hfind); have hp : p idx = true := List.find?_some hfind
    have hnone : s.fs.fds (BitVec.ofNat 64 (idx + 3)) = none := by cases hfd : s.fs.fds (BitVec.ofNat 64 (idx + 3)) <;> simp [p, hfd] at hp ⊢
    have : FsState.maxOpenFds = 1024 := rfl; refine ⟨idx + 3, ⟨by omega, by omega⟩, ?_, hnone⟩; unfold FsState.allocFd
    change ((List.range (FsState.maxOpenFds - 3)).find? p).map (fun i => BitVec.ofNat 64 (i + 3)) = _; rw [hfind]; rfl
theorem machineRelProp_alloc_fdOwn {s : State} {fdNat : Nat} {desc : FdEntry} {bf : MachineFrag}
    (hrange : 3 ≤ fdNat ∧ fdNat < FsState.maxOpenFds) (hnone : s.fs.fds (BitVec.ofNat 64 fdNat) = none)
    (hrel : MachineRelProp s (fragFdCredit 1 ⊙ bf)) :
    MachineRelProp (s.setFs (s.fs.setFd (BitVec.ofNat 64 fdNat) (some desc))) (fragFdOwn (BitVec.ofNat 64 fdNat) (.own 1) desc ⊙ bf) := by
  let fdBv := BitVec.ofNat 64 fdNat; have : FsState.maxOpenFds = 1024 := rfl
  have htoNat : fdBv.toNat = fdNat := by simp [fdBv, BitVec.toNat_ofNat]; omega
  have hne0 : fdBv ≠ 0#64 := fun heq => by have := congrArg BitVec.toNat heq; simp [htoNat] at this; omega
  rcases hrel with ⟨r0, r1, r2, r3, r4, r5, r6, hr_f, hr_fc, hr_si, r10, r11, r12, r13, r14, r15, r16, r17, r18⟩
  have hbf_fd_none : bf.fds fdBv = none := by
    cases hbff : bf.fds fdBv with | none => rfl | some x =>
      obtain ⟨_, _, _, _, hs0⟩ := hr_f fdBv x (by change (fragFdCredit 1).fds fdBv • bf.fds fdBv = some x; simp [fragFdCredit, hbff]; rfl)
      rw [hnone] at hs0; cases hs0
  refine ⟨r0, r1, r2, r3, r4, r5, r6, ?_, ?_, ?_, r10, r11, r12, r13, r14, r15, r16, r17, r18⟩
  · intro k x hk_x; by_cases hk : k = fdBv
    · subst hk; change (fragFdOwn fdBv (.own 1) desc).fds fdBv • bf.fds fdBv = some x at hk_x
      rw [show (fragFdOwn fdBv (.own 1) desc).fds fdBv = some (.own 1, Iris.toAgree ⟨desc⟩) by simp [fragFdOwn, hne0], hbf_fd_none] at hk_x
      injection hk_x with hx; subst hx; exact ⟨hne0, Iris.DFrac.valid_own_one, desc, rfl, by simp [CpuState.fs, CpuState.setFs, FsState.setFd, fdBv]⟩
    · obtain ⟨hne0_k, hdq_x, e0, hag_x, hs0⟩ := hr_f k x (by
        change (fragFdOwn fdBv (.own 1) desc).fds k • bf.fds k = some x at hk_x
        change (fragFdCredit 1).fds k • bf.fds k = some x; simp [fragFdOwn, fragFdCredit, hne0, hk] at hk_x ⊢; exact hk_x)
      exact ⟨hne0_k, hdq_x, e0, hag_x, by show (if k == fdBv then some desc else s.fs.fds k) = _; rw [beq_false_of_ne hk, hs0]; rfl⟩
  · change 1 + bf.fdCredit.val ≤ freeDynamicFds s.fs at hr_fc; change 0 + bf.fdCredit.val ≤ freeDynamicFds (s.fs.setFd fdBv (some desc))
    have hi0 : BitVec.ofNat 64 (fdNat - 3 + 3) = fdBv := by dsimp [fdBv]; congr 1; omega
    have hdec : freeDynamicFds s.fs = freeDynamicFds (s.fs.setFd fdBv (some desc)) + 1 := by
      unfold freeDynamicFds; refine countP_set_false_of_mem List.nodup_range (i0 := fdNat - 3)
        (List.mem_range.mpr (by omega)) (by rw [hi0, hnone]; rfl) (by simp [FsState.setFd, hi0]) fun i hi _ => ?_
      have := List.mem_range.mp hi
      simp [FsState.setFd, show BitVec.ofNat 64 (i + 3) ≠ fdBv from fun heq => by have hv := congrArg BitVec.toNat heq; simp only [BitVec.toNat_ofNat, htoNat] at hv; omega]
    omega
  · cases hbf_si : (fragFdOwn fdBv (.own 1) desc ⊙ bf).stdin with
    | none => trivial
    | some v => cases v with
      | invalid => exact False.elim (by change (fragFdCredit 1 ⊙ bf).stdin = _ at hbf_si; rw [hbf_si] at hr_si; exact hr_si)
      | excl dv =>
        have hsi0 : (fragFdCredit 1 ⊙ bf).stdin = some (.excl dv) := hbf_si; rw [hsi0] at hr_si; obtain ⟨pos0, hfd0, hdrop0⟩ := hr_si
        exact ⟨pos0, by show (if 0#64 == fdBv then some desc else s.fs.fds 0#64) = _; rw [beq_false_of_ne hne0.symm, hfd0]; rfl, hdrop0⟩
private theorem slt_zero32_false_of_zeroExtend64 {w : BitVec 32} {fd : BitVec 64} (hfd : w.zeroExtend 64 = fd) (hlt : fd.toNat < 2 ^ 31) : w.slt 0#32 = false := by
  have heq := congrArg BitVec.toNat hfd; simp only [BitVec.toNat_setWidth, Nat.mod_eq_of_lt (by omega : w.toNat < 2 ^ 64)] at heq
  rw [BitVec.slt_eq_decide, BitVec.toInt_eq_toNat_cond]; simp [show 2 * w.toNat < 2 ^ 32 by omega, show (0#32 : BitVec 32).toInt = 0 from rfl]
private theorem slt_zero64_false_of_lt {x : BitVec 64} (hlt : x.toNat < 2 ^ 63) : x.slt 0#64 = false := by
  rw [BitVec.slt_eq_decide, BitVec.toInt_eq_toNat_cond]; simp [show 2 * x.toNat < 2 ^ 64 by omega, show (0#64 : BitVec 64).toInt = 0 from rfl]
private theorem dynFd_ne_stdio {fd : BitVec 64} (h3 : 3 ≤ fd.toNat) : fd ≠ 0#64 ∧ (fd == 1#64) = false ∧ (fd == 2#64) = false := by
  refine ⟨?_, beq_false_of_ne ?_, beq_false_of_ne ?_⟩ <;> (intro h; subst h; simp at h3)
private theorem fsState_setEntry_eq_self {fs : FsState} {p : FsPath} {v : Option FsEntry} (h : fs.entries p = v) : fs.setEntry p v = fs := by
  cases fs; simp only [FsState.setEntry, FsState.mk.injEq, and_true]; exact updateFsEntries_eq_self h
private theorem svc_dispatch_eq {s : State} {nr : BitVec 64} {hnd : State → State}
    (hx8 : s.readReg64 Reg.x8 = nr) (htab : Syscall.standardTable.find? (·.1 == nr) = some (nr, hnd)) : Syscall.standard s = hnd s := by
  change (match Syscall.standardTable.find? (·.1 == s.readReg64 Reg.x8) with
    | some (_, h) => h s | none => s.setStatus (.Exception "unmodeled syscall (svc)")) = hnd s; rw [hx8, htab]
private theorem resolveCwdPath_of_validRelFilePath {p : String} (h : ValidRelFilePath p) : resolveCwdPath AT_FDCWD_W32 p = .ok (normalizePath p) := by
  obtain ⟨h1, h2, h3, _, _⟩ := h; simp [resolveCwdPath, h1, h2, h3]
private theorem getEntry_of_validRelFilePath {fs : FsState} {p : String} (h : ValidRelFilePath p) : fs.getEntry (normalizePath p) = fs.entries (normalizePath p) := by
  unfold FsState.getEntry; rw [h.2.2.2.2]; rfl
private theorem upd_regs_writeX0_adv {s : State} {rb : MachineRegs} {val : BitVec 64} {bf : MachineFrag}
    (hrb : MachineRegs.ofState s = rb) (hrel : MachineRelProp s (fragRegs rb ⊙ bf)) :
    MachineRelProp ((s.writeReg64 Reg.x0 val).advancePC) (fragRegs { rb with x0 := val } ⊙ bf) :=
  upd_regs hrel (by rw [MachineRegs.ofState_advancePC, MachineRegs.ofState_writeReg64, hrb]; rfl) rfl rfl ⟨rfl, rfl⟩ rfl rfl rfl rfl rfl rfl

/-! ## 3. `SYS_openat` (`56`, `AT_FDCWD`) -/

private theorem readReg32_x3 {s : State} {rb : MachineRegs} (h : MachineRegs.ofState s = rb) :
    s.readReg32 Reg.x3 = rb.x3.truncate 32 := by
  change (s.readReg64 Reg.x3).truncate 32 = _; rw [readReg64_x3 h]
private theorem eval_openat_cwd {s : State} {rb : MachineRegs} {pathBytes : List (BitVec 8)}
    (hrb : MachineRegs.ofState s = rb) (hnr : rb.x8 = SYS_OPENAT) (hdfd : rb.x0.truncate 32 = AT_FDCWD_W32)
    (hchk : checkOpenFlags (rb.x2.truncate 32) = none) (hrcs : readCString s.mem rb.x1 = .ok (cStringOfBytes pathBytes)) :
    Syscall.standard s = applyOpenVerdict s (openatPure s.fs AT_FDCWD_W32 (cStringOfBytes pathBytes) (rb.x2.truncate 32) (rb.x3.truncate 32)) := by
  rw [svc_dispatch_eq (readReg64_x8 hrb ▸ hnr) rfl]; unfold execOpenat
  rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg32_x2 hrb, readReg32_x3 hrb, hdfd]
  simp only [hchk, hrcs]
private theorem step_sys_openat_alloc_aux {pc : BitVec 64} {rb : MachineRegs} {dqFs dqPath : Iris.DFrac}
    {entries entries' : FsPath → Option FsEntry} {pathBytes : List (BitVec 8)} {desc : FdEntry} {evs : List TraceEvent}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_OPENAT) (hdfd : rb.x0.truncate 32 = AT_FDCWD_W32)
    (hchk : checkOpenFlags (rb.x2.truncate 32) = none) (hnul : 0#8 ∉ pathBytes) (hplen : pathBytes.length < PATH_MAX)
    (hso : ProcessOutcome.traceStreamBytes .stdout evs = []) (hse : ProcessOutcome.traceStreamBytes .stderr evs = [])
    (hUpdFs : ∀ {s : State} {bf : MachineFrag}, s.fs.entries = entries → MachineRelProp s (fragFsEntries dqFs entries ⊙ bf) →
      MachineRelProp (s.setFs { s.fs with entries := entries' }) (fragFsEntries dqFs entries' ⊙ bf))
    (hOpen : ∀ (s : State) (fdBv : BitVec 64), s.fs.entries = entries → s.fs.allocFd = some fdBv →
      applyOpenVerdict s (openatPure s.fs AT_FDCWD_W32 (cStringOfBytes pathBytes) (rb.x2.truncate 32) (rb.x3.truncate 32)) =
        (((s.setFs (({ s.fs with entries := entries' }).setFd fdBv (some desc))).appendTrace evs).writeReg64 Reg.x0 fdBv).advancePC) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdCredit 1) ∗ ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8])))
      iprop(∃ fd : Nat, ⌜3 ≤ fd ∧ fd < FsState.maxOpenFds⌝ ∗ ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 fd }) ∗
        ownFrag (fragFdOwn (BitVec.ofNat 64 fd) (.own 1) desc) ∗ ownFrag (fragFsEntries dqFs entries') ∗ ownFrag (fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8]))) := by
  let pathFrag := fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8])
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragFdCredit 1 ⊙ fragFsEntries dqFs entries ⊙ pathFrag)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragFdCredit 1 ⊙ fragFsEntries dqFs entries ⊙ pathFrag) hrel_b
  have hentries := entries_of_fragFsEntries (bf := fragRegs rb ⊙ fragFdCredit 1 ⊙ pathFrag) (rel_perm (by ac_rfl) hrel_b)
  have hrcs := readCString_of_fragPtsTo (ptr := rb.x1) (dq := dqPath)
    (bf := fragRegs rb ⊙ fragFdCredit 1 ⊙ fragFsEntries dqFs entries) (rel_perm (by dsimp only [pathFrag]; ac_rfl) hrel_b) hnul hplen
  obtain ⟨fdNat, hrange, halloc, hfd_none⟩ := allocFd_of_fragFdCredit (bf := fragRegs rb ⊙ fragFsEntries dqFs entries ⊙ pathFrag) (rel_perm (by ac_rfl) hrel_b)
  let fdBv := BitVec.ofNat 64 fdNat
  rw [evalInst_svc_nomem ((eval_openat_cwd hrb hnr hdfd hchk hrcs).trans (hOpen s fdBv hentries halloc)) rfl rfl rfl]
  refine ⟨hrun, by simp [CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, CpuState.setFs, hpc],
    fragRegs { rb with x0 := fdBv } ⊙ fragFdOwn fdBv (.own 1) desc ⊙ fragFsEntries dqFs entries' ⊙ pathFrag, fun bf hrel => ?_,
    by simp only [ownFrag_op]; exact Iris.BI.exists_intro_trans fdNat (pure_sep_intro_l hrange .rfl)⟩
  have hsetFs (a b : FsState) : (s.setFs a).setFs b = s.setFs b := by cases s; rfl
  have h1 := hUpdFs (bf := fragRegs rb ⊙ fragFdCredit 1 ⊙ pathFrag ⊙ bf) hentries (rel_perm (by ac_rfl) hrel)
  have h2 := machineRelProp_alloc_fdOwn (s := s.setFs { s.fs with entries := entries' }) (desc := desc)
    (bf := fragRegs rb ⊙ fragFsEntries dqFs entries' ⊙ pathFrag ⊙ bf) hrange hfd_none (rel_perm (by ac_rfl) h1)
  rw [show (s.setFs { s.fs with entries := entries' }).fs = { s.fs with entries := entries' } from rfl, hsetFs] at h2
  have h3 := machineRelProp_appendTrace_nonstdio hso hse h2
  exact rel_perm (by ac_rfl) (upd_regs_writeX0_adv (bf := fragFdOwn fdBv (.own 1) desc ⊙ fragFsEntries dqFs entries' ⊙ pathFrag ⊙ bf) hrb (rel_perm (by ac_rfl) h3))

/-- `SYS_openat` (`56`, `AT_FDCWD`) read-only open of an existing regular file (`O_RDONLY` plus `OPEN_AUX_MASK` flags). -/
theorem step_sys_openat_rdonly_raw {pc : BitVec 64} {rb : MachineRegs} {dqFs dqPath : Iris.DFrac}
    {entries : FsPath → Option FsEntry} {pathBytes content : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_OPENAT) (hdfd : rb.x0.truncate 32 = AT_FDCWD_W32)
    (hflags : rb.x2.truncate 32 &&& ~~~OPEN_AUX_MASK = 0#32) (hnul : 0#8 ∉ pathBytes) (hplen : pathBytes.length < PATH_MAX)
    (hpath : ValidRelFilePath (cStringOfBytes pathBytes)) (hfile : entries (normalizePath (cStringOfBytes pathBytes)) = some (.file content))
    (hanc : ancestorWalkErrno? { entries := entries } (cStringOfBytes pathBytes) = none := by rfl) :
    let rawPath := cStringOfBytes pathBytes; let cloexec := (rb.x2.truncate 32 &&& O_CLOEXEC_W32) != 0#32
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdCredit 1) ∗ ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8])))
      iprop(∃ fd : Nat, ⌜3 ≤ fd ∧ fd < FsState.maxOpenFds⌝ ∗ ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 fd }) ∗
        ownFrag (fragFdOwn (BitVec.ofNat 64 fd) (.own 1) { path := rawPath, accMode := .rdonly, append := false, cloexec := cloexec, offset := 0 }) ∗
        ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8]))) := by
  have hf {c} (hd : OPEN_AUX_MASK &&& c = 0#32 := by rfl) : rb.x2.truncate 32 &&& c = 0#32 := by rw [bv32_and_of_mask_eq hflags hd, BitVec.zero_and]
  have hchk : checkOpenFlags (rb.x2.truncate 32) = none := by simp [checkOpenFlags, hf (c := ~~~OPENAT_KNOWN_MASK), hf (c := 3#32), hf (c := O_CREAT_W32)]
  refine step_sys_openat_alloc_aux (evs := []) halign hnr hdfd hchk hnul hplen rfl rfl
    (fun {s _} hent hm => by have hfs : { s.fs with entries := entries } = s.fs := by cases h : s.fs; simp only [h] at hent; subst hent; rfl
                             rw [hfs, show s.setFs s.fs = s by cases s; rfl]; exact hm) fun s fdBv hentries halloc => ?_
  obtain ⟨hstrict, hlast⟩ := of_ancestorWalkErrno_eq_none ((ancestorWalkErrno_congr (fs2 := { entries := entries }) hentries _).trans hanc)
  unfold openatPure; rw [hchk, resolveCwdPath_of_validRelFilePath hpath]; dsimp only; rw [halloc]; dsimp only; rw [hstrict]; dsimp only
  rw [hlast, getEntry_of_validRelFilePath hpath, hentries, hfile]
  have hfs_id : { s.fs with entries := entries } = s.fs := by cases h : s.fs; simp only [h] at hentries; subst hentries; rfl
  simp [hf (c := 3#32), hf (c := O_CREAT_W32), hf (c := O_TRUNC_W32), hf (c := O_APPEND_W32), hf (c := O_DIRECTORY_W32),
    validRelFilePath_not_trailingNormSlash hpath, hpath.2.2.2.1, fsState_setEntry_eq_self (hentries ▸ hfile), hfs_id, applyOpenVerdict, CpuState.appendTrace, CpuState.setFs]

/-- `SYS_openat` (`56`, `AT_FDCWD`) on a missing pathname without `O_CREAT` returns `-ENOENT`. -/
theorem step_sys_openat_enoent_raw {pc : BitVec 64} {rb : MachineRegs} {dqFs dqPath : Iris.DFrac}
    {entries : FsPath → Option FsEntry} {pathBytes : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_OPENAT) (hdfd : rb.x0.truncate 32 = AT_FDCWD_W32)
    (hflags_ok : checkOpenFlags (rb.x2.truncate 32) = none) (hnocreat : rb.x2.truncate 32 &&& O_CREAT_W32 = 0#32)
    (hnul : 0#8 ∉ pathBytes) (hplen : pathBytes.length < PATH_MAX) (hpath : ValidRelFilePath (cStringOfBytes pathBytes))
    (hmiss : entries (normalizePath (cStringOfBytes pathBytes)) = none)
    (hanc : ancestorWalkErrno? { entries := entries } (cStringOfBytes pathBytes) = none := by rfl) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdCredit 1) ∗ ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8])))
      iprop(ownFrag (fragRegs { rb with x0 := -ENOENT }) ∗ ownFrag (fragFdCredit 1) ∗ ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8]))) := by
  let pathFrag := fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8])
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragFdCredit 1 ⊙ fragFsEntries dqFs entries ⊙ pathFrag)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hrb := regs_of_fragRegs (bf := fragFdCredit 1 ⊙ fragFsEntries dqFs entries ⊙ pathFrag) hrel_b
  have hentries := entries_of_fragFsEntries (bf := fragRegs rb ⊙ fragFdCredit 1 ⊙ pathFrag) (rel_perm (by ac_rfl) hrel_b)
  have hrcs := readCString_of_fragPtsTo (ptr := rb.x1) (dq := dqPath)
    (bf := fragRegs rb ⊙ fragFdCredit 1 ⊙ fragFsEntries dqFs entries) (rel_perm (by dsimp only [pathFrag]; ac_rfl) hrel_b) hnul hplen
  obtain ⟨_, _, halloc, _⟩ := allocFd_of_fragFdCredit (bf := fragRegs rb ⊙ fragFsEntries dqFs entries ⊙ pathFrag) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨hstrict, hlast⟩ := of_ancestorWalkErrno_eq_none ((ancestorWalkErrno_congr (fs2 := { entries := entries }) hentries _).trans hanc)
  have hstd : Syscall.standard s = (s.writeReg64 Reg.x0 (-ENOENT)).advancePC := by
    rw [eval_openat_cwd hrb hnr hdfd hflags_ok hrcs]; unfold openatPure
    rw [hflags_ok, resolveCwdPath_of_validRelFilePath hpath]; dsimp only; rw [halloc]; dsimp only; rw [hstrict]; dsimp only
    rw [hlast, getEntry_of_validRelFilePath hpath, hentries, hmiss]; simp [hnocreat, applyOpenVerdict]
  rw [evalInst_svc_nomem hstd rfl rfl rfl]
  exact ⟨hrun, by simp [CpuState.advancePC, CpuState.writeReg64, hpc], fragRegs { rb with x0 := -ENOENT } ⊙ fragFdCredit 1 ⊙ fragFsEntries dqFs entries ⊙ pathFrag,
    fun bf hrel => rel_perm (by ac_rfl) (upd_regs_writeX0_adv (bf := fragFdCredit 1 ⊙ fragFsEntries dqFs entries ⊙ pathFrag ⊙ bf) hrb (rel_perm (by ac_rfl) hrel)),
    by simp only [ownFrag_op]; exact .rfl⟩

/-- `SYS_openat` (`56`, `AT_FDCWD`) with `O_WRONLY | O_CREAT | O_TRUNC` (plus `OPEN_AUX_MASK` flags). -/
theorem step_sys_openat_wronly_creat_trunc_raw {pc : BitVec 64} {rb : MachineRegs} {dqPath : Iris.DFrac}
    {entries : FsPath → Option FsEntry} {pathBytes : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_OPENAT) (hdfd : rb.x0.truncate 32 = AT_FDCWD_W32)
    (hflags : rb.x2.truncate 32 &&& ~~~OPEN_AUX_MASK = OPEN_WRONLY_CREAT_TRUNC_BASE)
    (hnul : 0#8 ∉ pathBytes) (hplen : pathBytes.length < PATH_MAX) (hpath : ValidRelFilePath (cStringOfBytes pathBytes))
    (hnotdir : entries (normalizePath (cStringOfBytes pathBytes)) ≠ some .dir)
    (hanc : ancestorWalkErrno? { entries := entries } (cStringOfBytes pathBytes) = none := by rfl)
    (hmode : rb.x3.truncate 32 &&& O_CREAT_OWNER_RW_MASK = O_CREAT_OWNER_RW_MASK := by decide) :
    let rawPath := cStringOfBytes pathBytes; let normPath := normalizePath rawPath; let cloexec := (rb.x2.truncate 32 &&& O_CLOEXEC_W32) != 0#32
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdCredit 1) ∗ ownFrag (fragFsEntries (.own 1) entries) ∗ ownFrag (fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8])))
      iprop(∃ fd : Nat, ⌜3 ≤ fd ∧ fd < FsState.maxOpenFds⌝ ∗ ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 fd }) ∗
        ownFrag (fragFdOwn (BitVec.ofNat 64 fd) (.own 1) { path := rawPath, accMode := .wronly, append := false, cloexec := cloexec, offset := 0 }) ∗
        ownFrag (fragFsEntries (.own 1) (updateFsEntries entries normPath (some (.file [])))) ∗ ownFrag (fragPtsTo rb.x1 dqPath (pathBytes ++ [0#8]))) := by
  let rawPath := cStringOfBytes pathBytes; let normPath := normalizePath rawPath
  have hf {c v} (hd : OPEN_AUX_MASK &&& c = 0#32 := by rfl) (hv : OPEN_WRONLY_CREAT_TRUNC_BASE &&& c = v := by rfl) : rb.x2.truncate 32 &&& c = v :=
    hv ▸ bv32_and_of_mask_eq hflags hd
  have hf_crt : (rb.x2.truncate 32 &&& O_CREAT_W32 != 0#32) = true := by rw [hf (c := O_CREAT_W32)]; rfl
  have hf_trc : (rb.x2.truncate 32 &&& O_TRUNC_W32 != 0#32) = true := by rw [hf (c := O_TRUNC_W32)]; rfl
  have hchk : checkOpenFlags (rb.x2.truncate 32) = none := by
    simp [checkOpenFlags, hf (c := ~~~OPENAT_KNOWN_MASK) (v := 0#32), hf (c := 3#32) (v := 1#32), hf (c := O_DIRECTORY_W32) (v := 0#32)]
  refine step_sys_openat_alloc_aux (evs := [.fileChanged normPath.toPathString]) halign hnr hdfd hchk hnul hplen rfl rfl
    (fun _ hm => machineRelProp_update_fsEntries hm) fun s fdBv hentries halloc => ?_
  have hset_fs : s.fs.setEntry normPath (some (.file [])) = { s.fs with entries := updateFsEntries entries normPath (some (.file [])) } := by
    cases hfs : s.fs; simp only [hfs] at hentries; subst hentries; rfl
  obtain ⟨hstrict, hlast⟩ := of_ancestorWalkErrno_eq_none ((ancestorWalkErrno_congr (fs2 := { entries := entries }) hentries _).trans hanc)
  unfold openatPure; rw [hchk, resolveCwdPath_of_validRelFilePath hpath]; dsimp only; rw [halloc]; dsimp only; rw [hstrict]; dsimp only
  rw [hlast, getEntry_of_validRelFilePath hpath, hentries]
  cases hget_e : entries (normalizePath (cStringOfBytes pathBytes)) with
  | none => simp [hf (c := 3#32) (v := 1#32), hf_crt, hf (c := O_APPEND_W32) (v := 0#32), validRelFilePath_not_trailingNormSlash hpath,
      hmode, hset_fs, applyOpenVerdict, rawPath, normPath]
  | some e => cases e with
    | dir => exact absurd hget_e hnotdir
    | file _ => simp [hf (c := 3#32) (v := 1#32), hf_crt, hf (c := O_EXCL_W32) (v := 0#32), hf_trc, hf (c := O_APPEND_W32) (v := 0#32),
        hf (c := O_DIRECTORY_W32) (v := 0#32), validRelFilePath_not_trailingNormSlash hpath, hpath.2.2.2.1, hset_fs, applyOpenVerdict, rawPath, normPath]

/-! ## 4. `SYS_read` (`63`) & `SYS_write` (`64`) on `.localFile` -/

private theorem bupd_ptsTo_to_uninit_4 {A B C : Iris.UPred WorldUR} {addr : BitVec 64} {oldBuf : List (BitVec 8)} {len : Nat}
    (hlen : oldBuf.length = len) :
    iprop(A ∗ B ∗ C ∗ ownFrag (fragPtsTo addr (.own 1) oldBuf)) ⊢ |==> iprop(A ∗ B ∗ C ∗ ownFrag (fragPtsToUninit addr len)) := by
  subst hlen; have h3 := (Iris.BI.sep_mono (P := C) .rfl (ownFrag_fragPtsTo_uninit_of_full addr oldBuf)).trans bupd_frame_left_raw_fs
  exact (Iris.BI.sep_mono .rfl ((Iris.BI.sep_mono (P := B) .rfl h3).trans bupd_frame_left_raw_fs)).trans bupd_frame_left_raw_fs
private theorem fsState_files_of_entries {fs : FsState} {entries : FsPath → Option FsEntry} {path : String} {e : Option FsEntry}
    (hent : fs.entries = entries) (hne : (normalizePath path).isEmpty = false) (hf : entries (normalizePath path) = e) : fs.files path = e := by
  simp [FsState.files, FsState.getEntry, hne, hent, hf]

/-- `SYS_read` (`63`) on an open readable `.localFile` descriptor into `fragPtsToUninit rb.x1 rb.x2.toNat`. -/
theorem step_sys_read_file_uninit_raw {pc : BitVec 64} {rb : MachineRegs} {fd : BitVec 64} {dqFs : Iris.DFrac}
    {desc : FdEntry} {entries : FsPath → Option FsEntry} {content : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_READ) (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat) (hfd_lt : fd.toNat < FsState.maxOpenFds) (hkind : desc.kind = .localFile)
    (hreadable : desc.accMode.canRead = true) (hpath : (normalizePath desc.path).isEmpty = false)
    (hfile : entries (normalizePath desc.path) = some (.file content))
    (hlfs : desc.offset + rb.x2.toNat ≤ MAX_LFS_FILESIZE := by omega)
    (hmax : rb.x2.toNat ≤ MAX_RW_COUNT := by omega)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    let chunk := (content.drop desc.offset).take rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc) ∗ ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsToUninit rb.x1 rb.x2.toNat))
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length }) ∗ ownFrag (fragFdOwn fd (.own 1) { desc with offset := desc.offset + chunk.length }) ∗
            ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 (.own 1) chunk) ∗
            ownFrag (fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length))) := by
  dsimp only; let chunk := (content.drop desc.offset).take rb.x2.toNat
  let remUninit := fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length)
  have hch_le : chunk.length ≤ rb.x2.toNat := List.length_take_le _ _; have hx2_lt : rb.x2.toNat < 2 ^ 64 := rb.x2.isLt
  have hsplit : fragPtsToUninit rb.x1 rb.x2.toNat = fragPtsToUninit rb.x1 chunk.length ⊙ remUninit := by
    dsimp only [remUninit]; rw [← fragPtsToUninit_add (by omega), Nat.add_sub_of_le hch_le]
  refine rawStepAt4_of_frag_va (b := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragFsEntries dqFs entries ⊙ fragPtsToUninit rb.x1 rb.x2.toNat)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hva hrun hpc hrel_b => ?_
  have hne0 := (dynFd_ne_stdio hfd_3).1
  have hslt := slt_zero32_false_of_zeroExtend64 hfd (by have : FsState.maxOpenFds = 1024 := rfl; omega)
  have hrb := regs_of_fragRegs (bf := fragFdOwn fd (.own 1) desc ⊙ fragFsEntries dqFs entries ⊙ fragPtsToUninit rb.x1 rb.x2.toNat) hrel_b
  have hsfd := fdEntry_of_fragFdOwn hne0 (bf := fragRegs rb ⊙ fragFsEntries dqFs entries ⊙ fragPtsToUninit rb.x1 rb.x2.toNat) (rel_perm (by ac_rfl) hrel_b)
  have hentries := entries_of_fragFsEntries (bf := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragPtsToUninit rb.x1 rb.x2.toNat) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw_full⟩ := canWrite_of_fragPtsToUninit (bf := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragFsEntries dqFs entries) (rel_perm (by ac_rfl) hrel_b)
  obtain ⟨_, hcw_ch⟩ := canWrite_of_fragPtsToUninit (bf := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragFsEntries dqFs entries ⊙ remUninit)
    (by rw [hsplit] at hrel_b; exact rel_perm (by ac_rfl) hrel_b)
  have hva_buf : rb.x1.toNat + rb.x2.toNat ≤ USER_VA_LIMIT := by
    by_cases hz : rb.x2 = 0#64
    · simpa [hz] using hzero hz
    · have hpos : 0 < rb.x2.toNat := Nat.pos_of_ne_zero fun h => hz (BitVec.eq_of_toNat_eq (by simpa using h))
      exact va_bound_of_canWrite hva hpos (Nat.le_of_lt hx2_lt) hcw_full
  let desc' := { desc with offset := desc.offset + chunk.length }
  let s1 := s.setMem (s.mem.writeBytes rb.x1 chunk); let s2 := s1.setFs (s1.fs.setFd fd (some desc'))
  let sOut := (s2.writeReg64 Reg.x0 (BitVec.ofNat 64 chunk.length)).advancePC
  have hstd : Syscall.standard s = sOut := by
    rw [svc_dispatch_eq (readReg64_x8 hrb ▸ hnr) rfl]; unfold execRead execReadCommon; rw [readReg32_x0 hrb, readReg64_x1 hrb, readReg64_x2 hrb]
    have hva_f : decide (rb.x1.toNat + rb.x2.toNat > USER_VA_LIMIT) = false := decide_eq_false (Nat.not_lt.mpr hva_buf)
    have hlfs_f : decide (desc.offset + rb.x2.toNat > MAX_LFS_FILESIZE) = false := decide_eq_false (Nat.not_lt.mpr hlfs)
    have hfdBytes : s.fs.fdBytes desc = content := by simp [FsState.fdBytes, hkind, fsState_files_of_entries hentries hpath hfile]
    simp only [Bool.false_and, Bool.false_eq_true, ↓reduceIte, hslt, hfd, hsfd, hkind,
      show (FdKind.localFile == .localDir) = false from rfl, show (FdKind.localFile == .localFile) = true from rfl,
      Bool.true_or, Bool.not_true, hreadable, hva_f, hlfs_f, Bool.and_false, Nat.min_eq_left hmax, hfdBytes]
    rw [show List.take rb.x2.toNat (List.drop desc.offset content) = chunk from rfl, hcw_ch]
    simp [sOut, s2, s1, desc', hkind]
  rw [evalInst_svc_writeBytes hstd hcw_ch rfl rfl rfl]
  refine ⟨hrun, by simp [sOut, s2, s1, CpuState.advancePC, CpuState.writeReg64, CpuState.setFs, CpuState.setMem, hpc],
    fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length } ⊙ fragFdOwn fd (.own 1) desc' ⊙ fragFsEntries dqFs entries ⊙ fragPtsTo rb.x1 (.own 1) chunk ⊙ remUninit,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  rw [hsplit] at hrel
  have hm1 := machineRelProp_setMem_writeBytes_uninit (s := s) (ea := rb.x1) (newBs := chunk)
    (bf := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragFsEntries dqFs entries ⊙ remUninit ⊙ bf) (rel_perm (by ac_rfl) hrel)
  have hm2 := machineRelProp_update_fdOwn (s := s1) (desc' := desc') (bf := fragRegs rb ⊙ fragFsEntries dqFs entries ⊙ fragPtsTo rb.x1 (.own 1) chunk ⊙ remUninit ⊙ bf) hne0 (rel_perm (by ac_rfl) hm1)
  exact rel_perm (by ac_rfl) (upd_regs_writeX0_adv (s := s2)
    (bf := fragFdOwn fd (.own 1) desc' ⊙ fragFsEntries dqFs entries ⊙ fragPtsTo rb.x1 (.own 1) chunk ⊙ remUninit ⊙ bf) hrb (rel_perm (by ac_rfl) hm2))

/-- `SYS_read` (`63`) on `.localFile` overwriting initialized `fragPtsTo rb.x1 (.own 1) oldBuf`. -/
theorem step_sys_read_file_raw {pc : BitVec 64} {rb : MachineRegs} {fd : BitVec 64} {dqFs : Iris.DFrac}
    {desc : FdEntry} {entries : FsPath → Option FsEntry} {content oldBuf : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_READ) (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat) (hfd_lt : fd.toNat < FsState.maxOpenFds) (hkind : desc.kind = .localFile)
    (hreadable : desc.accMode.canRead = true) (hpath : (normalizePath desc.path).isEmpty = false)
    (hfile : entries (normalizePath desc.path) = some (.file content)) (hlen : oldBuf.length = rb.x2.toNat)
    (hlfs : desc.offset + rb.x2.toNat ≤ MAX_LFS_FILESIZE := by omega)
    (hmax : rb.x2.toNat ≤ MAX_RW_COUNT := by omega)
    (hzero : rb.x2 = 0#64 → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    let chunk := (content.drop desc.offset).take rb.x2.toNat
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc) ∗ ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 (.own 1) oldBuf))
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 chunk.length }) ∗ ownFrag (fragFdOwn fd (.own 1) { desc with offset := desc.offset + chunk.length }) ∗
            ownFrag (fragFsEntries dqFs entries) ∗ ownFrag (fragPtsTo rb.x1 (.own 1) chunk) ∗
            ownFrag (fragPtsToUninit (rb.x1 + BitVec.ofNat 64 chunk.length) (rb.x2.toNat - chunk.length))) :=
  rawStepAt4_bupd_pre (bupd_ptsTo_to_uninit_4 hlen)
    (step_sys_read_file_uninit_raw halign hnr hfd hfd_3 hfd_lt hkind hreadable hpath hfile hlfs hmax hzero)

private def fileLoopBase (s : State) (entries : FsPath → Option FsEntry) (fd : BitVec 64) (desc : FdEntry)
    (newC : List (BitVec 8)) (newOff : Nat) (evs : List TraceEvent) : State :=
  (s.setFs (({ s.fs with entries := updateFsEntries entries (normalizePath desc.path) (some (.file newC)) }).setFd fd (some { desc with offset := newOff }))).appendTrace evs
private theorem fileLoopBase_init {s : State} {entries : FsPath → Option FsEntry} {fd : BitVec 64} {desc : FdEntry}
    {content : List (BitVec 8)} (hsfd : s.fs.fds fd = some desc) (hentries : s.fs.entries = entries)
    (hfile : entries (normalizePath desc.path) = some (.file content)) : fileLoopBase s entries fd desc content desc.offset [] = s := by
  unfold fileLoopBase; rw [updateFsEntries_eq_self hfile, show { desc with offset := desc.offset } = desc by cases desc; rfl]
  have hfs : ({ s.fs with entries := entries }).setFd fd (some desc) = s.fs := by
    cases hfs_c : s.fs with | mk e0 si0 f0 =>
      simp only [hfs_c] at hentries hsfd; subst hentries; simp only [FsState.setFd, FsState.mk.injEq, true_and]; funext k; by_cases hk : k = fd <;> simp [hk, hsfd]
  rw [hfs]; cases s; simp [CpuState.fs, CpuState.setFs, CpuState.appendTrace]
private theorem eval_execWrite_file {s : State} {fd buf count : BitVec 64} {desc : FdEntry} {entries : FsPath → Option FsEntry}
    {content writeBytes : List (BitVec 8)} (hslt : (s.readReg32 Reg.x0).slt 0#32 = false) (hfd : (s.readReg32 Reg.x0).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat) (hx1 : s.readReg64 Reg.x1 = buf) (hx2 : s.readReg64 Reg.x2 = count) (hsfd : s.fs.fds fd = some desc)
    (hentries : s.fs.entries = entries) (hkind : desc.kind = .localFile) (hwritable : desc.accMode.canWrite = true)
    (happend : desc.append = false) (hpath : (normalizePath desc.path).isEmpty = false) (hfile : entries (normalizePath desc.path) = some (.file content))
    (hlen : writeBytes.length = count.toNat) (hlfs : desc.offset + writeBytes.length ≤ MAX_LFS_FILESIZE)
    (hsafe : writeBytes ≠ [] → desc.offset + writeBytes.length ≤ FS_SAFE_MAX_FILESIZE)
    (hmax : writeBytes.length ≤ MAX_RW_COUNT) (hva_buf : buf.toNat + writeBytes.length ≤ USER_VA_LIMIT)
    (hmem : writeBytes ≠ [] → s.mem.canRead buf count.toNat = true ∧ s.mem.readBytes buf count.toNat = writeBytes) :
    execWrite s = ((fileLoopBase s entries fd desc (spliceFileWrite content desc.offset writeBytes)
      (desc.offset + writeBytes.length) (TraceEvent.ofBytes (.fd fd) writeBytes)).writeReg64 Reg.x0 count).advancePC := by
  unfold execWrite; rw [hx1, hx2]; obtain ⟨_, hfd1, hfd2⟩ := dynFd_ne_stdio hfd_3
  have hva_f : decide (buf.toNat + count.toNat > USER_VA_LIMIT) = false := by
    rw [← hlen]; exact decide_eq_false (Nat.not_lt.mpr hva_buf)
  have hlfs_f : ¬ (desc.offset + count.toNat > MAX_LFS_FILESIZE) := by omega
  simp only [hslt, Bool.false_eq_true, ↓reduceIte, hfd, hfd1, hfd2, Bool.false_or, hsfd, hkind,
    show (FdKind.localFile == .localDir) = false from rfl, show (FdKind.localFile != .localFile) = false from rfl,
    hwritable, Bool.not_true, hva_f, hlfs_f]
  by_cases hzero : count = 0#64
  · have hw_nil : writeBytes = [] := List.eq_nil_of_length_eq_zero (by simp [hlen, hzero]); subst hzero; subst hw_nil
    simp only [beq_self_eq_true, ↓reduceIte, spliceFileWrite_nil, List.length_nil, Nat.add_zero, TraceEvent.ofBytes, List.map_nil, fileLoopBase_init hsfd hentries hfile]
  · have hw_ne : writeBytes ≠ [] := fun h => hzero (BitVec.eq_of_toNat_eq (by simp [← hlen, h])); obtain ⟨hcr, hrd⟩ := hmem hw_ne
    have hmin : min count.toNat MAX_RW_COUNT = count.toNat := by rw [← hlen]; exact Nat.min_eq_left hmax
    have hsafe_f : decide (desc.offset + count.toNat > FS_SAFE_MAX_FILESIZE) = false := by
      rw [← hlen]; exact decide_eq_false (Nat.not_lt.mpr (hsafe hw_ne))
    have hfb : s.fs.fileBytes desc.path = content := by simp [FsState.fileBytes, fsState_files_of_entries hentries hpath hfile]
    have hset_f : s.fs.setFile desc.path (some (.file (writeFileBytes content desc.offset writeBytes))) =
        { s.fs with entries := updateFsEntries entries (normalizePath desc.path) (some (.file (spliceFileWrite content desc.offset writeBytes))) } := by
      rw [spliceFileWrite_of_ne_nil content desc.offset hw_ne]; cases hfs : s.fs; simp only [hfs] at hentries; subst hentries; rfl
    simp only [beq_false_of_ne hzero, Bool.false_eq_true, ↓reduceIte, hmin,
      show s.fs.writePos desc = desc.offset by simp [FsState.writePos, happend], hlfs_f, hsafe_f, hcr, hfb, hrd, hset_f,
      show OutputStream.ofFd fd = .fd fd by simp [OutputStream.ofFd, hfd1, hfd2],
      show BitVec.ofNat 64 count.toNat = count by simp, hkind, fileLoopBase]
    rw [← hlen]
private theorem step_sys_file_splice_raw {pc : BitVec 64} {rb : MachineRegs} {fd retVal : BitVec 64} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {content written : List (BitVec 8)} {fMem : MachineFrag} (halign : pc.toNat % 4 = 0) (hfd_3 : 3 ≤ fd.toNat)
    (hStd : ∀ s, UserVaMapped s.mem → s.status = .Running → MachineRegs.ofState s = rb → s.fs.fds fd = some desc → s.fs.entries = entries →
      MachineRelProp s (fMem ⊙ (fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragFsEntries (.own 1) entries)) →
      Syscall.standard s = ((fileLoopBase s entries fd desc (spliceFileWrite content desc.offset written)
        (desc.offset + written.length) (TraceEvent.ofBytes (.fd fd) written)).writeReg64 Reg.x0 retVal).advancePC) :
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc) ∗ ownFrag (fragFsEntries (.own 1) entries) ∗ ownFrag fMem)
      iprop(ownFrag (fragRegs { rb with x0 := retVal }) ∗ ownFrag (fragFdOwn fd (.own 1) { desc with offset := desc.offset + written.length }) ∗
            ownFrag (fragFsEntries (.own 1) (updateFsEntries entries (normalizePath desc.path) (some (.file (spliceFileWrite content desc.offset written))))) ∗ ownFrag fMem) := by
  let entries' := updateFsEntries entries (normalizePath desc.path) (some (.file (spliceFileWrite content desc.offset written)))
  let desc' := { desc with offset := desc.offset + written.length }
  refine rawStepAt4_of_frag_va (b := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragFsEntries (.own 1) entries ⊙ fMem)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hva hrun hpc hrel_b => ?_
  have hne0 := (dynFd_ne_stdio hfd_3).1
  have hrb := regs_of_fragRegs (bf := fragFdOwn fd (.own 1) desc ⊙ fragFsEntries (.own 1) entries ⊙ fMem) hrel_b
  have hsfd := fdEntry_of_fragFdOwn hne0 (bf := fragRegs rb ⊙ fragFsEntries (.own 1) entries ⊙ fMem) (rel_perm (by ac_rfl) hrel_b)
  have hentries := entries_of_fragFsEntries (bf := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fMem) (rel_perm (by ac_rfl) hrel_b)
  rw [evalInst_svc_nomem (hStd s hva hrun hrb hsfd hentries (rel_perm (by ac_rfl) hrel_b)) rfl rfl rfl]
  refine ⟨hrun, by simp [fileLoopBase, CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, CpuState.setFs, hpc],
    fragRegs { rb with x0 := retVal } ⊙ fragFdOwn fd (.own 1) desc' ⊙ fragFsEntries (.own 1) entries' ⊙ fMem,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have h1 := machineRelProp_update_fsEntries (entries' := entries') (bf := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fMem ⊙ bf) (rel_perm (by ac_rfl) hrel)
  have h2 := machineRelProp_update_fdOwn (s := s.setFs { s.fs with entries := entries' }) (desc' := desc')
    hne0 (bf := fragRegs rb ⊙ fragFsEntries (.own 1) entries' ⊙ fMem ⊙ bf) (rel_perm (by ac_rfl) h1)
  have h3 := machineRelProp_appendTrace_nonstdio (evs := TraceEvent.ofBytes (.fd fd) written)
    (traceStreamBytes_ofBytes_ne rfl written) (traceStreamBytes_ofBytes_ne rfl written) h2
  exact rel_perm (by ac_rfl) (upd_regs_writeX0_adv (bf := fragFdOwn fd (.own 1) desc' ⊙ fragFsEntries (.own 1) entries' ⊙ fMem ⊙ bf) hrb (rel_perm (by ac_rfl) h3))

/-- `SYS_write` (`64`) on an open writable non-append `.localFile` descriptor. -/
theorem step_sys_write_file_raw {pc : BitVec 64} {rb : MachineRegs} {fd : BitVec 64} {dqBuf : Iris.DFrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {content writeBytes : List (BitVec 8)}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_WRITE) (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat) (hfd_lt : fd.toNat < FsState.maxOpenFds) (hkind : desc.kind = .localFile)
    (hwritable : desc.accMode.canWrite = true) (happend : desc.append = false) (hpath : (normalizePath desc.path).isEmpty = false)
    (hfile : entries (normalizePath desc.path) = some (.file content)) (hlen : writeBytes.length = rb.x2.toNat)
    (hsafe : desc.offset + writeBytes.length ≤ FS_SAFE_MAX_FILESIZE := by omega)
    (hmax : writeBytes.length ≤ MAX_RW_COUNT := by omega)
    (hzero : writeBytes = [] → rb.x1.toNat ≤ USER_VA_LIMIT := by omega) :
    let normPath := normalizePath desc.path; let newContent := spliceFileWrite content desc.offset writeBytes
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc) ∗ ownFrag (fragFsEntries (.own 1) entries) ∗ ownFrag (fragPtsTo rb.x1 dqBuf writeBytes))
      iprop(ownFrag (fragRegs { rb with x0 := rb.x2 }) ∗ ownFrag (fragFdOwn fd (.own 1) { desc with offset := desc.offset + writeBytes.length }) ∗
            ownFrag (fragFsEntries (.own 1) (updateFsEntries entries normPath (some (.file newContent)))) ∗ ownFrag (fragPtsTo rb.x1 dqBuf writeBytes)) := by
  refine step_sys_file_splice_raw halign hfd_3 fun s hva _ hrb hsfd hentries hrel_m => ?_
  obtain ⟨_, hcr, hrd, _⟩ := canRead_and_readBytes_of_fragPtsTo hrel_m
  have hslt := slt_zero32_false_of_zeroExtend64 hfd (by have : FsState.maxOpenFds = 1024 := rfl; omega)
  have hlfs : desc.offset + writeBytes.length ≤ MAX_LFS_FILESIZE := Nat.le_trans hsafe (by decide)
  have hva_buf : rb.x1.toNat + writeBytes.length ≤ USER_VA_LIMIT := by
    by_cases hw : writeBytes = []
    · simpa [hw] using hzero hw
    · have hpos : 0 < writeBytes.length := Nat.pos_of_ne_zero fun h => hw (List.eq_nil_of_length_eq_zero h)
      have hnw : writeBytes.length ≤ 2 ^ 64 := hlen ▸ Nat.le_of_lt rb.x2.isLt
      exact va_bound_of_canRead hva hpos hnw hcr
  rw [svc_dispatch_eq (readReg64_x8 hrb ▸ hnr) rfl]
  exact eval_execWrite_file (readReg32_x0 hrb ▸ hslt) (readReg32_x0 hrb ▸ hfd) hfd_3 (readReg64_x1 hrb) (readReg64_x2 hrb)
    hsfd hentries hkind hwritable happend hpath hfile hlen hlfs (fun _ => hsafe) hmax hva_buf fun _ => ⟨hlen ▸ hcr, hlen ▸ hrd⟩

/-! ## 5. `SYS_writev` (`66`) on `stdout`, `stderr`, & `.localFile` -/

private theorem seg_length_le_concatIovecBytes {segs : List (BitVec 64 × List (BitVec 8))} {p : BitVec 64 × List (BitVec 8)}
    (hp : p ∈ segs) : p.2.length ≤ (concatIovecBytes segs).length := by
  induction segs with | nil => nomatch hp | cons q rest ih =>
    rcases q with ⟨_, _⟩; rcases List.mem_cons.mp hp with rfl | hm <;>
      (try have := ih hm) <;> simp only [concatIovecBytes_cons, List.length_append] <;> omega
private theorem sum_rawIovec_lengths {segs : List (BitVec 64 × List (BitVec 8))} (hle : ∀ p ∈ segs, p.2.length ≤ MAX_RW_COUNT) :
    ((segs.map fun p => (p.1, BitVec.ofNat 64 p.2.length)).map fun q => q.2.toNat).sum = (concatIovecBytes segs).length := by
  induction segs with | nil => rfl | cons p rest ih =>
    rcases p with ⟨base, bs⟩; have hp : bs.length ≤ MAX_RW_COUNT := hle (base, bs) List.mem_cons_self
    have hto : (BitVec.ofNat 64 bs.length).toNat = bs.length := by have : MAX_RW_COUNT = 0x7ffff000 := rfl; simp only [BitVec.toNat_ofNat]; omega
    simp only [List.map_cons, List.sum_cons, concatIovecBytes_cons, List.length_append, hto, ih fun q hq => hle q (List.mem_cons_of_mem _ hq)]
private theorem readIovecs_of_fragPtsTo {s : State} {vec : BitVec 64} {dq : Iris.DFrac} {segs : List (BitVec 64 × List (BitVec 8))} {bf : MachineFrag}
    (hmax : segs.length ≤ UIO_MAXIOV) (hlen_le : ∀ p ∈ segs, p.2.length ≤ MAX_RW_COUNT)
    (hrel : MachineRelProp s (fragPtsTo vec dq (encodeIovecs segs) ⊙ bf)) :
    readIovecs s vec segs.length = .ok (segs.map fun p => (p.1, BitVec.ofNat 64 p.2.length)) := by
  induction segs generalizing vec bf with | nil => rfl | cons p rest ih =>
    rcases p with ⟨base, bs⟩; let lenBv := BitVec.ofNat 64 bs.length
    have h16_len : (leBytes64 base ++ leBytes64 lenBv).length = 16 := by simp [Carbon.Pure.leBytes64_length]
    have h8_len : (leBytes64 base).length = 8 := Carbon.Pure.leBytes64_length base
    have hsp16 : fragPtsTo vec dq (encodeIovecs ((base, bs) :: rest)) =
        fragPtsTo vec dq (leBytes64 base ++ leBytes64 lenBv) ⊙ fragPtsTo (vec + 16#64) dq (encodeIovecs rest) := by
      rw [encodeIovecs_cons]; have : UIO_MAXIOV = 1024 := rfl
      have h := fragPtsTo_append (addr := vec) (dq := dq) (bs1 := leBytes64 base ++ leBytes64 lenBv) (bs2 := encodeIovecs rest)
        (by simp only [h16_len, length_encodeIovecs]; simp only [List.length_cons] at hmax; omega); rw [h16_len] at h; exact h
    have hsp8 : fragPtsTo vec dq (leBytes64 base ++ leBytes64 lenBv) = fragPtsTo vec dq (leBytes64 base) ⊙ fragPtsTo (vec + 8#64) dq (leBytes64 lenBv) := by
      have h := fragPtsTo_append (addr := vec) (dq := dq) (bs1 := leBytes64 base) (bs2 := leBytes64 lenBv) (by simp [Carbon.Pure.leBytes64_length]); rw [h8_len] at h; exact h
    rw [hsp16] at hrel; have hrel16 : MachineRelProp s (fragPtsTo vec dq (leBytes64 base ++ leBytes64 lenBv) ⊙
      (fragPtsTo (vec + 16#64) dq (encodeIovecs rest) ⊙ bf)) := rel_perm (by ac_rfl) hrel
    obtain ⟨_, hcr16, _, _⟩ := canRead_and_readBytes_of_fragPtsTo hrel16; rw [h16_len] at hcr16
    have hallR16 : s.mem.allPerm (·.r) vec 16 = true := ((Bool.and_eq_true _ _).mp hcr16).1
    have hih := ih (vec := vec + 16#64) (bf := fragPtsTo vec dq (leBytes64 base ++ leBytes64 lenBv) ⊙ bf)
      (by simp only [List.length_cons] at hmax; omega) (fun q hq => hlen_le q (List.mem_cons_of_mem _ hq)) (rel_perm (by ac_rfl) hrel16)
    rw [hsp8] at hrel16
    obtain ⟨_, _, _, hr8_b⟩ := canRead_and_readBytes_of_fragPtsTo (addr := vec) (dq := dq) (bs := leBytes64 base)
      (bf := fragPtsTo (vec + 8#64) dq (leBytes64 lenBv) ⊙ (fragPtsTo (vec + 16#64) dq (encodeIovecs rest) ⊙ bf)) (rel_perm (by ac_rfl) hrel16)
    obtain ⟨_, _, _, hr8_l⟩ := canRead_and_readBytes_of_fragPtsTo (addr := vec + 8#64) (dq := dq) (bs := leBytes64 lenBv)
      (bf := fragPtsTo vec dq (leBytes64 base) ⊙ (fragPtsTo (vec + 16#64) dq (encodeIovecs rest) ⊙ bf)) (rel_perm (by ac_rfl) hrel16)
    have hrd_b := mem_read64_at_local s.mem vec (leBytes64 base) hr8_b (off := 0) (by rw [h8_len]; omega)
    have hrd_l := mem_read64_at_local s.mem (vec + 8#64) (leBytes64 lenBv) hr8_l (off := 0) (by rw [Carbon.Pure.leBytes64_length]; omega)
    rw [show BitVec.ofNat 64 0 = 0#64 from rfl, BitVec.add_zero, Carbon.Pure.word64OfBytesLE_leBytes64] at hrd_b hrd_l
    have hslt : lenBv.slt 0#64 = false := slt_zero64_false_of_lt (by
      have hp : bs.length ≤ MAX_RW_COUNT := hlen_le (base, bs) List.mem_cons_self
      have : MAX_RW_COUNT = 0x7ffff000 := rfl; simp only [lenBv, BitVec.toNat_ofNat]; omega)
    simp [readIovecs, hallR16, hcr16, hrd_b, hrd_l, hslt, hih, Except.map, lenBv]

private theorem execWritev_of_mkBase {s : State} {rb : MachineRegs} {dqIov : Iris.DFrac} {segs : List (BitVec 64 × List (BitVec 8))}
    {fBufs bfRest : MachineFrag} (hrb : MachineRegs.ofState s = rb) (hnr : rb.x8 = SYS_WRITEV)
    (hrel : MachineRelProp s (fragPtsTo rb.x1 dqIov (encodeIovecs segs) ⊙ fBufs ⊙ bfRest))
    (hiovcnt : (rb.x2.truncate 32).toNat = segs.length) (hmax_iov : segs.length ≤ UIO_MAXIOV)
    (hvec_va : segs ≠ [] → rb.x1.toNat + 16 * segs.length ≤ USER_VA_LIMIT) (htotal : (concatIovecBytes segs).length ≤ MAX_RW_COUNT)
    (hbufs : RawIovecReadable fBufs segs) (hpos_ok : (match s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
      | some d => d.kind == .localFile && decide (d.offset + (concatIovecBytes segs).length > MAX_LFS_FILESIZE) | none => false) = false)
    (mkBase : List (BitVec 8) → State) (h0 : mkBase [] = s)
    (hfields : ∀ d, (mkBase d).status = .Running ∧ (mkBase d).regs = s.regs ∧ (mkBase d).pc = s.pc)
    (hprobe : (execWrite ((s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64)).status = .Running ∧
      (execWrite ((s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64)).readReg64 Reg.x0 = 0#64)
    (hstep : ∀ d base bs, (base, bs) ∈ segs → d.length + bs.length ≤ (concatIovecBytes segs).length →
      s.mem.canRead base bs.length = true → s.mem.readBytes base bs.length = bs → (BitVec.ofNat 64 bs.length).toNat = bs.length →
      let s' := execWrite (((mkBase d).writeReg64 Reg.x1 base).writeReg64 Reg.x2 (BitVec.ofNat 64 bs.length))
      s'.status = .Running ∧ s'.readReg64 Reg.x0 = BitVec.ofNat 64 bs.length ∧ { s' with regs := s.regs, pc := s.pc } = mkBase (d ++ bs)) :
    Syscall.standard s = ((mkBase (concatIovecBytes segs)).writeReg64 Reg.x0 (BitVec.ofNat 64 (concatIovecBytes segs).length)).advancePC := by
  rw [svc_dispatch_eq (readReg64_x8 hrb ▸ hnr) rfl]; unfold execWritev execRwvCommon; dsimp only
  rw [readReg64_x1 hrb, readReg32_x2 hrb, hiovcnt, hprobe.1]; dsimp only; rw [hprobe.2]
  simp only [show (0#64 : BitVec 64).slt 0#64 = false from rfl, Bool.false_and, Bool.false_eq_true, ↓reduceIte, Nat.not_lt.mpr hmax_iov]
  by_cases hsegs : segs = []
  · subst hsegs; simp only [List.length_nil, ↓reduceIte]; rw [concatIovecBytes_nil, h0]; rfl
  · have hne0 : segs.length ≠ 0 := fun h => hsegs (List.eq_nil_of_length_eq_zero h)
    have hlen_le : ∀ p ∈ segs, p.2.length ≤ MAX_RW_COUNT := fun p hp => Nat.le_trans (seg_length_le_concatIovecBytes hp) htotal
    have hriov := readIovecs_of_fragPtsTo (bf := fBufs ⊙ bfRest) hmax_iov hlen_le hrel
    simp only [hne0, ↓reduceIte, Nat.not_lt.mpr (hvec_va hsegs), hriov, sum_rawIovec_lengths hlen_le]
    have hany : (segs.map fun p => (p.1, BitVec.ofNat 64 p.2.length)).any (fun p => decide (p.1.toNat + p.2.toNat > USER_VA_LIMIT)) = false :=
      List.any_eq_false.mpr fun q hq => by
        obtain ⟨p, hp, rfl⟩ := List.mem_map.mp hq
        have hto : (BitVec.ofNat 64 p.2.length).toNat = p.2.length := by
          have := hlen_le p hp; have : MAX_RW_COUNT = 0x7ffff000 := rfl; simp only [BitVec.toNat_ofNat]; omega
        dsimp only; rw [hto]; exact mt of_decide_eq_true (Nat.not_lt.mpr (hbufs p hp).1)
    simp only [Nat.not_lt.mpr htotal, ↓reduceIte, hany, Bool.false_eq_true]
    by_cases hz : (concatIovecBytes segs).length = 0
    · simp only [hz, ↓reduceIte]; rw [List.eq_nil_of_length_eq_zero hz, h0]
    · simp only [hz, ↓reduceIte]
      have hrst (d : List (BitVec 8)) (r : RegFile) (p : BitVec 64) : { { mkBase d with regs := r, pc := p } with regs := s.regs, pc := s.pc } = mkBase d := by
        obtain ⟨_, _, _⟩ := hfields d; cases h : mkBase d; simp_all
      have hloop : ∀ (rem : List (BitVec 64 × List (BitVec 8))) (done : List (BitVec 8)) (rCur : RegFile) (pCur : BitVec 64),
          (∀ q ∈ rem, q ∈ segs) → done.length + (concatIovecBytes rem).length ≤ (concatIovecBytes segs).length →
          execIovLoop execWrite s { mkBase done with regs := rCur, pc := pCur } done.length (rem.map fun p => (p.1, BitVec.ofNat 64 p.2.length)) =
            ((mkBase (done ++ concatIovecBytes rem)).writeReg64 Reg.x0 (BitVec.ofNat 64 (done ++ concatIovecBytes rem).length)).advancePC := by
        intro rem; induction rem with | nil => intros; simp [execIovLoop, hrst] | cons p rest ih =>
          rcases p with ⟨base, bs⟩; intro done rCur pCur hsub hbound; have hm : (base, bs) ∈ segs := hsub _ List.mem_cons_self
          have hp_le : bs.length ≤ MAX_RW_COUNT := hlen_le (base, bs) hm; have : MAX_RW_COUNT = 0x7ffff000 := rfl
          have hto : (BitVec.ofNat 64 bs.length).toNat = bs.length := by simp only [BitVec.toNat_ofNat]; omega
          have hslt : (BitVec.ofNat 64 bs.length).slt 0#64 = false := slt_zero64_false_of_lt (by rw [hto]; omega)
          obtain ⟨_, dq, fRest, hf⟩ := hbufs (base, bs) hm; dsimp only at hf
          have hrel_seg : MachineRelProp s (fragPtsTo base dq bs ⊙ (fRest ⊙ fragPtsTo rb.x1 dqIov (encodeIovecs segs) ⊙ bfRest)) := by
            rw [hf] at hrel; exact rel_perm (by ac_rfl) hrel
          obtain ⟨_, hcr, hrd, _⟩ := canRead_and_readBytes_of_fragPtsTo hrel_seg
          have hbs_le : done.length + bs.length ≤ (concatIovecBytes segs).length := by simp only [concatIovecBytes_cons, List.length_append] at hbound; omega
          obtain ⟨hs'_run, hs'_x0, hs'_base⟩ := hstep done base bs hm hbs_le hcr hrd hto
          let sOut := execWrite (((mkBase done).writeReg64 Reg.x1 base).writeReg64 Reg.x2 (BitVec.ofNat 64 bs.length))
          have hsOut_eq : sOut = { mkBase (done ++ bs) with regs := sOut.regs, pc := sOut.pc } := by rw [← hs'_base]
          simp only [List.map_cons, execIovLoop, hrst]; change (match sOut.status with | .Running => _ | _ => _) = _
          rw [hs'_run]; dsimp only; rw [hs'_x0, hslt, hto]; simp only [Bool.false_eq_true, ↓reduceIte, Nat.lt_irrefl]
          change execIovLoop execWrite s sOut (done.length + bs.length) _ = _
          rw [hsOut_eq, show done.length + bs.length = (done ++ bs).length by simp, ih (done ++ bs) sOut.regs sOut.pc
            (fun q hq => hsub q (List.mem_cons_of_mem _ hq)) (by simp only [concatIovecBytes_cons, List.length_append] at hbound ⊢; omega)]
          simp [List.append_assoc]
      have hl0 := hloop segs [] s.regs s.pc (fun _ h => h) (by simp)
      rw [show { mkBase [] with regs := s.regs, pc := s.pc } = s by rw [h0]] at hl0
      cases hfds : s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
      | none => simpa using hl0
      | some d => rw [hfds] at hpos_ok; dsimp only at hpos_ok; simp only [hpos_ok, Bool.false_eq_true, ↓reduceIte]; simpa using hl0
private theorem execWrite_stdio_step {s : State} {st : OutputStream} {base count : BitVec 64} {bs : List (BitVec 8)}
    (hfd : (s.readReg32 Reg.x0 = 1#32 ∧ st = .stdout) ∨ (s.readReg32 Reg.x0 = 2#32 ∧ st = .stderr))
    (hx1 : s.readReg64 Reg.x1 = base) (hx2 : s.readReg64 Reg.x2 = count) (hlen : count.toNat = bs.length)
    (hmax : bs.length ≤ MAX_RW_COUNT) (hva_buf : base.toNat + bs.length ≤ USER_VA_LIMIT)
    (hcr : s.mem.canRead base bs.length = true) (hrd : s.mem.readBytes base bs.length = bs) :
    execWrite s = ((s.appendTrace (TraceEvent.ofBytes st bs)).writeReg64 Reg.x0 count).advancePC := by
  unfold execWrite; rw [hx1, hx2]
  by_cases h0 : count = 0#64
  · have hbs : bs = [] := List.eq_nil_of_length_eq_zero (by simpa [h0] using hlen.symm); subst h0; subst hbs
    have hb : ¬ USER_VA_LIMIT < base.toNat := Nat.not_lt.mpr (by simpa using hva_buf)
    rcases hfd with ⟨hx0, rfl⟩ | ⟨hx0, rfl⟩ <;> (rw [hx0]; simp [hb, CpuState.appendTrace, TraceEvent.ofBytes])
  · have hva_f : decide (base.toNat + count.toNat > USER_VA_LIMIT) = false := by
      rw [hlen]; exact decide_eq_false (Nat.not_lt.mpr hva_buf)
    have hmin : min count.toNat MAX_RW_COUNT = bs.length := by rw [hlen]; exact Nat.min_eq_left hmax
    have hcnt : BitVec.ofNat 64 bs.length = count := by rw [← hlen, BitVec.ofNat_toNat, BitVec.setWidth_eq]
    rcases hfd with ⟨hx0, rfl⟩ | ⟨hx0, rfl⟩ <;>
      (rw [hx0]; dsimp only; simp only [show (1#32 : BitVec 32).slt 0#32 = false from rfl,
        show (2#32 : BitVec 32).slt 0#32 = false from rfl,
        show ((1#32 : BitVec 32).zeroExtend 64 == 1#64) = true from rfl,
        show ((2#32 : BitVec 32).zeroExtend 64 == 1#64) = false from rfl,
        show ((2#32 : BitVec 32).zeroExtend 64 == 2#64) = true from rfl,
        Bool.true_or, Bool.false_or, ↓reduceIte, hva_f, Bool.false_eq_true, beq_false_of_ne h0,
        hmin, hcr, hrd, hcnt]; rfl)
private theorem machineRelProp_appendTrace_stdout {s : State} {outBytes bs : List (BitVec 8)} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragStdout outBytes ⊙ bf)) :
    MachineRelProp (s.appendTrace (TraceEvent.ofBytes .stdout bs)) (fragStdout (outBytes ++ bs) ⊙ bf) := by
  rcases hrel with ⟨r0, r1, r2, r3, r4, r5, r6, r7, r8, r9, hr_so, hr_se, r12, r13, r14, r15, r16, r17, r18⟩
  obtain ⟨hbf_so, hso_eq⟩ := exclOptRel_op_some_frame_none (v := outBytes) (fo := bf.stdout) hr_so
  refine ⟨r0, r1, r2, r3, r4, r5, r6, r7, r8, r9, ?_, ?_, r12, r13, r14, r15, r16, r17, r18⟩
  · show ExclOptRel (fun r => ProcessOutcome.traceStreamBytes .stdout (s.trace ++ _) = r) ((fragStdout (outBytes ++ bs)).stdout • bf.stdout)
    rw [hbf_so, traceStreamBytes_append, hso_eq, traceStreamBytes_ofBytes_self]; rfl
  · change ExclOptRel (fun r => ProcessOutcome.traceStreamBytes .stderr (s.trace ++ _) = r) bf.stderr
    rw [traceStreamBytes_append, traceStreamBytes_ofBytes_ne rfl bs, List.append_nil]; exact hr_se
private theorem machineRelProp_appendTrace_stderr {s : State} {errBytes bs : List (BitVec 8)} {bf : MachineFrag}
    (hrel : MachineRelProp s (fragStderr errBytes ⊙ bf)) :
    MachineRelProp (s.appendTrace (TraceEvent.ofBytes .stderr bs)) (fragStderr (errBytes ++ bs) ⊙ bf) := by
  rcases hrel with ⟨r0, r1, r2, r3, r4, r5, r6, r7, r8, r9, hr_so, hr_se, r12, r13, r14, r15, r16, r17, r18⟩
  obtain ⟨hbf_se, hse_eq⟩ := exclOptRel_op_some_frame_none (v := errBytes) (fo := bf.stderr) hr_se
  refine ⟨r0, r1, r2, r3, r4, r5, r6, r7, r8, r9, ?_, ?_, r12, r13, r14, r15, r16, r17, r18⟩
  · change ExclOptRel (fun r => ProcessOutcome.traceStreamBytes .stdout (s.trace ++ _) = r) bf.stdout
    rw [traceStreamBytes_append, traceStreamBytes_ofBytes_ne rfl bs, List.append_nil]; exact hr_so
  · show ExclOptRel (fun r => ProcessOutcome.traceStreamBytes .stderr (s.trace ++ _) = r) ((fragStderr (errBytes ++ bs)).stderr • bf.stderr)
    rw [hbf_se, traceStreamBytes_append, hse_eq, traceStreamBytes_ofBytes_self]; rfl

private theorem step_sys_writev_stdio_aux {pc : BitVec 64} {rb : MachineRegs} {fd32 : BitVec 32} {fd64 : BitVec 64}
    {st : OutputStream} {fStream : List (BitVec 8) → MachineFrag} {dqFd dqIov : Iris.DFrac} {desc : FdEntry}
    {streamBytes : List (BitVec 8)} {segs : List (BitVec 64 × List (BitVec 8))} {fBufs : MachineFrag}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_WRITEV) (hfd : rb.x0.truncate 32 = fd32)
    (hfd_st : (fd32 = 1#32 ∧ fd64 = 1#64 ∧ st = .stdout) ∨ (fd32 = 2#32 ∧ fd64 = 2#64 ∧ st = .stderr))
    (hUpd : ∀ {s : State} {bf : MachineFrag} {bs : List (BitVec 8)},
      MachineRelProp s (fStream streamBytes ⊙ bf) → MachineRelProp (s.appendTrace (TraceEvent.ofBytes st bs)) (fStream (streamBytes ++ bs) ⊙ bf))
    (hiovcnt : (rb.x2.truncate 32).toNat = segs.length) (hmax_iov : segs.length ≤ UIO_MAXIOV)
    (hvec_va : segs ≠ [] → rb.x1.toNat + 16 * segs.length ≤ USER_VA_LIMIT) (htotal : (concatIovecBytes segs).length ≤ MAX_RW_COUNT)
    (hbufs : RawIovecReadable fBufs segs) (hdesc : desc.kind ≠ .localFile ∨ desc.offset + (concatIovecBytes segs).length ≤ MAX_LFS_FILESIZE) :
    let written := concatIovecBytes segs
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd64 dqFd desc) ∗ ownFrag (fStream streamBytes) ∗ ownFrag (fragPtsTo rb.x1 dqIov (encodeIovecs segs)) ∗ ownFrag fBufs)
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 written.length }) ∗ ownFrag (fragFdOwn fd64 dqFd desc) ∗ ownFrag (fStream (streamBytes ++ written)) ∗ ownFrag (fragPtsTo rb.x1 dqIov (encodeIovecs segs)) ∗ ownFrag fBufs) := by
  dsimp only; let written := concatIovecBytes segs; let iovFrag := fragPtsTo rb.x1 dqIov (encodeIovecs segs)
  refine rawStepAt4_of_frag (b := fragRegs rb ⊙ fragFdOwn fd64 dqFd desc ⊙ fStream streamBytes ⊙ iovFrag ⊙ fBufs)
    halign decode_svc0Word (by simp only [ownFrag_op]; exact .rfl) fun s hrun hpc hrel_b => ?_
  have hne0 : fd64 ≠ 0#64 := by rcases hfd_st with ⟨_, rfl, _⟩ | ⟨_, rfl, _⟩ <;> decide
  have hrb := regs_of_fragRegs (bf := fragFdOwn fd64 dqFd desc ⊙ fStream streamBytes ⊙ iovFrag ⊙ fBufs) hrel_b
  have hsfd := fdEntry_of_fragFdOwn hne0 (bf := fragRegs rb ⊙ fStream streamBytes ⊙ iovFrag ⊙ fBufs) (rel_perm (by ac_rfl) hrel_b)
  have hx0_st : (s.readReg32 Reg.x0 = 1#32 ∧ st = .stdout) ∨ (s.readReg32 Reg.x0 = 2#32 ∧ st = .stderr) :=
    hfd_st.imp (fun ⟨h1, _, h3⟩ => ⟨(readReg32_x0 hrb).trans (hfd.trans h1), h3⟩) (fun ⟨h1, _, h3⟩ => ⟨(readReg32_x0 hrb).trans (hfd.trans h1), h3⟩)
  have hx0_ze : (s.readReg32 Reg.x0).zeroExtend 64 = fd64 := by rcases hfd_st with ⟨rfl, rfl, _⟩ | ⟨rfl, rfl, _⟩ <;> simp [readReg32_x0 hrb, hfd]
  let sp := (s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64
  have hprobe : (execWrite sp).status = .Running ∧ (execWrite sp).readReg64 Reg.x0 = 0#64 := by
    rw [execWrite_stdio_step (s := sp) (base := 0#64) (count := 0#64) (bs := []) hx0_st rfl rfl rfl (by decide) (by decide) rfl rfl]; exact ⟨hrun, rfl⟩
  have hpos_ok : (match s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
      | some d => d.kind == .localFile && decide (d.offset + written.length > MAX_LFS_FILESIZE) | none => false) = false := by
    rw [hx0_ze, hsfd]; dsimp only [written]; rcases hdesc with hnk | hlfs
    · cases hk : desc.kind <;> first | exact absurd hk hnk | rfl
    · rw [decide_eq_false (Nat.not_lt.mpr hlfs), Bool.and_false]
  let mkBase := fun d => s.appendTrace (TraceEvent.ofBytes st d)
  have hstd : Syscall.standard s = ((mkBase written).writeReg64 Reg.x0 (BitVec.ofNat 64 written.length)).advancePC := by
    refine execWritev_of_mkBase (bfRest := fragRegs rb ⊙ fragFdOwn fd64 dqFd desc ⊙ fStream streamBytes) hrb hnr
      (rel_perm (by dsimp only [iovFrag]; ac_rfl) hrel_b) hiovcnt hmax_iov hvec_va htotal hbufs hpos_ok mkBase
      (by cases s; simp [mkBase, CpuState.appendTrace, TraceEvent.ofBytes]) (fun _ => ⟨hrun, rfl, rfl⟩) hprobe fun d base bs hm _ hcr hrd hto => ?_
    rw [execWrite_stdio_step (s := ((mkBase d).writeReg64 Reg.x1 base).writeReg64 Reg.x2 (BitVec.ofNat 64 bs.length)) (bs := bs) hx0_st rfl rfl hto
      (Nat.le_trans (seg_length_le_concatIovecBytes hm) htotal) (hbufs (base, bs) hm).1 hcr hrd]
    exact ⟨by simp [mkBase, CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, hrun], rfl,
      by cases s; simp [mkBase, CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, TraceEvent.ofBytes, List.map_append, List.append_assoc]⟩
  rw [evalInst_svc_nomem hstd rfl rfl rfl]
  refine ⟨hrun, by simp [mkBase, CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, hpc],
    fragRegs { rb with x0 := BitVec.ofNat 64 written.length } ⊙ fragFdOwn fd64 dqFd desc ⊙ fStream (streamBytes ++ written) ⊙ iovFrag ⊙ fBufs,
    fun bf hrel => ?_, by simp only [ownFrag_op]; exact .rfl⟩
  have h1 := hUpd (bs := written) (bf := fragRegs rb ⊙ fragFdOwn fd64 dqFd desc ⊙ iovFrag ⊙ fBufs ⊙ bf) (rel_perm (by ac_rfl) hrel)
  exact rel_perm (by ac_rfl) (upd_regs_writeX0_adv
    (bf := fragFdOwn fd64 dqFd desc ⊙ fStream (streamBytes ++ written) ⊙ iovFrag ⊙ fBufs ⊙ bf) hrb (rel_perm (by ac_rfl) h1))

/-- `SYS_writev` (`66`) on `stdout` (`W0 = 1`) over `segs` backed by `RawIovecReadable fBufs segs`. -/
theorem step_sys_writev_stdout_raw {pc : BitVec 64} {rb : MachineRegs} {dqFd dqIov : Iris.DFrac} {desc : FdEntry}
    {outBytes : List (BitVec 8)} {segs : List (BitVec 64 × List (BitVec 8))} {fBufs : MachineFrag}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_WRITEV) (hfd : rb.x0.truncate 32 = 1#32)
    (hiovcnt : (rb.x2.truncate 32).toNat = segs.length) (hmax_iov : segs.length ≤ UIO_MAXIOV)
    (hvec_va : segs ≠ [] → rb.x1.toNat + 16 * segs.length ≤ USER_VA_LIMIT) (htotal : (concatIovecBytes segs).length ≤ MAX_RW_COUNT)
    (hbufs : RawIovecReadable fBufs segs) (hdesc : desc.kind ≠ .localFile ∨ desc.offset + (concatIovecBytes segs).length ≤ MAX_LFS_FILESIZE := by decide) :
    let written := concatIovecBytes segs
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn 1#64 dqFd desc) ∗ ownFrag (fragStdout outBytes) ∗ ownFrag (fragPtsTo rb.x1 dqIov (encodeIovecs segs)) ∗ ownFrag fBufs)
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 written.length }) ∗ ownFrag (fragFdOwn 1#64 dqFd desc) ∗ ownFrag (fragStdout (outBytes ++ written)) ∗ ownFrag (fragPtsTo rb.x1 dqIov (encodeIovecs segs)) ∗ ownFrag fBufs) :=
  step_sys_writev_stdio_aux halign hnr hfd (.inl ⟨rfl, rfl, rfl⟩) machineRelProp_appendTrace_stdout hiovcnt hmax_iov hvec_va htotal hbufs hdesc

/-- `SYS_writev` (`66`) on `stderr` (`W0 = 2`) over `segs` backed by `RawIovecReadable fBufs segs`. -/
theorem step_sys_writev_stderr_raw {pc : BitVec 64} {rb : MachineRegs} {dqFd dqIov : Iris.DFrac} {desc : FdEntry}
    {errBytes : List (BitVec 8)} {segs : List (BitVec 64 × List (BitVec 8))} {fBufs : MachineFrag}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_WRITEV) (hfd : rb.x0.truncate 32 = 2#32)
    (hiovcnt : (rb.x2.truncate 32).toNat = segs.length) (hmax_iov : segs.length ≤ UIO_MAXIOV)
    (hvec_va : segs ≠ [] → rb.x1.toNat + 16 * segs.length ≤ USER_VA_LIMIT) (htotal : (concatIovecBytes segs).length ≤ MAX_RW_COUNT)
    (hbufs : RawIovecReadable fBufs segs) (hdesc : desc.kind ≠ .localFile ∨ desc.offset + (concatIovecBytes segs).length ≤ MAX_LFS_FILESIZE := by decide) :
    let written := concatIovecBytes segs
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn 2#64 dqFd desc) ∗ ownFrag (fragStderr errBytes) ∗ ownFrag (fragPtsTo rb.x1 dqIov (encodeIovecs segs)) ∗ ownFrag fBufs)
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 written.length }) ∗ ownFrag (fragFdOwn 2#64 dqFd desc) ∗ ownFrag (fragStderr (errBytes ++ written)) ∗ ownFrag (fragPtsTo rb.x1 dqIov (encodeIovecs segs)) ∗ ownFrag fBufs) :=
  step_sys_writev_stdio_aux halign hnr hfd (.inr ⟨rfl, rfl, rfl⟩) machineRelProp_appendTrace_stderr hiovcnt hmax_iov hvec_va htotal hbufs hdesc

/-- `SYS_writev` (`66`) on an open writable non-append `.localFile` descriptor. -/
theorem step_sys_writev_file_raw {pc : BitVec 64} {rb : MachineRegs} {fd : BitVec 64} {dqIov : Iris.DFrac} {desc : FdEntry}
    {entries : FsPath → Option FsEntry} {content : List (BitVec 8)} {segs : List (BitVec 64 × List (BitVec 8))} {fBufs : MachineFrag}
    (halign : pc.toNat % 4 = 0) (hnr : rb.x8 = SYS_WRITEV) (hfd : (rb.x0.truncate 32).zeroExtend 64 = fd)
    (hfd_3 : 3 ≤ fd.toNat) (hfd_lt : fd.toNat < FsState.maxOpenFds) (hkind : desc.kind = .localFile)
    (hwritable : desc.accMode.canWrite = true) (happend : desc.append = false) (hpath : (normalizePath desc.path).isEmpty = false)
    (hfile : entries (normalizePath desc.path) = some (.file content)) (hiovcnt : (rb.x2.truncate 32).toNat = segs.length)
    (hmax_iov : segs.length ≤ UIO_MAXIOV) (hvec_va : segs ≠ [] → rb.x1.toNat + 16 * segs.length ≤ USER_VA_LIMIT)
    (htotal : (concatIovecBytes segs).length ≤ MAX_RW_COUNT) (hsafe : desc.offset + (concatIovecBytes segs).length ≤ FS_SAFE_MAX_FILESIZE)
    (hbufs : RawIovecReadable fBufs segs) :
    let written := concatIovecBytes segs; let normPath := normalizePath desc.path; let newContent := spliceFileWrite content desc.offset written
    RawStepAt4 0xd4000001#32 pc
      iprop(ownFrag (fragRegs rb) ∗ ownFrag (fragFdOwn fd (.own 1) desc) ∗ ownFrag (fragFsEntries (.own 1) entries) ∗ ownFrag (fragPtsTo rb.x1 dqIov (encodeIovecs segs)) ∗ ownFrag fBufs)
      iprop(ownFrag (fragRegs { rb with x0 := BitVec.ofNat 64 written.length }) ∗ ownFrag (fragFdOwn fd (.own 1) { desc with offset := desc.offset + written.length }) ∗
            ownFrag (fragFsEntries (.own 1) (updateFsEntries entries normPath (some (.file newContent)))) ∗ ownFrag (fragPtsTo rb.x1 dqIov (encodeIovecs segs)) ∗ ownFrag fBufs) := by
  dsimp only; let written := concatIovecBytes segs; let iovFrag := fragPtsTo rb.x1 dqIov (encodeIovecs segs)
  rw [← ownFrag_op iovFrag fBufs]; refine step_sys_file_splice_raw halign hfd_3 fun s _ hrun hrb hsfd hentries hrel_m => ?_
  have hslt0 := slt_zero32_false_of_zeroExtend64 hfd (by have : FsState.maxOpenFds = 1024 := rfl; omega)
  have hx0_slt : (s.readReg32 Reg.x0).slt 0#32 = false := readReg32_x0 hrb ▸ hslt0
  have hx0_fd : (s.readReg32 Reg.x0).zeroExtend 64 = fd := readReg32_x0 hrb ▸ hfd
  have hlfs : desc.offset + (concatIovecBytes segs).length ≤ MAX_LFS_FILESIZE := Nat.le_trans hsafe (by decide)
  let sp := (s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64
  have hpr := eval_execWrite_file (s := sp) (buf := 0#64) (count := 0#64) (writeBytes := []) hx0_slt hx0_fd hfd_3 rfl rfl hsfd hentries hkind hwritable happend hpath hfile
    rfl (by simp; omega) (fun h => absurd rfl h) (by decide) (by decide) (fun h => absurd rfl h)
  have hpos_ok : (match s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
      | some d => d.kind == .localFile && decide (d.offset + written.length > MAX_LFS_FILESIZE) | none => false) = false := by
    rw [hx0_fd, hsfd]; dsimp only [written]; rw [decide_eq_false (Nat.not_lt.mpr hlfs), Bool.and_false]
  let mkBase := fun d => fileLoopBase s entries fd desc (spliceFileWrite content desc.offset d) (desc.offset + d.length) (TraceEvent.ofBytes (.fd fd) d)
  refine execWritev_of_mkBase (bfRest := fragRegs rb ⊙ fragFdOwn fd (.own 1) desc ⊙ fragFsEntries (.own 1) entries) hrb hnr
    (rel_perm (by dsimp only [iovFrag]; ac_rfl) hrel_m) hiovcnt hmax_iov hvec_va htotal hbufs hpos_ok mkBase
    (by dsimp only [mkBase]; simp only [spliceFileWrite_nil, List.length_nil, Nat.add_zero, TraceEvent.ofBytes, List.map_nil]; exact fileLoopBase_init hsfd hentries hfile)
    (fun _ => ⟨hrun, rfl, rfl⟩) ⟨by rw [hpr]; exact hrun, by rw [hpr]; rfl⟩ fun d base bs hm hbs_le hcr hrd hto => ?_
  let lenBv := BitVec.ofNat 64 bs.length; let stIn := ((mkBase d).writeReg64 Reg.x1 base).writeReg64 Reg.x2 lenBv
  rw [eval_execWrite_file (s := stIn) (fd := fd) (buf := base) (count := lenBv) (desc := { desc with offset := desc.offset + d.length })
    (entries := updateFsEntries entries (normalizePath desc.path) (some (.file (spliceFileWrite content desc.offset d))))
    (content := spliceFileWrite content desc.offset d) (writeBytes := bs) hx0_slt hx0_fd hfd_3 rfl rfl
    (by simp [stIn, mkBase, fileLoopBase, CpuState.fs, CpuState.writeReg64, CpuState.appendTrace, CpuState.setFs, FsState.setFd])
    (by simp [stIn, mkBase, fileLoopBase, CpuState.fs, CpuState.writeReg64, CpuState.appendTrace, CpuState.setFs, FsState.setFd])
    hkind hwritable happend hpath (updateFsEntries_self _ _ _) hto.symm (by dsimp only at *; omega) (fun _ => by dsimp only at *; omega)
    (Nat.le_trans (seg_length_le_concatIovecBytes hm) htotal) (hbufs (base, bs) hm).1 (fun _ => ⟨hto ▸ hcr, hto ▸ hrd⟩)]
  refine ⟨by simp [stIn, mkBase, fileLoopBase, CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, CpuState.setFs, hrun], rfl, ?_⟩
  dsimp only [stIn, mkBase, fileLoopBase, CpuState.fs, CpuState.advancePC, CpuState.writeReg64, CpuState.appendTrace, CpuState.setFs, FsState.setFd]
  simp only [updateFsEntries_idem, spliceFileWrite_append, List.length_append, Nat.add_assoc, TraceEvent.ofBytes, List.map_append, List.append_assoc]
  congr 3; funext k; by_cases hk : k = fd <;> simp [hk]

end Carbon
