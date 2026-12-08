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
# Pure Oracle, VFS, & Vectored I/O Syscall Payload Helpers (`ProofLib.Core.SyscallFsDefs`)

- **Layer / Role**: Untrusted pure helper library (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Pure pathname, flag-mask, `FsState` directory-tree update, file-splice, `lseek`
  offset, `timespec`/`stat` serialization length, and `struct iovec` encoding helpers shared
  between `ProofLib.Core.ModelOracleSyscalls`, `ProofLib.Core.ModelFileSyscalls`, and public
  `ProofLib.Logic`.
-/

set_option autoImplicit false

@[expose] public section

namespace Carbon

open Arm64 Arm64.Process

/-! ## 1. `timespec`, `stat`, & `lseek` Helpers -/

@[simp] theorem length_encodeTimespec (ts : Timespec) :
    (encodeTimespec ts).length = 16 := by
  simp [encodeTimespec, leBytes64]

@[simp] theorem length_encodeLinuxStat (e : FsEntry) :
    (encodeLinuxStat e).length = 128 := by
  cases e <;> simp [encodeLinuxStat, leBytes64, leBytes32]

/-- Linux AArch64 `lseek` `SEEK_SET` (`0`) `whence` constant (seek relative to start of file). -/
def SEEK_SET_W32 : BitVec 32 := 0#32
/-- Linux AArch64 `lseek` `SEEK_CUR` (`1`) `whence` constant (seek relative to current file offset). -/
def SEEK_CUR_W32 : BitVec 32 := 1#32
/-- Linux AArch64 `lseek` `SEEK_END` (`2`) `whence` constant (seek relative to end of file). -/
def SEEK_END_W32 : BitVec 32 := 2#32

/-- Base byte offset selected by `execLseek` for `(entries, desc, whence)`. -/
def lseekBaseOffset (entries : FsPath → Option FsEntry) (desc : FdEntry)
    (whence : BitVec 32) : Option Nat :=
  if whence == SEEK_SET_W32 then some 0
  else if whence == SEEK_CUR_W32 then some desc.offset
  else if whence == SEEK_END_W32 then
    some (({ entries := entries } : FsState).fileBytes desc.path).length
  else none

theorem zeroExtend_truncate32_of_lt {x : BitVec 64} (h : x.toNat < 2 ^ 32) :
    (x.truncate 32).zeroExtend 64 = x := by
  apply BitVec.eq_of_toNat_eq
  have h64 : x.toNat < 2 ^ 64 := by omega
  simp [Nat.mod_eq_of_lt h, Nat.mod_eq_of_lt h64]

/-! ## 2. Pure Pathname, `openat` Flag, & `FsState` Update Helpers -/

/-- Decode non-NUL user pathname bytes into the `String` produced by `Arm64.readCString`. -/
def cStringOfBytes (pathBytes : List (BitVec 8)) : String :=
  String.ofList (pathBytes.map fun b => Char.ofNat b.toNat)

@[simp] theorem cStringOfBytes_nil : cStringOfBytes [] = "" := rfl

/-- Auxiliary non-mode `openat` flag bits (`O_CLOEXEC`, `O_LARGEFILE`, `O_NOCTTY`, `O_NONBLOCK`, `O_NOFOLLOW`). -/
def OPEN_AUX_MASK : BitVec 32 :=
  O_CLOEXEC_W32 ||| O_LARGEFILE_W32 ||| O_NOCTTY_W32 ||| O_NONBLOCK_W32 ||| O_NOFOLLOW_W32

/-- Base `openat` flag combination `O_WRONLY | O_CREAT | O_TRUNC` (`0x241`). -/
def OPEN_WRONLY_CREAT_TRUNC_BASE : BitVec 32 :=
  1#32 ||| O_CREAT_W32 ||| O_TRUNC_W32

/-- Valid working-directory-relative regular-file pathname for `AT_FDCWD` `openat`. -/
def ValidRelFilePath (rawPath : String) : Prop :=
  rawPath.isEmpty = false ∧
  hasLeadingSlash rawPath = false ∧
  hasDotDot rawPath = false ∧
  trailingDir rawPath = false ∧
  (normalizePath rawPath).isEmpty = false

/-- Update canonical VFS directory-tree map `entries` at `p` (matching `(fs.setEntry p val).entries`). -/
def updateFsEntries (entries : FsPath → Option FsEntry) (p : FsPath) (val : Option FsEntry) :
    FsPath → Option FsEntry :=
  fun q => if q == p then val else entries q

@[simp] theorem updateFsEntries_self (entries : FsPath → Option FsEntry) (p : FsPath)
    (val : Option FsEntry) :
    updateFsEntries entries p val p = val := by
  simp [updateFsEntries]

@[simp] theorem updateFsEntries_ne (entries : FsPath → Option FsEntry) {p q : FsPath}
    (val : Option FsEntry) (hne : q ≠ p) :
    updateFsEntries entries p val q = entries q := by
  simp [updateFsEntries, beq_false_of_ne hne]

theorem updateFsEntries_eq_self {entries : FsPath → Option FsEntry} {p : FsPath}
    {val : Option FsEntry} (h : entries p = val) :
    updateFsEntries entries p val = entries := by
  funext q; by_cases hq : q = p <;> simp [updateFsEntries, hq, h]

@[simp] theorem updateFsEntries_idem (entries : FsPath → Option FsEntry) (p : FsPath)
    (v1 v2 : Option FsEntry) :
    updateFsEntries (updateFsEntries entries p v1) p v2 = updateFsEntries entries p v2 := by
  funext q; by_cases hq : q = p <;> simp [updateFsEntries, hq]

/-- File byte update produced by a non-append `.localFile` `write` or `writev` of `src` at `pos`. -/
def spliceFileWrite (old : List (BitVec 8)) (pos : Nat) (src : List (BitVec 8)) :
    List (BitVec 8) :=
  if src.isEmpty then old else writeFileBytes old pos src

@[simp] theorem spliceFileWrite_nil (old : List (BitVec 8)) (pos : Nat) :
    spliceFileWrite old pos [] = old := rfl

@[simp] theorem spliceFileWrite_of_ne_nil (old : List (BitVec 8)) (pos : Nat)
    {src : List (BitVec 8)} (h : src ≠ []) :
    spliceFileWrite old pos src = writeFileBytes old pos src := by
  cases src with
  | nil => contradiction
  | cons _ _ => rfl

theorem spliceFileWrite_eq_writeFileBytes_of_le {old : List (BitVec 8)} {pos : Nat}
    (h : pos ≤ old.length) (src : List (BitVec 8)) :
    spliceFileWrite old pos src = writeFileBytes old pos src := by
  cases src with
  | nil => simp [spliceFileWrite, writeFileBytes, h]
  | cons _ _ => rfl

theorem spliceFileWrite_append (old : List (BitVec 8)) (pos : Nat) (bs1 bs2 : List (BitVec 8)) :
    spliceFileWrite (spliceFileWrite old pos bs1) (pos + bs1.length) bs2 =
      spliceFileWrite old pos (bs1 ++ bs2) := by
  cases bs1 with
  | nil => simp
  | cons b1 r1 =>
    cases bs2 with
    | nil => simp
    | cons b2 r2 =>
      simp only [spliceFileWrite, List.isEmpty_cons, Bool.false_eq_true, ↓reduceIte,
        List.cons_append, writeFileBytes]
      let pre := if pos ≤ old.length then old.take pos else old ++ List.replicate (pos - old.length) 0#8
      have hpre_len : pre.length = pos := by
        by_cases hp : pos ≤ old.length <;> simp [pre, hp] <;> omega
      let p1 := pre ++ (b1 :: r1)
      have hp1_len : p1.length = pos + (b1 :: r1).length := by simp [p1, hpre_len]
      have hw1_le : pos + (b1 :: r1).length ≤ (p1 ++ old.drop (pos + (b1 :: r1).length)).length := by
        simp [hp1_len]
      change (if pos + (b1 :: r1).length ≤ (p1 ++ old.drop (pos + (b1 :: r1).length)).length then
          (p1 ++ old.drop (pos + (b1 :: r1).length)).take (pos + (b1 :: r1).length) else _) ++
          (b2 :: r2) ++
          (p1 ++ old.drop (pos + (b1 :: r1).length)).drop (pos + (b1 :: r1).length + (b2 :: r2).length) =
        pre ++ (b1 :: (r1 ++ b2 :: r2)) ++ old.drop (pos + (b1 :: (r1 ++ b2 :: r2)).length)
      simp only [hw1_le, ↓reduceIte]
      rw [show pos + (b1 :: r1).length = p1.length from hp1_len.symm,
        List.take_append_of_le_length (Nat.le_refl _), List.take_length,
        List.drop_append, List.drop_eq_nil_of_le (by omega), List.nil_append,
        show p1.length + (b2 :: r2).length - p1.length = (b2 :: r2).length by omega,
        List.drop_drop, hp1_len,
        show pos + (b1 :: r1).length + (b2 :: r2).length =
          pos + (b1 :: (r1 ++ b2 :: r2)).length by simp [List.length_append]; omega]
      simp only [p1, List.append_assoc, List.cons_append]

/-! ## 3. `struct iovec` Serialization & Payload Concatenation -/

/-- Serialize `(base, bytes)` segments into contiguous 16-byte Linux AArch64 `struct iovec` entries. -/
def encodeIovecs (segs : List (BitVec 64 × List (BitVec 8))) : List (BitVec 8) :=
  segs.flatMap fun p => leBytes64 p.1 ++ leBytes64 (BitVec.ofNat 64 p.2.length)

@[simp] theorem encodeIovecs_nil : encodeIovecs [] = [] := rfl

@[simp] theorem encodeIovecs_cons (base : BitVec 64) (bs : List (BitVec 8))
    (rest : List (BitVec 64 × List (BitVec 8))) :
    encodeIovecs ((base, bs) :: rest) =
      leBytes64 base ++ leBytes64 (BitVec.ofNat 64 bs.length) ++ encodeIovecs rest := by
  simp [encodeIovecs, List.append_assoc]

@[simp] theorem length_encodeIovecs (segs : List (BitVec 64 × List (BitVec 8))) :
    (encodeIovecs segs).length = 16 * segs.length := by
  induction segs with
  | nil => rfl
  | cons p rest ih =>
    rcases p with ⟨base, bs⟩
    rw [encodeIovecs_cons, List.length_append, List.length_append,
      Carbon.Pure.leBytes64_length, Carbon.Pure.leBytes64_length, ih, List.length_cons]
    omega

/-- Concatenated payload bytes across all segments of an `iovec` list. -/
def concatIovecBytes (segs : List (BitVec 64 × List (BitVec 8))) : List (BitVec 8) :=
  segs.flatMap Prod.snd

@[simp] theorem concatIovecBytes_nil : concatIovecBytes [] = [] := rfl

@[simp] theorem concatIovecBytes_cons (base : BitVec 64) (bs : List (BitVec 8))
    (rest : List (BitVec 64 × List (BitVec 8))) :
    concatIovecBytes ((base, bs) :: rest) = bs ++ concatIovecBytes rest := rfl

theorem concatIovecBytes_append (s1 s2 : List (BitVec 64 × List (BitVec 8))) :
    concatIovecBytes (s1 ++ s2) = concatIovecBytes s1 ++ concatIovecBytes s2 := by
  simp [concatIovecBytes, List.flatMap_append]

end Carbon
