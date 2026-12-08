/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Logic
public import ProofLib.Object.ElfSlice
public import ProofLib.Pure.Bytes

/-!
# Whole-Binary ELF Process Initialization & `execve(2)` Stack Layout (`ProofLib.Process.ElfInit`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib:Proof`, whole-binary process bridge).
- **Purpose & Key Exports**:
  1. Static ELF64 header summary extractors (`computePhdrAndBrk`,
     `checkElfHeaderAndParse`), `ElfImage.loadState` non-vacuity (`loadState_ok_of_valid`), and
     whole-binary `ElfRunsTo` / `ElfCorrect` / `ElfSafe` adequacy bridges
     (`elfRunsTo_of_loadState_reaches`, `elfRunsTo_of_loadState_execAt`).
  2. Batch disjoint `memPool` carving (`memPool_split_at_bound`, `memPool_carve_below`,
     `memPool_carve_ranges`, `memPool_carve_above`) and `ObjLink` ELF slice bridges to `codeAt` and
     `ptsTo`.
  3. Binary-independent persistent Linux AArch64 `execve(2)` initial stack layout
     (`ExecveStackLayout`, `scanAuxvPairs`) and whole-state extraction (`loadState_stack_extract`,
     `loadState_world_init`).
-/

public section

namespace Carbon.Process

open Arm64 Arm64.Process

/-! ## 1. Pure `C`-String Packing & `execve(2)` Stack Geometry -/

/-- Canonical NUL-terminated `"aarch64\0"` platform string placed at `AT_PLATFORM`. -/
@[expose] def platformCStringBytes : List (BitVec 8) :=
  [0x61#8, 0x61#8, 0x72#8, 0x63#8, 0x68#8, 0x36#8, 0x34#8, 0x00#8]

/-- Initial architectural register bank after `ELF_PLAT_INIT`: `sp` set, all GPRs/SIMD/flags zero. -/
@[expose] def initMachineRegs (sp : BitVec 64) : MachineRegs :=
  { sp := sp }

/-- Total byte length of NUL-terminated byte strings in `strs`. -/
def cstrTotalBytes : List (List (BitVec 8)) → Nat
  | [] => 0
  | s :: ss => (s.length + 1) + cstrTotalBytes ss

/-- Concatenated NUL-terminated byte strings for `strs`. -/
def cstrFlatBytes : List (List (BitVec 8)) → List (BitVec 8)
  | [] => []
  | s :: ss => (s ++ [0#8]) ++ cstrFlatBytes ss

/-- Virtual addresses of each NUL-terminated string when packed sequentially from `baseAddr + off`. -/
def cstrAddrsFrom (baseAddr : BitVec 64) (off : Nat) : List (List (BitVec 8)) → List (BitVec 64)
  | [] => []
  | s :: ss => (baseAddr + BitVec.ofNat 64 off) :: cstrAddrsFrom baseAddr (off + (s.length + 1)) ss

private theorem foldl_cstr_len_paren (strs : List (List (BitVec 8))) (acc : Nat) :
    strs.foldl (fun n s => n + (s.length + 1)) acc = acc + cstrTotalBytes strs := by
  induction strs generalizing acc with
  | nil => simp [cstrTotalBytes]
  | cons s ss ih =>
    simp only [List.foldl_cons, cstrTotalBytes]
    rw [ih]
    omega

private theorem foldl_cstr_len_flat (strs : List (List (BitVec 8))) (acc : Nat) :
    strs.foldl (fun n s => n + s.length + 1) acc = acc + cstrTotalBytes strs := by
  induction strs generalizing acc with
  | nil => simp [cstrTotalBytes]
  | cons s ss ih =>
    simp only [List.foldl_cons, cstrTotalBytes]
    rw [ih]
    omega

private theorem packCStringList_loop (baseAddr : BitVec 64) (strs : List (List (BitVec 8)))
    (off : Nat) (accBytes : List (BitVec 8)) (accAddrs : List (BitVec 64)) :
    strs.foldl
      (fun (off, accBytes, accAddrs) s =>
        let entry := s ++ [0#8]
        let addr := baseAddr + BitVec.ofNat 64 off
        (off + entry.length, accBytes ++ entry, accAddrs ++ [addr]))
      (off, accBytes, accAddrs) =
    (off + cstrTotalBytes strs,
     accBytes ++ cstrFlatBytes strs,
     accAddrs ++ cstrAddrsFrom baseAddr off strs) := by
  induction strs generalizing off accBytes accAddrs with
  | nil => simp [cstrTotalBytes, cstrFlatBytes, cstrAddrsFrom]
  | cons s ss ih =>
    rw [List.foldl_cons]
    dsimp only
    rw [ih]
    simp only [List.length_append, List.length_singleton, cstrTotalBytes, cstrFlatBytes,
      cstrAddrsFrom, List.append_assoc, List.singleton_append]
    congr 1
    omega

theorem packCStringList_eq (baseAddr : BitVec 64) (strs : List (List (BitVec 8))) :
    packCStringList baseAddr strs =
      (cstrTotalBytes strs, cstrFlatBytes strs, cstrAddrsFrom baseAddr 0 strs) := by
  unfold packCStringList
  rw [packCStringList_loop]
  simp

@[simp]
theorem length_cstrFlatBytes (strs : List (List (BitVec 8))) :
    (cstrFlatBytes strs).length = cstrTotalBytes strs := by
  induction strs with
  | nil => rfl
  | cons s ss ih =>
    simp only [cstrFlatBytes, cstrTotalBytes, List.length_append, List.length_singleton, ih]

@[simp]
theorem length_cstrAddrsFrom (baseAddr : BitVec 64) (off : Nat) (strs : List (List (BitVec 8))) :
    (cstrAddrsFrom baseAddr off strs).length = strs.length := by
  induction strs generalizing off with
  | nil => rfl
  | cons s ss ih => simp [cstrAddrsFrom, ih]

theorem cstrFlatBytes_split_getElem (baseAddr : BitVec 64) (off : Nat)
    (strs : List (List (BitVec 8))) {i : Nat} (hi : i < strs.length) :
    ∃ pre post : List (BitVec 8),
      cstrFlatBytes strs = pre ++ (strs[i] ++ [0#8]) ++ post ∧
      (cstrAddrsFrom baseAddr off strs)[i]'(by rw [length_cstrAddrsFrom]; exact hi) =
        baseAddr + BitVec.ofNat 64 (off + pre.length) ∧
      pre.length + (strs[i].length + 1) + post.length = cstrTotalBytes strs := by
  induction strs generalizing off i with
  | nil => cases hi
  | cons s ss ih =>
    cases i with
    | zero =>
      refine ⟨[], cstrFlatBytes ss, ?_, ?_, ?_⟩
      · simp [cstrFlatBytes]
      · simp [cstrAddrsFrom]
      · simp [cstrTotalBytes, length_cstrFlatBytes]
    | succ j =>
      have hj : j < ss.length := Nat.lt_of_succ_lt_succ hi
      obtain ⟨pre', post', hflat, haddr, hlen⟩ := ih (off + (s.length + 1)) hj
      refine ⟨(s ++ [0#8]) ++ pre', post', ?_, ?_, ?_⟩
      · simp only [cstrFlatBytes, List.getElem_cons_succ, List.append_assoc] at hflat ⊢
        rw [hflat]
      · simp only [cstrAddrsFrom, List.getElem_cons_succ]
        rw [haddr]
        congr 1
        apply congrArg (BitVec.ofNat 64)
        simp only [List.length_append, List.length_singleton]
        omega
      · simp only [List.getElem_cons_succ, cstrTotalBytes, List.length_append, List.length_singleton]
        omega

/-- Natural-number base address `stackTop - stackSize` of the initial user stack mapping. -/
@[expose] def execveStackBaseNat (inputs : ProcessInputs) : Nat :=
  inputs.init.stackTop.toNat - inputs.init.stackSize

/-- Virtual base address `stackTop - stackSize` of the initial user stack mapping. -/
@[expose] def execveStackBase (inputs : ProcessInputs) : BitVec 64 :=
  BitVec.ofNat 64 (execveStackBaseNat inputs)

/-- Byte length of the upper string/seed/platform block `[infoBase, stackTop)` before 16B align. -/
def execveUpperRawLen (inputs : ProcessInputs) : Nat :=
  platformCStringBytes.length +
  inputs.argv.foldl (fun n s => n + s.length + 1) 0 +
  inputs.envp.foldl (fun n s => n + s.length + 1) 0 +
  (inputs.execfn ++ [0#8]).length + (List.replicate 8 0#8).length

/-- Total byte length `16 + alignUp16 (execveUpperRawLen inputs)` of `[infoBase, stackTop)`. -/
def execveInfoLen (inputs : ProcessInputs) : Nat :=
  16 + alignUp16 (execveUpperRawLen inputs)

/-- Natural-number start `stackTop - execveInfoLen inputs` of the upper info block. -/
def execveInfoBaseNat (inputs : ProcessInputs) : Nat :=
  inputs.init.stackTop.toNat - execveInfoLen inputs

/-- Base address of the upper info block (also the `AT_RANDOM` 16-byte buffer address). -/
def execveRandomAddr (inputs : ProcessInputs) : BitVec 64 :=
  BitVec.ofNat 64 (execveInfoBaseNat inputs)

/-- Address of the `"aarch64\0"` `AT_PLATFORM` string in the initial stack frame. -/
def execvePlatformAddr (inputs : ProcessInputs) : BitVec 64 :=
  execveRandomAddr inputs +
    BitVec.ofNat 64 (16 + (alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs))

/-- Base address of the packed `argv` C-strings in the initial stack frame. -/
def execveArgvStrBase (inputs : ProcessInputs) : BitVec 64 :=
  execvePlatformAddr inputs + 8#64

/-- Deterministic `argv[0..argc-1]` C-string pointers placed on the initial stack. -/
def execveArgvAddrs (inputs : ProcessInputs) : List (BitVec 64) :=
  (packCStringList (execveArgvStrBase inputs) inputs.argv).2.2

/-- Base address of the packed `envp` C-strings in the initial stack frame. -/
def execveEnvpStrBase (inputs : ProcessInputs) : BitVec 64 :=
  execveArgvStrBase inputs +
    BitVec.ofNat 64 (packCStringList (execveArgvStrBase inputs) inputs.argv).1

/-- Deterministic `envp[0..envc-1]` C-string pointers placed on the initial stack. -/
def execveEnvpAddrs (inputs : ProcessInputs) : List (BitVec 64) :=
  (packCStringList (execveEnvpStrBase inputs) inputs.envp).2.2

/-- Deterministic `AT_EXECFN` C-string pointer placed on the initial stack. -/
def execveExecfnAddr (inputs : ProcessInputs) : BitVec 64 :=
  execveEnvpStrBase inputs +
    BitVec.ofNat 64 (packCStringList (execveEnvpStrBase inputs) inputs.envp).1

/-- Fixed 18 non-null Linux AArch64 auxiliary-vector `(tag, val)` entries emitted by `Loader`. -/
@[expose] def execveFixedAuxvEntries (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) :
    List (BitVec 64 × BitVec 64) :=
  [ (AuxvTag.phdr,     phdrAddr)
  , (AuxvTag.phent,    BitVec.ofNat 64 phent)
  , (AuxvTag.phnum,    BitVec.ofNat 64 phnum)
  , (AuxvTag.pagesz,   BitVec.ofNat 64 Obj.pageSize)
  , (AuxvTag.base,     0#64)
  , (AuxvTag.flags,    0#64)
  , (AuxvTag.entry,    entryAddr)
  , (AuxvTag.uid,      inputs.init.auxv.uid)
  , (AuxvTag.euid,     inputs.init.auxv.euid)
  , (AuxvTag.gid,      inputs.init.auxv.gid)
  , (AuxvTag.egid,     inputs.init.auxv.egid)
  , (AuxvTag.platform, execvePlatformAddr inputs)
  , (AuxvTag.hwcap,    inputs.init.auxv.hwcap)
  , (AuxvTag.clktck,   100#64)
  , (AuxvTag.secure,   inputs.init.auxv.secure)
  , (AuxvTag.random,   execveRandomAddr inputs)
  , (AuxvTag.hwcap2,   inputs.init.auxv.hwcap2)
  , (AuxvTag.execfn,   execveExecfnAddr inputs) ]

/-- All non-null `(tag, val)` auxiliary-vector entries preceding the terminal `(AT_NULL, 0)` pair. -/
@[expose] def execveAuxvEntries (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) :
    List (BitVec 64 × BitVec 64) :=
  execveFixedAuxvEntries inputs phdrAddr phent phnum entryAddr ++ inputs.init.auxv.extra

/-- Scan an auxiliary-vector `(tag, val)` list for `tag`, defaulting to `0#64` when absent
    (matching libc `aux[]` population loops over unique non-null tags). -/
@[expose] def scanAuxvPairs (pairs : List (BitVec 64 × BitVec 64)) (tag : BitVec 64) : BitVec 64 :=
  pairs.foldl (fun acc p => if p.1 == tag then p.2 else acc) 0#64

/-- Number of 64-bit words in the `[sp, infoBase)` descriptor table (always even). -/
def execveTableWordCount (inputs : ProcessInputs) : Nat :=
  let unpadded := 3 + inputs.argv.length + inputs.envp.length +
    2 * (19 + inputs.init.auxv.extra.length)
  if unpadded % 2 == 0 then unpadded else unpadded + 1

/-- Natural-number initial stack pointer `sp` built by `buildInitialStack`. -/
def execveInitialSpNat (inputs : ProcessInputs) : Nat :=
  execveInfoBaseNat inputs - 8 * execveTableWordCount inputs

/-- Initial 16-byte-aligned user stack pointer `sp` built by `buildInitialStack`. -/
def execveInitialSp (inputs : ProcessInputs) : BitVec 64 :=
  BitVec.ofNat 64 (execveInitialSpNat inputs)

/-- Uninitialized RW stack headroom capacity `sp - stackBase` below the initial `sp`. -/
@[expose] def execveStackCap (inputs : ProcessInputs) : Nat :=
  (execveInitialSp inputs).toNat - execveStackBaseNat inputs

/-- Pointer `sp + 8` to the `argv[0..argc]` pointer array on the initial stack. -/
@[expose] def execveArgvPtr (sp : BitVec 64) : BitVec 64 :=
  sp + 8#64

/-- Pointer `sp + 8 * (argc + 2)` to the `envp[0..envc]` pointer array on the initial stack. -/
@[expose] def execveEnvpPtr (sp : BitVec 64) (inputs : ProcessInputs) : BitVec 64 :=
  sp + BitVec.ofNat 64 (8 * (inputs.argv.length + 2))

/-- Pointer `sp + 8 * (argc + envc + 3)` to the `auxv` `(tag, val)` array on the initial stack. -/
@[expose] def execveAuxvPtr (sp : BitVec 64) (inputs : ProcessInputs) : BitVec 64 :=
  sp + BitVec.ofNat 64 (8 * (inputs.argv.length + inputs.envp.length + 3))

/-- Sequence of 64-bit table words at `[sp, infoBase)`. -/
def execveTableWords (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) : List (BitVec 64) :=
  let hdr := [BitVec.ofNat 64 inputs.argv.length] ++ execveArgvAddrs inputs ++ [0#64] ++
    execveEnvpAddrs inputs ++ [0#64]
  let auxPairs := execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++ [(AuxvTag.null, 0#64)]
  let auxWords := auxPairs.flatMap fun (t, v) => [t, v]
  let unpadded := hdr ++ auxWords
  if unpadded.length % 2 == 0 then unpadded else unpadded ++ [0#64]

/-- Upper info-block byte payload at `[infoBase, stackTop)`. -/
def execveInfoBytes (inputs : ProcessInputs) : List (BitVec 8) :=
  let raw := execveUpperRawLen inputs
  let pad := alignUp16 raw - raw
  let argvBytes := (packCStringList (execveArgvStrBase inputs) inputs.argv).2.1
  let envpBytes := (packCStringList (execveEnvpStrBase inputs) inputs.envp).2.1
  inputs.init.auxv.randomBytes ++ List.replicate pad 0#8 ++
    platformCStringBytes ++ argvBytes ++ envpBytes ++
    (inputs.execfn ++ [0#8]) ++ List.replicate 8 0#8

/-- Complete initialized byte payload at `[sp, stackTop)` built by `buildInitialStack`. -/
def execveFrameBytes (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) : List (BitVec 8) :=
  (execveTableWords inputs phdrAddr phent phnum entryAddr).flatMap (Obj.bytesLE 8) ++
    execveInfoBytes inputs

/-! ## 2. `buildInitialStack` & `ElfImage.loadState` Arithmetic & Non-Vacuity -/

private theorem alignUp16_bounds (n : Nat) :
    n ≤ alignUp16 n ∧ alignUp16 n ≤ n + 15 ∧ alignUp16 n % 16 = 0 := by
  unfold alignUp16
  omega

private theorem argLimit_le_quarter {stackSize : Nat} (hfloor : STK_LIM ≤ stackSize) :
    argLimit stackSize ≤ stackSize / 4 := by
  unfold argLimit ARG_MAX STK_LIM at *
  omega

@[simp]
theorem length_execveArgvAddrs (inputs : ProcessInputs) :
    (execveArgvAddrs inputs).length = inputs.argv.length := by
  unfold execveArgvAddrs
  rw [packCStringList_eq]
  exact length_cstrAddrsFrom _ _ _

@[simp]
theorem length_execveEnvpAddrs (inputs : ProcessInputs) :
    (execveEnvpAddrs inputs).length = inputs.envp.length := by
  unfold execveEnvpAddrs
  rw [packCStringList_eq]
  exact length_cstrAddrsFrom _ _ _

@[simp]
theorem length_execveFixedAuxvEntries (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) :
    (execveFixedAuxvEntries inputs phdrAddr phent phnum entryAddr).length = 18 := rfl

@[simp]
theorem length_execveAuxvEntries (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) :
    (execveAuxvEntries inputs phdrAddr phent phnum entryAddr).length =
      18 + inputs.init.auxv.extra.length := by
  simp [execveAuxvEntries]

private theorem length_flatMap_pair_words (ps : List (BitVec 64 × BitVec 64)) :
    (ps.flatMap fun (t, v) => [t, v]).length = 2 * ps.length := by
  induction ps with
  | nil => rfl
  | cons p ps ih =>
    simp only [List.flatMap_cons, List.length_append, List.length_cons, List.length_nil, ih]
    omega

private theorem length_flatMap_bytesLE8 (ws : List (BitVec 64)) :
    (ws.flatMap (Obj.bytesLE 8)).length = 8 * ws.length := by
  induction ws with
  | nil => rfl
  | cons w ws ih =>
    simp only [List.flatMap_cons, List.length_append, List.length_cons, Carbon.Pure.bytesLE_length, ih]
    omega

theorem length_execveTableWords (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) :
    (execveTableWords inputs phdrAddr phent phnum entryAddr).length =
      execveTableWordCount inputs := by
  unfold execveTableWords execveTableWordCount
  have haux :
      (List.flatMap (fun (x : BitVec 64 × BitVec 64) => [x.1, x.2])
        (execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++ [(AuxvTag.null, 0#64)])).length =
      2 * (19 + inputs.init.auxv.extra.length) := by
    rw [length_flatMap_pair_words, List.length_append, length_execveAuxvEntries]
    simp
    omega
  have hunp :
      ([BitVec.ofNat 64 inputs.argv.length] ++ execveArgvAddrs inputs ++ [0#64] ++
        execveEnvpAddrs inputs ++ [0#64] ++
        List.flatMap (fun (x : BitVec 64 × BitVec 64) => [x.1, x.2])
          (execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++ [(AuxvTag.null, 0#64)])).length =
      3 + inputs.argv.length + inputs.envp.length + 2 * (19 + inputs.init.auxv.extra.length) := by
    simp only [List.length_append, List.length_singleton, length_execveArgvAddrs,
      length_execveEnvpAddrs, haux]
    omega
  dsimp only
  rw [hunp]
  cases ((3 + inputs.argv.length + inputs.envp.length +
      2 * (19 + inputs.init.auxv.extra.length)) % 2 == 0)
  · simp only [Bool.false_eq_true, ↓reduceIte, List.length_append, List.length_singleton, hunp]
  · simp only [↓reduceIte, hunp]

theorem execveTableWordCount_even (inputs : ProcessInputs) :
    execveTableWordCount inputs % 2 = 0 := by
  unfold execveTableWordCount
  dsimp only
  split
  · rename_i h; exact beq_iff_eq.mp h
  · rename_i h
    simp only [Bool.not_eq_true] at h
    have hne : _ ≠ 0 := beq_eq_false_iff_ne.mp h
    omega

theorem length_execveInfoBytes {inputs : ProcessInputs}
    (hrand : inputs.init.auxv.randomBytes.length = 16) :
    (execveInfoBytes inputs).length = execveInfoLen inputs := by
  unfold execveInfoBytes execveInfoLen execveUpperRawLen
  dsimp only
  have h1 := (alignUp16_bounds (platformCStringBytes.length +
    inputs.argv.foldl (fun n s => n + s.length + 1) 0 +
    inputs.envp.foldl (fun n s => n + s.length + 1) 0 +
    (inputs.execfn ++ [0#8]).length + (List.replicate 8 0#8).length)).1
  rw [packCStringList_eq, packCStringList_eq]
  simp only [List.length_append, hrand, List.length_replicate,
    length_cstrFlatBytes, platformCStringBytes, List.length_cons, List.length_nil] at h1 ⊢
  rw [foldl_cstr_len_flat, foldl_cstr_len_flat] at h1 ⊢
  omega

theorem length_execveFrameBytes {inputs : ProcessInputs}
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64)
    (hrand : inputs.init.auxv.randomBytes.length = 16) :
    (execveFrameBytes inputs phdrAddr phent phnum entryAddr).length =
      8 * execveTableWordCount inputs + execveInfoLen inputs := by
  unfold execveFrameBytes
  rw [List.length_append, length_flatMap_bytesLE8, length_execveTableWords,
    length_execveInfoBytes hrand]

private theorem execve_frame_budget {inputs : ProcessInputs} (hv : inputs.Valid) :
    8 * execveTableWordCount inputs + execveInfoLen inputs ≤
      479 + inputs.init.stackSize / 4 ∧
    479 + inputs.init.stackSize / 4 + 0x5ff000 ≤ inputs.init.stackSize := by
  rcases hv with ⟨hargs, ⟨hauxv, hstk⟩, _⟩
  have htot := hargs.total
  have hextra := hauxv.extra_le
  have hfloor := hstk.size_floor
  have hlim := argLimit_le_quarter hfloor
  have harg_eq : argBytes inputs =
      (inputs.execfn.length + 1) + cstrTotalBytes inputs.argv + cstrTotalBytes inputs.envp +
        8 * (inputs.argv.length + inputs.envp.length) := by
    unfold argBytes
    rw [foldl_cstr_len_paren, foldl_cstr_len_paren]
    omega
  have hraw : execveUpperRawLen inputs =
      16 + (inputs.execfn.length + 1) + cstrTotalBytes inputs.argv + cstrTotalBytes inputs.envp := by
    unfold execveUpperRawLen platformCStringBytes
    rw [foldl_cstr_len_flat, foldl_cstr_len_flat]
    simp only [List.length_append, List.length_replicate, List.length_cons, List.length_nil]
    omega
  have hal := alignUp16_bounds (execveUpperRawLen inputs)
  have hinfo : execveInfoLen inputs ≤
      47 + (inputs.execfn.length + 1) + cstrTotalBytes inputs.argv + cstrTotalBytes inputs.envp := by
    unfold execveInfoLen; omega
  have htw : execveTableWordCount inputs ≤ 54 + inputs.argv.length + inputs.envp.length := by
    unfold execveTableWordCount
    dsimp only
    split <;> omega
  unfold STK_LIM at hfloor
  omega

private theorem inputPathValid_no_slash_dotdot {p : String} (hp : InputPathValid p) :
    (hasLeadingSlash p || hasDotDot p) = false := by
  rcases hp with ⟨hlead, _, hsegs⟩
  simp only [hlead, Bool.false_or, hasDotDot]
  cases hc : (splitSlash p).contains ".."
  · rfl
  · exfalso
    have hmem : ".." ∈ splitSlash p := List.contains_iff_mem.mp hc
    exact (hsegs ".." hmem).2.2.1 rfl

/-- Under `inputs.Valid` and `img.brkStart.toNat ≤ execveStackBaseNat inputs`,
    `buildInitialStack img inputs` succeeds with `(execveInitialSp inputs, stackRegion)`. -/
theorem buildInitialStack_eq_ok {img : ElfImage} {inputs : ProcessInputs}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ execveStackBaseNat inputs) :
    buildInitialStack img inputs =
      .ok (execveInitialSp inputs,
        { start := execveInitialSp inputs
          perm  := Perm.rw
          bytes := execveFrameBytes inputs img.phdrVaddr img.phent img.phnum img.entry }) := by
  rcases hvalid with ⟨hargs, ⟨hauxv, hstk⟩, hfs⟩
  have hbud := execve_frame_budget ⟨hargs, ⟨hauxv, hstk⟩, hfs⟩
  have hrand : (inputs.init.auxv.randomBytes.length != 16) = false := by
    rw [hauxv.random16]; rfl
  have hargv_nul : inputs.argv.any (fun s => s.contains 0#8) = false := by
    rw [List.any_eq_false]
    intro s hs
    cases hc : s.contains 0#8
    · simp
    · exact False.elim (hargs.no_nul.1 s hs (List.contains_iff_mem.mp hc))
  have henvp_nul : inputs.envp.any (fun s => s.contains 0#8) = false := by
    rw [List.any_eq_false]
    intro s hs
    cases hc : s.contains 0#8
    · simp
    · exact False.elim (hargs.no_nul.2.1 s hs (List.contains_iff_mem.mp hc))
  have hexec_nul : inputs.execfn.contains 0#8 = false := by
    cases hc : inputs.execfn.contains 0#8
    · rfl
    · exact False.elim (hargs.no_nul.2.2 (List.contains_iff_mem.mp hc))
  have hstk_nz : inputs.init.stackSize ≠ 0 := by
    have := hstk.size_floor; unfold STK_LIM at this; omega
  have hpage : (inputs.init.stackTop.toNat % Obj.pageSize != 0 ||
      inputs.init.stackSize == 0 ||
      inputs.init.stackSize % Obj.pageSize != 0) = false := by
    rw [hstk.top_aligned.1, hstk.size_aligned.1]
    simp [hstk_nz]
  have hunder : ¬ (inputs.init.stackSize > inputs.init.stackTop.toNat) := by
    have := hstk.size_aligned.2; omega
  have hbrk_not : ¬ (img.brkStart.toNat > inputs.init.stackTop.toNat - inputs.init.stackSize) := by
    unfold execveStackBaseNat at hbrk; omega
  have hinfo_le : ¬ (execveInfoLen inputs > inputs.init.stackSize) := by omega
  have htot_le :
      ¬ ((execveTableWords inputs img.phdrVaddr img.phent img.phnum img.entry).flatMap
          (Obj.bytesLE 8)).length + (execveInfoBytes inputs).length >
        inputs.init.stackSize := by
    rw [length_flatMap_bytesLE8, length_execveTableWords, length_execveInfoBytes hauxv.random16]
    omega
  unfold buildInitialStack
  dsimp only
  simp only [hrand, hargv_nul, henvp_nul, hexec_nul, hpage, hunder, hbrk_not,
    Bool.false_eq_true, ↓reduceIte]
  change (if execveInfoLen inputs > inputs.init.stackSize then
      Except.error "buildInitialStack: argv/envp strings exceed stackSize"
    else
      if ((execveTableWords inputs img.phdrVaddr img.phent img.phnum img.entry).flatMap
            (Obj.bytesLE 8)).length + (execveInfoBytes inputs).length >
          inputs.init.stackSize then
        Except.error "buildInitialStack: initial stack frame exceeds stackSize"
      else
        Pure.pure (BitVec.ofNat 64 (execveInfoBaseNat inputs -
            ((execveTableWords inputs img.phdrVaddr img.phent img.phnum img.entry).flatMap
              (Obj.bytesLE 8)).length),
          ({ start := BitVec.ofNat 64 (execveInfoBaseNat inputs -
              ((execveTableWords inputs img.phdrVaddr img.phent img.phnum img.entry).flatMap
                (Obj.bytesLE 8)).length)
             perm  := Perm.rw
             bytes := execveFrameBytes inputs img.phdrVaddr img.phent img.phnum img.entry } : Snapshot.Region))) = _
  simp only [hinfo_le, htot_le, ↓reduceIte, Pure.pure]
  have hsp_eq :
      execveInfoBaseNat inputs -
        ((execveTableWords inputs img.phdrVaddr img.phent img.phnum img.entry).flatMap
          (Obj.bytesLE 8)).length =
      execveInitialSpNat inputs := by
    rw [length_flatMap_bytesLE8, length_execveTableWords]
    rfl
  rw [hsp_eq]
  rfl

/-- Non-vacuity of `ElfImage.loadState`: for any `WellFormed` image with
    `img.brkStart.toNat ≤ STACK_BASE_MIN` and any `inputs` satisfying `inputs.Valid`,
    `img.loadState inputs` succeeds with `.ok s0`. -/
theorem loadState_ok_of_valid {img : ElfImage} {inputs : ProcessInputs}
    (hwf : img.WellFormed = true)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : inputs.Valid) :
    ∃ s0, img.loadState inputs = .ok s0 := by
  have hbase_ge : STACK_BASE_MIN ≤ execveStackBaseNat inputs := hvalid.2.1.2.base_floor
  have hbrk' : img.brkStart.toNat ≤ execveStackBaseNat inputs := Nat.le_trans hbrk hbase_ge
  have hbld := buildInitialStack_eq_ok hvalid hbrk'
  rcases hvalid with ⟨_, _, hfs⟩
  have hdirs : inputs.dirs.any (fun d => hasLeadingSlash d || hasDotDot d) = false := by
    rw [List.any_eq_false]
    intro d hd
    simp [inputPathValid_no_slash_dotdot (hfs.paths.1 d hd)]
  have hfiles : inputs.files.any (fun (p, bs) =>
      hasLeadingSlash p || hasDotDot p || !decide (bs.length ≤ MAX_LFS_FILESIZE)) = false := by
    rw [List.any_eq_false]
    intro f hf
    have hp := inputPathValid_no_slash_dotdot (hfs.paths.2 f hf)
    have hsz : decide (f.2.length ≤ MAX_LFS_FILESIZE) = true := decide_eq_true (hfs.file_size f hf)
    rcases f with ⟨p, bs⟩
    simp [hp, hsz]
  have heval : (img.loadState inputs).isOk = true := by
    unfold ElfImage.loadState
    dsimp only
    simp only [hwf, Bool.not_true, hdirs, hfiles, Bool.false_eq_true, ↓reduceIte, hbld]
    rfl
  cases hls : img.loadState inputs with
  | ok s0 => exact ⟨s0, rfl⟩
  | error _ => simp [hls, Except.isOk, Except.toBool] at heval

/-! ## 3. ELF Header Summary Checkers & `ElfRunsTo` Adequacy Bridges -/

private theorem except_ite_err_ok {ε α : Type} {P : Prop} [Decidable P]
    {msg : ε} {k : Except ε α} {v : α}
    (h : (if P then Except.error msg else k) = Except.ok v) :
    ¬ P ∧ k = Except.ok v := by
  split at h
  · cases h
  · rename_i hnp; exact ⟨hnp, h⟩

private theorem except_bind_ok {ε α β : Type} {m : Except ε α} {f : α → Except ε β} {v : β}
    (h : (m >>= f) = Except.ok v) :
    ∃ x, m = Except.ok x ∧ f x = Except.ok v := by
  cases m with
  | error _ => cases h
  | ok x => exact ⟨x, rfl, h⟩

/-- Extract an `ElfImage` witness when `(ElfImage.parse elfBytes).isOk = true`. -/
theorem elfImage_parse_ok_of_isOk {elfBytes : List (BitVec 8)}
    (h : (ElfImage.parse elfBytes).isOk = true) :
    ∃ img, ElfImage.parse elfBytes = .ok img := by
  cases hp : ElfImage.parse elfBytes with
  | ok img => exact ⟨img, rfl⟩
  | error _ => simp [hp, Except.isOk, Except.toBool] at h

/-- Single-entry `O(1)` program-header summary step matching `Loader.parseProgramHeader`
    on `(phdrVaddr, maxEnd)`. -/
def computePhdrStep (ePhoff ePhBytes : Nat) (ph : List (BitVec 8))
    (accPhdr : BitVec 64) (accMaxEnd : Nat) : BitVec 64 × Nat :=
  let pType   := listReadU32LE ph 0
  let pOffset := listReadU64LE ph 8
  let pVaddr  := listReadU64LE ph 16
  let pFilesz := listReadU64LE ph 32
  let pMemsz  := listReadU64LE ph 40
  if pType == 6 then
    (BitVec.ofNat 64 pVaddr, accMaxEnd)
  else if pType == 1 && pMemsz != 0 then
    let pageStart    := Process.pageAlignDown pVaddr
    let lead         := pVaddr - pageStart
    let pageEnd      := Process.pageAlignUp (pVaddr + pMemsz)
    let fileMapStart := if decide (pOffset ≥ lead) && decide (pFilesz > 0) then pOffset - lead else pOffset
    let fileMapEnd   := pOffset + pFilesz
    let phdr' :=
      if accPhdr != 0#64 then accPhdr
      else if decide (fileMapStart ≤ ePhoff) && decide (ePhoff + ePhBytes ≤ fileMapEnd) then
        BitVec.ofNat 64 (pageStart + (ePhoff - fileMapStart) +
          (if fileMapStart == pOffset then lead else 0))
      else 0#64
    (phdr', Nat.max accMaxEnd pageEnd)
  else
    (accPhdr, accMaxEnd)

/-- Structural program-header table fold computing `(img.phdrVaddr, maxEnd)`. -/
def computePhdrLoop (ePhoff ePhBytes : Nat) :
    Nat → List (BitVec 8) → BitVec 64 → Nat → BitVec 64 × Nat
  | 0, _, phdr, mx => (phdr, mx)
  | n + 1, phTable, phdr, mx =>
    let (phdr', mx') := computePhdrStep ePhoff ePhBytes phTable phdr mx
    computePhdrLoop ePhoff ePhBytes n (phTable.drop 56) phdr' mx'

/-- Fast `O(ePhnum)` computation of `(img.phdrVaddr, img.brkStart)` from the `64 + 56 * ePhnum`
    ELF64 header prefix `hdrBytes` alone (never inspecting segment or section payloads). -/
def computePhdrAndBrk (hdrBytes : List (BitVec 8)) : BitVec 64 × BitVec 64 :=
  let ePhoff := listReadU64LE hdrBytes 32
  let ePhnum := listReadU16LE hdrBytes 56
  let (phdr, mx) := computePhdrLoop ePhoff (ePhnum * 56) ePhnum (hdrBytes.drop 64) 0#64 0
  (phdr, BitVec.ofNat 64 mx)

private theorem parseProgramHeader_phdr_maxEnd {bytes ph : List (BitVec 8)}
    {fileSize ePhoff ePhBytes : Nat}
    {accRegs regs' : List Snapshot.Region} {accPhdr phdr' : BitVec 64} {accMx mx' : Nat}
    (h : parseProgramHeader bytes fileSize ph ePhoff ePhBytes accRegs accPhdr accMx =
      .ok (regs', phdr', mx')) :
    (phdr', mx') = computePhdrStep ePhoff ePhBytes ph accPhdr accMx := by
  unfold parseProgramHeader at h
  unfold computePhdrStep
  dsimp only at h ⊢
  by_cases ht0 : (listReadU32LE ph 0 == 0) = true
  · rw [ht0] at h
    have ht0_eq : listReadU32LE ph 0 = 0 := beq_iff_eq.mp ht0
    simp only [↓reduceIte, Pure.pure] at h
    injection h with htuple
    injection htuple with _ h1
    injection h1 with hphdr hmx
    subst hphdr hmx
    have h6 : (listReadU32LE ph 0 == 6) = false := beq_eq_false_iff_ne.mpr (by omega)
    have h1_ne : (listReadU32LE ph 0 == 1) = false := beq_eq_false_iff_ne.mpr (by omega)
    simp [h6, h1_ne]
  · simp only [Bool.not_eq_true] at ht0
    rw [ht0] at h
    simp only [Bool.false_eq_true, ↓reduceIte] at h
    by_cases ht2 : (listReadU32LE ph 0 == 2) = true
    · rw [ht2] at h; cases h
    · simp only [Bool.not_eq_true] at ht2; rw [ht2] at h
      simp only [Bool.false_eq_true, ↓reduceIte] at h
      by_cases ht3 : (listReadU32LE ph 0 == 3) = true
      · rw [ht3] at h; cases h
      · simp only [Bool.not_eq_true] at ht3; rw [ht3] at h
        simp only [Bool.false_eq_true, ↓reduceIte] at h
        by_cases ht6 : (listReadU32LE ph 0 == 6) = true
        · rw [ht6] at h ⊢
          simp only [↓reduceIte, Pure.pure] at h ⊢
          injection h with htuple
          injection htuple with _ h1
          injection h1 with hphdr hmx
          subst hphdr hmx; rfl
        · simp only [Bool.not_eq_true] at ht6; rw [ht6] at h ⊢
          simp only [Bool.false_eq_true, ↓reduceIte] at h ⊢
          by_cases htgs : (listReadU32LE ph 0 == 0x6474e551) = true
          · rw [htgs] at h
            have htgs_eq : listReadU32LE ph 0 = 0x6474e551 := beq_iff_eq.mp htgs
            simp only [↓reduceIte] at h
            obtain ⟨_, h⟩ := except_ite_err_ok h
            injection h with htuple
            injection htuple with _ h1
            injection h1 with hphdr hmx
            subst hphdr hmx
            have h1_ne : (listReadU32LE ph 0 == 1) = false := beq_eq_false_iff_ne.mpr (by omega)
            simp [h1_ne]
          · simp only [Bool.not_eq_true] at htgs; rw [htgs] at h
            simp only [Bool.false_eq_true, ↓reduceIte] at h
            by_cases hother :
                (listReadU32LE ph 0 == 4 || listReadU32LE ph 0 == 7 ||
                 listReadU32LE ph 0 == 0x6474e550 || listReadU32LE ph 0 == 0x6474e552 ||
                 listReadU32LE ph 0 == 0x6474e553 || listReadU32LE ph 0 == 0x70000002) = true
            · rw [hother] at h
              simp only [↓reduceIte, Pure.pure] at h
              injection h with htuple
              injection htuple with _ h1
              injection h1 with hphdr hmx
              subst hphdr hmx
              have hne1 : listReadU32LE ph 0 ≠ 1 := by
                simp only [Bool.or_eq_true, beq_iff_eq] at hother
                rcases hother with ((((h4 | h7) | h50) | h52) | h53) | h70 <;> omega
              simp [beq_eq_false_iff_ne.mpr hne1]
            · simp only [Bool.not_eq_true] at hother
              rw [hother] at h
              simp only [Bool.false_eq_true, ↓reduceIte] at h
              by_cases ht1 : (listReadU32LE ph 0 == 1) = true
              · rw [ht1] at h ⊢
                simp only [↓reduceIte] at h
                by_cases hmsz0 : (listReadU64LE ph 40 == 0) = true
                · rw [hmsz0] at h
                  have hmsz_ne : (listReadU64LE ph 40 != 0) = false := by
                    simp [bne, hmsz0]
                  simp only [↓reduceIte, Pure.pure] at h
                  injection h with htuple
                  injection htuple with _ h1
                  injection h1 with hphdr hmx
                  subst hphdr hmx
                  simp [hmsz_ne]
                · simp only [Bool.not_eq_true] at hmsz0
                  rw [hmsz0] at h
                  have hmsz_ne : (listReadU64LE ph 40 != 0) = true := by
                    simp [bne, hmsz0]
                  simp only [Bool.false_eq_true, ↓reduceIte] at h
                  obtain ⟨_, h⟩ := except_ite_err_ok h
                  obtain ⟨_, h⟩ := except_ite_err_ok h
                  obtain ⟨_, h⟩ := except_ite_err_ok h
                  obtain ⟨_, h⟩ := except_ite_err_ok h
                  obtain ⟨_, h⟩ := except_ite_err_ok h
                  obtain ⟨_, h⟩ := except_ite_err_ok h
                  obtain ⟨_, h⟩ := except_ite_err_ok h
                  obtain ⟨_, h⟩ := except_ite_err_ok h
                  injection h with htuple
                  injection htuple with _ h1
                  injection h1 with hphdr hmx
                  subst hphdr hmx
                  simp [hmsz_ne]
              · simp only [Bool.not_eq_true] at ht1
                rw [ht1] at h
                cases h

private theorem parseProgramHeaders_phdr_maxEnd (bytes : List (BitVec 8))
    (fileSize ePhoff ePhBytes : Nat) :
    ∀ (n : Nat) (phTable : List (BitVec 8)) (regs outRegs : List Snapshot.Region)
      (phdr outPhdr : BitVec 64) (mx outMx : Nat),
      parseProgramHeaders bytes fileSize ePhoff ePhBytes n phTable regs phdr mx =
        .ok (outRegs, outPhdr, outMx) →
      (outPhdr, outMx) = computePhdrLoop ePhoff ePhBytes n phTable phdr mx
  | 0, _, _, _, phdr, outPhdr, mx, outMx, h => by
    simp only [parseProgramHeaders, computePhdrLoop, Pure.pure] at h ⊢
    injection h with htuple
    injection htuple with _ h1
    injection h1 with hp hm
    subst hp hm; rfl
  | n + 1, phTable, regs, outRegs, phdr, outPhdr, mx, outMx, h => by
    unfold parseProgramHeaders at h
    unfold computePhdrLoop
    obtain ⟨⟨regs', phdr', mx'⟩, hstep, hrest⟩ := except_bind_ok h
    have hstep_eq := parseProgramHeader_phdr_maxEnd hstep
    rw [← hstep_eq]
    exact parseProgramHeaders_phdr_maxEnd bytes fileSize ePhoff ePhBytes n (phTable.drop 56)
      regs' outRegs phdr' outPhdr mx' outMx hrest

private theorem computePhdrStep_take (ePhoff ePhBytes : Nat) (ph : List (BitVec 8))
    (phdr : BitVec 64) (mx : Nat) {m : Nat} (hm : 56 ≤ m) :
    computePhdrStep ePhoff ePhBytes (ph.take m) phdr mx =
      computePhdrStep ePhoff ePhBytes ph phdr mx := by
  unfold computePhdrStep
  rw [Carbon.Pure.listReadU32LE_take ph (by omega),
    Carbon.Pure.listReadU64LE_take ph (by omega),
    Carbon.Pure.listReadU64LE_take ph (by omega),
    Carbon.Pure.listReadU64LE_take ph (by omega),
    Carbon.Pure.listReadU64LE_take ph (by omega)]

private theorem computePhdrLoop_take (ePhoff ePhBytes : Nat) :
    ∀ (n : Nat) (tbl : List (BitVec 8)) (phdr : BitVec 64) (mx : Nat),
      computePhdrLoop ePhoff ePhBytes n (tbl.take (56 * n)) phdr mx =
        computePhdrLoop ePhoff ePhBytes n tbl phdr mx
  | 0, _, _, _ => rfl
  | n + 1, tbl, phdr, mx => by
    unfold computePhdrLoop
    rw [computePhdrStep_take ePhoff ePhBytes tbl phdr mx (by omega)]
    have hdrop : (tbl.take (56 * (n + 1))).drop 56 = (tbl.drop 56).take (56 * n) := by
      rw [List.drop_take]
      exact congrArg (List.take · (tbl.drop 56)) (by omega)
    rcases computePhdrStep ePhoff ePhBytes tbl phdr mx with ⟨phdr', mx'⟩
    dsimp only
    rw [hdrop, computePhdrLoop_take ePhoff ePhBytes n (tbl.drop 56)]

/-- Structural properties guaranteed by `ElfImage.parse elfBytes = .ok img`. -/
theorem elfImage_parse_props {elfBytes : List (BitVec 8)} {img : ElfImage}
    (hparse : ElfImage.parse elfBytes = .ok img) :
    img.WellFormed = true ∧
    img.phent = 56 ∧
    img.phnum = listReadU16LE elfBytes 56 ∧
    img.entry = BitVec.ofNat 64 (listReadU64LE elfBytes 24) := by
  unfold ElfImage.parse at hparse
  dsimp only at hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨_, hparse⟩ := except_ite_err_ok hparse
  obtain ⟨⟨regs, phdrVaddr, maxEnd⟩, _, hparse⟩ := except_bind_ok hparse
  obtain ⟨syms, _, hparse⟩ := except_bind_ok hparse
  dsimp only at hparse
  obtain ⟨hnwf, hok⟩ := except_ite_err_ok hparse
  injection hok with himg
  subst himg
  simp only [Bool.not_eq_true', Bool.not_eq_false] at hnwf
  exact ⟨hnwf, rfl, rfl, rfl⟩

/-- Fast header-only summary of `img` (`entry`, `phdrVaddr`, `phent`, `phnum`, `brkStart`) computed
    solely from `hdrBytes = elfBytes.take (64 + 56 * ePhnum)` (`e_phoff = 64`), without reducing
    `img.segments` or `elfBytes` in proof terms. -/
theorem elfImage_parse_hdr_summary {elfBytes hdrBytes : List (BitVec 8)} {img : ElfImage}
    {ePhnum : Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hhdr_ok : ObjLink.elf64HeaderOk hdrBytes ePhnum = true) :
    img.WellFormed = true ∧
    img.entry = BitVec.ofNat 64 (listReadU64LE hdrBytes 24) ∧
    img.phent = 56 ∧
    img.phnum = ePhnum ∧
    (img.phdrVaddr, img.brkStart) = computePhdrAndBrk hdrBytes := by
  have hp := hparse
  unfold ElfImage.parse at hp
  dsimp only at hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨_, hp⟩ := except_ite_err_ok hp
  obtain ⟨⟨regs, phdrVaddr, maxEnd⟩, hphdrs, hp⟩ := except_bind_ok hp
  obtain ⟨syms, _, hp⟩ := except_bind_ok hp
  dsimp only at hp
  obtain ⟨hnwf, hok⟩ := except_ite_err_ok hp
  injection hok with himg
  subst himg
  simp only [Bool.not_eq_true', Bool.not_eq_false] at hnwf
  have hok_u := hhdr_ok
  unfold ObjLink.elf64HeaderOk at hok_u
  simp only [Bool.and_eq_true, and_assoc, beq_iff_eq, decide_eq_true_eq] at hok_u
  rcases hok_u with ⟨_, _, _, _, _, _, _, _, _, _, hphoff_hdr, _, hphnum_hdr⟩
  have hentry_eq : listReadU64LE hdrBytes 24 = listReadU64LE elfBytes 24 := by
    rw [hhdr, Carbon.Pure.listReadU64LE_take elfBytes (by omega)]
  have hphoff_eq : listReadU64LE elfBytes 32 = 64 := by
    rw [← hphoff_hdr, hhdr, Carbon.Pure.listReadU64LE_take elfBytes (by omega)]
  have hphnum_eq : listReadU16LE elfBytes 56 = ePhnum := by
    rw [← hphnum_hdr, hhdr, Carbon.Pure.listReadU16LE_take elfBytes (by omega)]
  have hloop := parseProgramHeaders_phdr_maxEnd elfBytes elfBytes.length
    (listReadU64LE elfBytes 32) (listReadU16LE elfBytes 56 * 56)
    (listReadU16LE elfBytes 56) (elfBytes.drop (listReadU64LE elfBytes 32))
    [] regs 0#64 phdrVaddr 0 maxEnd hphdrs
  rw [hphoff_eq, hphnum_eq] at hloop
  refine ⟨hnwf, by simp [hentry_eq], rfl, hphnum_eq, ?_⟩
  unfold computePhdrAndBrk
  dsimp only
  rw [hphoff_hdr, hphnum_hdr]
  have hdrop : hdrBytes.drop 64 = (elfBytes.drop 64).take (56 * ePhnum) := by
    rw [hhdr, List.drop_take]
    congr 1
    omega
  rw [hdrop, computePhdrLoop_take, ← hloop]

/-- Computable whole-binary header + parse checker keeping `img : ElfImage` existential so large
    `img.segments` byte lists never enter proof terms. -/
@[expose] def checkElfHeaderAndParse (elfBytes : List (BitVec 8))
    (entry phdrVaddr : BitVec 64) (phnum : Nat) (maxBrk : Nat := STACK_BASE_MIN) : Bool :=
  match ElfImage.parse elfBytes with
  | .ok img =>
    (img.entry == entry) &&
    (img.phdrVaddr == phdrVaddr) &&
    (img.phent == 56) &&
    (img.phnum == phnum) &&
    decide (img.brkStart.toNat ≤ maxBrk)
  | .error _ => false

/-- Soundness of `checkElfHeaderAndParse`. -/
theorem checkElfHeaderAndParse_sound {elfBytes : List (BitVec 8)}
    {entry phdrVaddr : BitVec 64} {phnum maxBrk : Nat}
    (h : checkElfHeaderAndParse elfBytes entry phdrVaddr phnum maxBrk = true) :
    ∃ img,
      ElfImage.parse elfBytes = .ok img ∧
      img.WellFormed = true ∧
      img.entry = entry ∧
      img.phdrVaddr = phdrVaddr ∧
      img.phent = 56 ∧
      img.phnum = phnum ∧
      img.brkStart.toNat ≤ maxBrk := by
  unfold checkElfHeaderAndParse at h
  cases hp : ElfImage.parse elfBytes with
  | error _ => simp [hp] at h
  | ok img =>
    rw [hp] at h
    simp only [Bool.and_eq_true, beq_iff_eq, decide_eq_true_eq] at h
    rcases h with ⟨⟨⟨⟨hentry, hphdr⟩, hphent⟩, hphnum⟩, hbrk⟩
    have hwf := (elfImage_parse_props hp).1
    exact ⟨img, rfl, hwf, hentry, hphdr, hphent, hphnum, hbrk⟩

/-- Raw `ElfRunsTo` adequacy at VA slot granularity `g` from `ExecAt`. -/
theorem elfRunsTo_of_loadState_execAt_raw_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (htop : ∀ inputs, pre inputs → inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload_ok : ∀ inputs, pre inputs → ∃ s0, img.loadState inputs = .ok s0)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      fullStateWorldAt g s0 ⊢ ExecAt (post inputs) img.entry) :
    ElfRunsTo elfBytes pre post oom Program.pureMem := by
  refine ⟨img, hparse, fun inputs hpre => ?_⟩
  obtain ⟨s0, hs0⟩ := hload_ok inputs hpre
  exact ⟨s0, hs0, elf_loadState_adequacy_at g (htop inputs hpre) hs0 (hexec inputs s0 hpre hs0)⟩

/-- Raw `ElfRunsTo` adequacy from `ExecAt` when `loadState` non-vacuity is supplied directly. -/
theorem elfRunsTo_of_loadState_execAt_raw {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (htop : ∀ inputs, pre inputs → inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload_ok : ∀ inputs, pre inputs → ∃ s0, img.loadState inputs = .ok s0)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      fullStateWorld s0 ⊢ ExecAt (post inputs) img.entry) :
    ElfRunsTo elfBytes pre post oom Program.pureMem :=
  elfRunsTo_of_loadState_execAt_raw_at .gib64 hparse htop hload_ok fun inputs s0 hpre hs0 => by
    rw [fullStateWorldAt_gib64]; exact hexec inputs s0 hpre hs0

/-- Raw `ElfRunsTo` adequacy at VA slot granularity `g` from `Reaches ... (fun _ => ⌜False⌝)`. -/
theorem elfRunsTo_of_loadState_reaches_raw_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (htop : ∀ inputs, pre inputs → inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload_ok : ∀ inputs, pre inputs → ∃ s0, img.loadState inputs = .ok s0)
    (hrun : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry (fullStateWorldAt g s0) (fun _ => ⌜False⌝)) :
    ElfRunsTo elfBytes pre post oom Program.pureMem :=
  elfRunsTo_of_loadState_execAt_raw_at g hparse htop hload_ok fun inputs s0 hpre hs0 =>
    (hrun inputs s0 hpre hs0).to_execAt fun _ => false_elim _

/-- Raw `ElfRunsTo` adequacy from `Reaches ... (fun _ => ⌜False⌝)`. -/
theorem elfRunsTo_of_loadState_reaches_raw {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (htop : ∀ inputs, pre inputs → inputs.init.stackTop.toNat ≤ USER_VA_LIMIT)
    (hload_ok : ∀ inputs, pre inputs → ∃ s0, img.loadState inputs = .ok s0)
    (hrun : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry (fullStateWorld s0) (fun _ => ⌜False⌝)) :
    ElfRunsTo elfBytes pre post oom Program.pureMem :=
  elfRunsTo_of_loadState_execAt_raw hparse htop hload_ok fun inputs s0 hpre hs0 =>
    (hrun inputs s0 hpre hs0).to_execAt fun _ => false_elim _

/-- Whole-binary `ElfRunsTo` adequacy at VA slot granularity `g` from `ExecAt`. -/
theorem elfRunsTo_of_loadState_execAt_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      fullStateWorldAt g s0 ⊢ ExecAt (post inputs) img.entry) :
    ElfRunsTo elfBytes pre post oom Program.pureMem :=
  elfRunsTo_of_loadState_execAt_raw_at g hparse
    (fun inputs hpre => (hvalid inputs hpre).2.1.2.top_aligned.2)
    (fun inputs hpre => loadState_ok_of_valid (elfImage_parse_props hparse).1 hbrk (hvalid inputs hpre))
    hexec

/-- Whole-binary `ElfRunsTo` adequacy from `ExecAt`: automatically discharges `loadState`
    existence via `loadState_ok_of_valid`. -/
theorem elfRunsTo_of_loadState_execAt {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      fullStateWorld s0 ⊢ ExecAt (post inputs) img.entry) :
    ElfRunsTo elfBytes pre post oom Program.pureMem :=
  elfRunsTo_of_loadState_execAt_raw hparse
    (fun inputs hpre => (hvalid inputs hpre).2.1.2.top_aligned.2)
    (fun inputs hpre => loadState_ok_of_valid (elfImage_parse_props hparse).1 hbrk (hvalid inputs hpre))
    hexec

/-- Whole-binary `ElfRunsTo` adequacy at VA slot granularity `g` from `Reaches ... ⌜False⌝`. -/
theorem elfRunsTo_of_loadState_reaches_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hrun : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry (fullStateWorldAt g s0) (fun _ => ⌜False⌝)) :
    ElfRunsTo elfBytes pre post oom Program.pureMem :=
  elfRunsTo_of_loadState_execAt_at g hparse hbrk hvalid fun inputs s0 hpre hs0 =>
    (hrun inputs s0 hpre hs0).to_execAt fun _ => false_elim _

/-- Whole-binary `ElfRunsTo` adequacy from `Reaches (post inputs) img.entry (fullStateWorld s0)
    (fun _ => ⌜False⌝)`: automatically discharges `loadState` existence under `inputs.Valid` and
    `img.brkStart.toNat ≤ STACK_BASE_MIN`. -/
theorem elfRunsTo_of_loadState_reaches {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hrun : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry (fullStateWorld s0) (fun _ => ⌜False⌝)) :
    ElfRunsTo elfBytes pre post oom Program.pureMem :=
  elfRunsTo_of_loadState_execAt hparse hbrk hvalid fun inputs s0 hpre hs0 =>
    (hrun inputs s0 hpre hs0).to_execAt fun _ => false_elim _

/-- Whole-binary ELF adequacy with excused stop (`onStop inputs`) at VA slot granularity `g`:
    under `inputs.Valid` and `img.brkStart.toNat ≤ STACK_BASE_MIN`, loading `img` succeeds and
    execution either satisfies `ProcessRunsTo Program.pureMem s0 (post inputs) (oom inputs)` or
    reaches a `.Running` state `u` satisfying `onStop inputs u`. -/
theorem elf_loadState_runsTo_or_stop_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {onStop oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      (fullStateWorldAt g s0 ∗ stopAllowed (onStop inputs)) ⊢
        ExecAt (post inputs) img.entry) :
    ∀ inputs, pre inputs →
      ∃ s0, img.loadState inputs = .ok s0 ∧
        (ProcessRunsTo Program.pureMem s0 (post inputs) (oom inputs) ∨
          (∃ u, Steps Program.pureMem s0 u ∧ u.status = .Running ∧ onStop inputs u)) := by
  intro inputs hpre
  have hv := hvalid inputs hpre
  obtain ⟨s0, hs0⟩ := loadState_ok_of_valid (elfImage_parse_props hparse).1 hbrk hv
  exact ⟨s0, hs0, elf_loadState_adequacy_or_stop_at g hv.2.1.2.top_aligned.2 hs0
    (hexec inputs s0 hpre hs0)⟩

/-- Whole-binary ELF adequacy with excused stop (`onStop inputs`) from `ExecAt`. -/
theorem elf_loadState_runsTo_or_stop {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {onStop oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      (fullStateWorld s0 ∗ stopAllowed (onStop inputs)) ⊢
        ExecAt (post inputs) img.entry) :
    ∀ inputs, pre inputs →
      ∃ s0, img.loadState inputs = .ok s0 ∧
        (ProcessRunsTo Program.pureMem s0 (post inputs) (oom inputs) ∨
          (∃ u, Steps Program.pureMem s0 u ∧ u.status = .Running ∧ onStop inputs u)) :=
  elf_loadState_runsTo_or_stop_at .gib64 hparse hbrk hvalid fun inputs s0 hpre hs0 => by
    rw [fullStateWorldAt_gib64]; exact hexec inputs s0 hpre hs0

/-- Whole-binary ELF adequacy with excused stop (`onStop inputs`) from `Reaches ... ⌜False⌝`. -/
theorem elf_loadState_runsTo_or_stop_reaches {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {onStop oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hrun : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry
        (fullStateWorld s0 ∗ stopAllowed (onStop inputs)) (fun _ => ⌜False⌝)) :
    ∀ inputs, pre inputs →
      ∃ s0, img.loadState inputs = .ok s0 ∧
        (ProcessRunsTo Program.pureMem s0 (post inputs) (oom inputs) ∨
          (∃ u, Steps Program.pureMem s0 u ∧ u.status = .Running ∧ onStop inputs u)) :=
  elf_loadState_runsTo_or_stop hparse hbrk hvalid fun inputs s0 hpre hs0 =>
    (hrun inputs s0 hpre hs0).to_execAt fun _ => false_elim _

/-- Whole-binary `ElfPartialRunsTo` adequacy at VA slot granularity `g` from `ExecAt` with
    excused non-terminating stops (`onStop`). -/
theorem elfPartialRunsTo_of_loadState_execAt_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {onStop oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      (fullStateWorldAt g s0 ∗ stopAllowed (onStop inputs)) ⊢
        ExecAt (post inputs) img.entry)
    (hstop_part : ∀ inputs u, pre inputs → u.status = .Running → onStop inputs u →
      ProcessPartialRunsTo Program.pureMem u (post inputs) (oom inputs)) :
    ElfPartialRunsTo elfBytes pre post oom Program.pureMem := by
  refine ⟨img, hparse, fun inputs hpre => ?_⟩
  have hv := hvalid inputs hpre
  obtain ⟨s0, hs0⟩ := loadState_ok_of_valid (elfImage_parse_props hparse).1 hbrk hv
  exact ⟨s0, hs0, elf_loadState_partial_adequacy_at g hv.2.1.2.top_aligned.2 hs0
    (hexec inputs s0 hpre hs0) (hstop_part inputs · hpre)⟩

/-- Whole-binary `ElfPartialRunsTo` adequacy from `ExecAt` with excused non-terminating stops. -/
theorem elfPartialRunsTo_of_loadState_execAt {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {onStop oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      (fullStateWorld s0 ∗ stopAllowed (onStop inputs)) ⊢
        ExecAt (post inputs) img.entry)
    (hstop_part : ∀ inputs u, pre inputs → u.status = .Running → onStop inputs u →
      ProcessPartialRunsTo Program.pureMem u (post inputs) (oom inputs)) :
    ElfPartialRunsTo elfBytes pre post oom Program.pureMem :=
  elfPartialRunsTo_of_loadState_execAt_at .gib64 hparse hbrk hvalid
    (fun inputs s0 hpre hs0 => by rw [fullStateWorldAt_gib64]; exact hexec inputs s0 hpre hs0)
    hstop_part

/-- Whole-binary `ElfPartialRunsTo` adequacy from `Reaches ... ⌜False⌝` with excused stops. -/
theorem elfPartialRunsTo_of_loadState_reaches {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {onStop oom : ProcessInputs → State → Prop}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hrun : ∀ inputs s0, pre inputs → img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry
        (fullStateWorld s0 ∗ stopAllowed (onStop inputs)) (fun _ => ⌜False⌝))
    (hstop_part : ∀ inputs u, pre inputs → u.status = .Running → onStop inputs u →
      ProcessPartialRunsTo Program.pureMem u (post inputs) (oom inputs)) :
    ElfPartialRunsTo elfBytes pre post oom Program.pureMem :=
  elfPartialRunsTo_of_loadState_execAt hparse hbrk hvalid
    (fun inputs s0 hpre hs0 => (hrun inputs s0 hpre hs0).to_execAt fun _ => false_elim _)
    hstop_part

/-! ### Physical-Memory Shift Simulation (`processRunsTo_of_physMem_shift`, `elfRunsTo_universal_of_budgeted`) -/

private def PhysMemInv (f : State → State) : Prop :=
  ∀ s n, f (s.setPhysMemAvail n) = (f s).setPhysMemAvail n

private def SvcSim (delta : Nat) (f : State → State) : Prop :=
  ∀ s : State,
    (f s).status = .OutOfMemory ∨
    f (s.setPhysMemAvail (s.physMemAvail + delta)) =
      (f s).setPhysMemAvail ((f s).physMemAvail + delta)

private theorem setPhysMemAvail_idem (s : State) (m n : Nat) :
    (s.setPhysMemAvail m).setPhysMemAvail n = s.setPhysMemAvail n := rfl

private theorem setPhysMemAvail_self (s : State) :
    s.setPhysMemAvail s.physMemAvail = s := rfl

private theorem physMemInv_physMemAvail {f : State → State} (hf : PhysMemInv f) (s : State) :
    (f s).physMemAvail = s.physMemAvail := by
  have h := congrArg CpuState.physMemAvail (hf s s.physMemAvail)
  simpa [CpuState.setPhysMemAvail, CpuState.physMemAvail] using h

private theorem svcSim_of_physMemInv {f : State → State} (delta : Nat) (hf : PhysMemInv f) :
    SvcSim delta f := by
  intro s
  refine Or.inr ?_
  rw [hf s (s.physMemAvail + delta), physMemInv_physMemAvail hf s]

private theorem setPhysMemAvail_readReg64 (s : State) (n : Nat) (r : Reg) :
    (s.setPhysMemAvail n).readReg64 r = s.readReg64 r := rfl
private theorem setPhysMemAvail_readReg32 (s : State) (n : Nat) (r : Reg) :
    (s.setPhysMemAvail n).readReg32 r = s.readReg32 r := rfl
private theorem setPhysMemAvail_readReg (s : State) (n : Nat) (w : Width) (r : Reg) :
    (s.setPhysMemAvail n).readReg w r = s.readReg w r := rfl
private theorem setPhysMemAvail_readVReg128_fn (s : State) (n : Nat) :
    (s.setPhysMemAvail n).readVReg128 = s.readVReg128 := rfl
private theorem setPhysMemAvail_readVReg64 (s : State) (n : Nat) (i : BitVec 5) :
    (s.setPhysMemAvail n).readVReg64 i = s.readVReg64 i := rfl
private theorem setPhysMemAvail_readVReg32 (s : State) (n : Nat) (i : BitVec 5) :
    (s.setPhysMemAvail n).readVReg32 i = s.readVReg32 i := rfl
private theorem setPhysMemAvail_getSigAction (s : State) (n : Nat) (sig : BitVec 32) :
    (s.setPhysMemAvail n).getSigAction sig = s.getSigAction sig := rfl
private theorem setPhysMemAvail_exclWillFail (s : State) (n : Nat) :
    (s.setPhysMemAvail n).exclWillFail = s.exclWillFail := rfl
private theorem setPhysMemAvail_checkRegSPAligned (s : State) (n : Nat) (r : Reg) :
    checkRegSPAligned (s.setPhysMemAvail n) r = checkRegSPAligned s r := rfl
private theorem setPhysMemAvail_checkAddrSPAligned (s : State) (n : Nat) (a : AddrMode) :
    checkAddrSPAligned (s.setPhysMemAvail n) a = checkAddrSPAligned s a := rfl
private theorem setPhysMemAvail_evalAddrMode (s : State) (n : Nat) (a : AddrMode) :
    evalAddrMode (s.setPhysMemAvail n) a = evalAddrMode s a := rfl
private theorem setPhysMemAvail_mem (s : State) (n : Nat) :
    (s.setPhysMemAvail n).mem = s.mem := rfl
private theorem setPhysMemAvail_fs (s : State) (n : Nat) :
    (s.setPhysMemAvail n).fs = s.fs := rfl
private theorem setPhysMemAvail_pc (s : State) (n : Nat) :
    (s.setPhysMemAvail n).pc = s.pc := rfl
private theorem setPhysMemAvail_sp (s : State) (n : Nat) :
    (s.setPhysMemAvail n).sp = s.sp := rfl
private theorem setPhysMemAvail_regs (s : State) (n : Nat) :
    (s.setPhysMemAvail n).regs = s.regs := rfl
private theorem setPhysMemAvail_pstate (s : State) (n : Nat) :
    (s.setPhysMemAvail n).pstate = s.pstate := rfl
private theorem setPhysMemAvail_fpsr (s : State) (n : Nat) :
    (s.setPhysMemAvail n).fpsr = s.fpsr := rfl
private theorem setPhysMemAvail_tpidrEl0 (s : State) (n : Nat) :
    (s.setPhysMemAvail n).tpidrEl0 = s.tpidrEl0 := rfl
private theorem setPhysMemAvail_brkStart (s : State) (n : Nat) :
    (s.setPhysMemAvail n).brkStart = s.brkStart := rfl
private theorem setPhysMemAvail_brk (s : State) (n : Nat) :
    (s.setPhysMemAvail n).brk = s.brk := rfl
private theorem setPhysMemAvail_oracle (s : State) (n : Nat) :
    (s.setPhysMemAvail n).oracle = s.oracle := rfl
private theorem setPhysMemAvail_oracleIdx (s : State) (n : Nat) :
    (s.setPhysMemAvail n).oracleIdx = s.oracleIdx := rfl
private theorem setPhysMemAvail_trace (s : State) (n : Nat) :
    (s.setPhysMemAvail n).trace = s.trace := rfl
private theorem setPhysMemAvail_status (s : State) (n : Nat) :
    (s.setPhysMemAvail n).status = s.status := rfl
private theorem setPhysMemAvail_symtab (s : State) (n : Nat) :
    (s.setPhysMemAvail n).symtab = s.symtab := rfl
private theorem setPhysMemAvail_sigAltStack (s : State) (n : Nat) :
    (s.setPhysMemAvail n).sigAltStack = s.sigAltStack := rfl
private theorem setPhysMemAvail_sigMask (s : State) (n : Nat) :
    (s.setPhysMemAvail n).sigMask = s.sigMask := rfl
private theorem setPhysMemAvail_sigPending (s : State) (n : Nat) :
    (s.setPhysMemAvail n).sigPending = s.sigPending := rfl
private theorem setPhysMemAvail_dit (s : State) (n : Nat) :
    (s.setPhysMemAvail n).dit = s.dit := rfl
private theorem setPhysMemAvail_writeReg64 (s : State) (n : Nat) (r : Reg) (v : BitVec 64) :
    (s.setPhysMemAvail n).writeReg64 r v = (s.writeReg64 r v).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_writeReg32 (s : State) (n : Nat) (r : Reg) (v : BitVec 32) :
    (s.setPhysMemAvail n).writeReg32 r v = (s.writeReg32 r v).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_writeReg (s : State) (n : Nat) (w : Width) (r : Reg) (v : BitVec 64) :
    (s.setPhysMemAvail n).writeReg w r v = (s.writeReg w r v).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_writeVReg128 (s : State) (n : Nat) (i : BitVec 5) (v : BitVec 128) :
    (s.setPhysMemAvail n).writeVReg128 i v = (s.writeVReg128 i v).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_writeVReg64 (s : State) (n : Nat) (i : BitVec 5) (v : BitVec 64) :
    (s.setPhysMemAvail n).writeVReg64 i v = (s.writeVReg64 i v).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_writeVReg32 (s : State) (n : Nat) (i : BitVec 5) (v : BitVec 32) :
    (s.setPhysMemAvail n).writeVReg32 i v = (s.writeVReg32 i v).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_advancePC (s : State) (n : Nat) :
    (s.setPhysMemAvail n).advancePC = s.advancePC.setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setPC (s : State) (n : Nat) (pc : BitVec 64) :
    (s.setPhysMemAvail n).setPC pc = (s.setPC pc).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setPState (s : State) (n : Nat) (ps : PState) :
    (s.setPhysMemAvail n).setPState ps = (s.setPState ps).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setFpsr (s : State) (n : Nat) (f : BitVec 32) :
    (s.setPhysMemAvail n).setFpsr f = (s.setFpsr f).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_orFpsr (s : State) (n : Nat) (f : BitVec 32) :
    (s.setPhysMemAvail n).orFpsr f = (s.orFpsr f).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setMem (s : State) (n : Nat) (m : Memory) :
    (s.setPhysMemAvail n).setMem m = (s.setMem m).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setStatus (s : State) (n : Nat) (st : ExecStatus) :
    (s.setPhysMemAvail n).setStatus st = (s.setStatus st).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setBrk (s : State) (n : Nat) (b : BitVec 64) :
    (s.setPhysMemAvail n).setBrk b = (s.setBrk b).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setFs (s : State) (n : Nat) (fs : FsState) :
    (s.setPhysMemAvail n).setFs fs = (s.setFs fs).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setSigAction (s : State) (n : Nat) (sig : BitVec 32) (act : SigAction) :
    (s.setPhysMemAvail n).setSigAction sig act = (s.setSigAction sig act).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setSigAltStack (s : State) (n : Nat) (sas : SigAltStack) :
    (s.setPhysMemAvail n).setSigAltStack sas = (s.setSigAltStack sas).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setSigMask (s : State) (n : Nat) (m : BitVec 64) :
    (s.setPhysMemAvail n).setSigMask m = (s.setSigMask m).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setSigPending (s : State) (n : Nat) (p : BitVec 64) :
    (s.setPhysMemAvail n).setSigPending p = (s.setSigPending p).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_setDit (s : State) (n : Nat) (d : Bool) :
    (s.setPhysMemAvail n).setDit d = (s.setDit d).setPhysMemAvail n := rfl
private theorem setPhysMemAvail_nextOracle (s : State) (n : Nat) :
    (s.setPhysMemAvail n).nextOracle = s.nextOracle.setPhysMemAvail n := rfl
private theorem setPhysMemAvail_stepExclOracle (s : State) (n : Nat) :
    (s.setPhysMemAvail n).stepExclOracle = s.stepExclOracle.setPhysMemAvail n := rfl
private theorem setPhysMemAvail_appendTrace (s : State) (n : Nat) (evs : List TraceEvent) :
    (s.setPhysMemAvail n).appendTrace evs = (s.appendTrace evs).setPhysMemAvail n := rfl

private theorem simdLoadRegs_setPhysMemAvail (sz : SimdMemSize) (m : Memory) :
    ∀ (k : Nat) (vt : BitVec 5) (ea : BitVec 64) (s : State) (n : Nat),
      simdLoadRegs sz m k vt ea (s.setPhysMemAvail n) =
        (simdLoadRegs sz m k vt ea s).setPhysMemAvail n
  | 0, _, _, _, _ => rfl
  | k + 1, vt, ea, s, n => by
    unfold simdLoadRegs
    rw [setPhysMemAvail_writeVReg128]
    exact simdLoadRegs_setPhysMemAvail sz m k (vt + 1#5) (ea + BitVec.ofNat 64 sz.bytes) _ n

private theorem applyOpenVerdict_setPhysMemAvail (s : State) (n : Nat) (v : OpenVerdict) :
    applyOpenVerdict (s.setPhysMemAvail n) v = (applyOpenVerdict s v).setPhysMemAvail n := by
  cases v with
  | opened fd fs' ch => cases ch <;> rfl
  | errno _ => rfl
  | trap _ => rfl

private theorem eq_of_ite_physMem {c : Prop} [inst : Decidable c] {a1 b1 a2 b2 : State} {n : Nat}
    (ht : a1 = a2.setPhysMemAvail n) (hf : b1 = b2.setPhysMemAvail n) :
    (if c then a1 else b1) = (if c then a2 else b2).setPhysMemAvail n := by
  cases inst
  · exact hf
  · exact ht

private theorem eq_of_ite_writeReg_adv_physMem {c : Prop} [inst : Decidable c]
    {a1 b1 a2 b2 : State} {w : Width} {r : Reg} {v1 v2 : BitVec 64} {n : Nat}
    (hv : v1 = v2) (ht : a1 = a2.setPhysMemAvail n) (hf : b1 = b2.setPhysMemAvail n) :
    ((if c then a1 else b1).writeReg w r v1).advancePC =
      ((if c then a2 else b2).writeReg w r v2).advancePC.setPhysMemAvail n := by
  subst hv
  cases inst
  · change (b1.writeReg w r v1).advancePC = (b2.writeReg w r v1).advancePC.setPhysMemAvail n
    rw [hf]; rfl
  · change (a1.writeReg w r v1).advancePC = (a2.writeReg w r v1).advancePC.setPhysMemAvail n
    rw [ht]; rfl

private theorem eq_of_ite_writeReg2_adv_physMem {c : Prop} [inst : Decidable c]
    {a1 b1 a2 b2 : State} {w : Width} {r1 r2 : Reg} {u1 u2 v1 v2 : BitVec 64} {n : Nat}
    (hu : u1 = u2) (hv : v1 = v2)
    (ht : a1 = a2.setPhysMemAvail n) (hf : b1 = b2.setPhysMemAvail n) :
    (((if c then a1 else b1).writeReg w r1 u1).writeReg w r2 v1).advancePC =
      (((if c then a2 else b2).writeReg w r1 u2).writeReg w r2 v2).advancePC.setPhysMemAvail n := by
  subst hu; subst hv
  cases inst
  · change ((b1.writeReg w r1 u1).writeReg w r2 v1).advancePC =
      ((b2.writeReg w r1 u1).writeReg w r2 v1).advancePC.setPhysMemAvail n
    rw [hf]; rfl
  · change ((a1.writeReg w r1 u1).writeReg w r2 v1).advancePC =
      ((a2.writeReg w r1 u1).writeReg w r2 v1).advancePC.setPhysMemAvail n
    rw [ht]; rfl

private theorem readIovecs_setPhysMemAvail (s : State) (n : Nat) :
    ∀ (k : Nat) (vec : BitVec 64),
      readIovecs (s.setPhysMemAvail n) vec k =
        match readIovecs s vec k with
        | .ok segs => .ok segs
        | .error e => .error (e.setPhysMemAvail n)
  | 0, _ => rfl
  | k + 1, vec => by
    unfold readIovecs
    try dsimp only
    repeat rw [setPhysMemAvail_mem]
    cases !s.mem.allPerm (·.r) vec 16
    · simp only [Bool.false_eq_true, ↓reduceIte]
      cases !s.mem.canRead vec 16
      · simp only [Bool.false_eq_true, ↓reduceIte]
        cases (s.mem.read64 (vec + 8#64)).slt 0#64
        · simp only [Bool.false_eq_true, ↓reduceIte]
          rw [readIovecs_setPhysMemAvail s n k (vec + 16#64)]
          cases readIovecs s (vec + 16#64) k <;> rfl
        · simp only [↓reduceIte]; rfl
      · simp only [↓reduceIte]; rfl
    · simp only [↓reduceIte]; rfl

private theorem execIovLoop_setPhysMemAvail {step : State → State} (hstep : PhysMemInv step)
    (s0 : State) (m n : Nat) :
    ∀ (segs : List (BitVec 64 × BitVec 64)) (s : State) (acc : Nat),
      execIovLoop step (s0.setPhysMemAvail m) (s.setPhysMemAvail n) acc segs =
        (execIovLoop step s0 s acc segs).setPhysMemAvail n
  | [], _, _ => rfl
  | (base, len) :: rest, s, acc => by
    unfold execIovLoop
    let q := (({ s with regs := s0.regs, pc := s0.pc }.writeReg64 Reg.x1 base).writeReg64 Reg.x2 len)
    have hinner :
        step (({ (s.setPhysMemAvail n) with regs := (s0.setPhysMemAvail m).regs, pc := (s0.setPhysMemAvail m).pc }.writeReg64 Reg.x1 base).writeReg64 Reg.x2 len) =
        (step q).setPhysMemAvail n := hstep q n
    rw [hinner]
    generalize step q = s'
    try dsimp only
    rw [setPhysMemAvail_status]
    repeat rw [setPhysMemAvail_readReg64]
    cases s'.status
    · try dsimp only
      cases (s'.readReg64 Reg.x0).slt 0#64
      · simp only [Bool.false_eq_true, ↓reduceIte]
        exact eq_of_ite_physMem rfl (execIovLoop_setPhysMemAvail hstep s0 m n rest s' _)
      · simp only [↓reduceIte]
        exact eq_of_ite_physMem rfl rfl
    all_goals rfl

private theorem applySimdResult_setPhysMemAvail (s : State) (n : Nat)
    (rd : BitVec 5) (r : Except String (BitVec 128)) :
    applySimdResult (s.setPhysMemAvail n) rd r = (applySimdResult s rd r).setPhysMemAvail n := by
  cases r <;> rfl

private theorem applySimdSatResult_setPhysMemAvail (s : State) (n : Nat)
    (rd : BitVec 5) (r : Except String (BitVec 128)) (f : Option (BitVec 32)) :
    applySimdSatResult (s.setPhysMemAvail n) rd r f =
      (applySimdSatResult s rd r f).setPhysMemAvail n := by
  cases r <;> cases f <;> rfl

private theorem execInstWithSvc_eq_noSyscalls_of_ne_svc (svc : State → State) (inst : Instr)
    (hne : inst ≠ .system false 0#16) (s : State) :
    execInstWithSvc svc inst s = execInstWithSvc noSyscalls inst s := by
  cases inst with
  | system isHalt imm =>
    unfold execInstWithSvc
    cases isHalt
    · by_cases himm : imm == 0#16
      · exfalso; exact hne (congrArg (Instr.system false) (beq_iff_eq.mp himm))
      · simp [himm]
    · rfl
  | _ => rfl

private theorem physMemInv_execAddSubImm (w : Width) (op : AddSubOp) (rd rn : Reg)
    (imm12 : BitVec 12) (shift12 : Bool) :
    PhysMemInv (execAddSubImm w op rd rn imm12 shift12) := by
  intro s n; dsimp only [execAddSubImm]; repeat rw [setPhysMemAvail_readReg]
  cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> rfl

private theorem physMemInv_execAddSubExt (w : Width) (op : AddSubOp) (rd rn rm : Reg)
    (ext : ExtendType) (amount : Nat) :
    PhysMemInv (execAddSubExt w op rd rn rm ext amount) := by
  intro s n; dsimp only [execAddSubExt]
  repeat rw [setPhysMemAvail_readReg]
  repeat rw [setPhysMemAvail_readReg64]
  cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> rfl

private theorem physMemInv_execAddSubShift (w : Width) (op : AddSubOp) (rd rn rm : Reg)
    (shift : ShiftType) (amount : Nat) :
    PhysMemInv (execAddSubShift w op rd rn rm shift amount) := by
  intro s n; dsimp only [execAddSubShift]; repeat rw [setPhysMemAvail_readReg]
  cases (evalAddSub w op (s.readReg w rn) _ none).2 <;> rfl

private theorem physMemInv_execAddSubCarry (w : Width) (op : AddSubOp) (rd rn rm : Reg) :
    PhysMemInv (execAddSubCarry w op rd rn rm) := by
  intro s n; dsimp only [execAddSubCarry]
  repeat rw [setPhysMemAvail_readReg]
  repeat rw [setPhysMemAvail_pstate]
  cases (evalAddSub w op (s.readReg w rn) (s.readReg w rm) (some s.pstate.c)).2 <;> rfl

private theorem physMemInv_execLogicalImm (w : Width) (op : LogicalOp) (rd rn : Reg)
    (mask : BitVec 64) : PhysMemInv (execLogicalImm w op rd rn mask) := by
  intro s n; dsimp only [execLogicalImm]
  repeat rw [setPhysMemAvail_readReg]
  repeat rw [setPhysMemAvail_pstate]
  cases (evalLogical w op (s.readReg w rn) mask s.pstate).2 <;> rfl

private theorem physMemInv_execLogicalShift (w : Width) (op : LogicalOp) (rd rn rm : Reg)
    (shift : ShiftType) (amount : Nat) :
    PhysMemInv (execLogicalShift w op rd rn rm shift amount) := by
  intro s n; dsimp only [execLogicalShift]
  repeat rw [setPhysMemAvail_readReg]
  repeat rw [setPhysMemAvail_pstate]
  cases (evalLogical w op (s.readReg w rn) _ s.pstate).2 <;> rfl

private theorem physMemInv_execCondCompare (w : Width) (isSub isImm : Bool)
    (rn : Reg) (rhs : BitVec 64) (rm : Reg) (nzcv : BitVec 4) (cond : CondCode) :
    PhysMemInv (execCondCompare w isSub isImm rn rhs rm nzcv cond) := by
  intro s n; dsimp only [execCondCompare]
  repeat rw [setPhysMemAvail_pstate]
  repeat rw [setPhysMemAvail_readReg]
  apply eq_of_ite_physMem
  · cases (evalAddSub w _ (s.readReg w rn) _ none).2 <;> rfl
  · rfl

private theorem physMemInv_execLdr (w : Width) (sz : MemWidth) (signed : Bool)
    (rt : Reg) (addr : AddrMode) : PhysMemInv (execLdr w sz signed rt addr) := by
  intro s n
  dsimp only [execLdr]
  repeat (first | apply eq_of_ite_physMem | rfl)
  repeat rw [setPhysMemAvail_evalAddrMode]
  cases (evalAddrMode s addr).2 with
  | none => rfl
  | some p => rcases p with ⟨_, _⟩; rfl

private theorem physMemInv_execStr (sz : MemWidth) (rt : Reg) (addr : AddrMode) :
    PhysMemInv (execStr sz rt addr) := by
  intro s n
  dsimp only [execStr]
  repeat (first | apply eq_of_ite_physMem | rfl)
  repeat rw [setPhysMemAvail_evalAddrMode]
  cases (evalAddrMode s addr).2 with
  | none => rfl
  | some p => rcases p with ⟨_, _⟩; rfl

private theorem physMemInv_execLdp (w : Width) (signed : Bool) (rt1 rt2 : Reg) (addr : AddrMode) :
    PhysMemInv (execLdp w signed rt1 rt2 addr) := by
  intro s n
  dsimp only [execLdp]
  repeat (first | apply eq_of_ite_physMem | rfl)
  repeat rw [setPhysMemAvail_evalAddrMode]
  cases (evalAddrMode s addr).2 with
  | none => rfl
  | some p => rcases p with ⟨_, _⟩; rfl

private theorem physMemInv_execStp (w : Width) (rt1 rt2 : Reg) (addr : AddrMode) :
    PhysMemInv (execStp w rt1 rt2 addr) := by
  intro s n
  dsimp only [execStp]
  repeat (first | apply eq_of_ite_physMem | rfl)
  repeat rw [setPhysMemAvail_evalAddrMode]
  cases (evalAddrMode s addr).2 with
  | none => rfl
  | some p => rcases p with ⟨_, _⟩; rfl

private theorem physMemInv_execInst_noSyscalls (inst : Instr) :
    PhysMemInv (execInstWithSvc noSyscalls inst) := by
  intro s n
  cases inst with
  | addSubImm w op rd rn imm12 shift12 => exact physMemInv_execAddSubImm w op rd rn imm12 shift12 s n
  | addSubExt w op rd rn rm ext amount => exact physMemInv_execAddSubExt w op rd rn rm ext amount s n
  | addSubShift w op rd rn rm shift amount => exact physMemInv_execAddSubShift w op rd rn rm shift amount s n
  | addSubCarry w op rd rn rm => exact physMemInv_execAddSubCarry w op rd rn rm s n
  | logicalImm w op rd rn mask => exact physMemInv_execLogicalImm w op rd rn mask s n
  | logicalShift w op rd rn rm shift amount => exact physMemInv_execLogicalShift w op rd rn rm shift amount s n
  | condCompareReg w isSub rn rm nzcv cond =>
    exact physMemInv_execCondCompare w isSub false rn 0#64 rm nzcv cond s n
  | condCompareImm w isSub rn imm5 nzcv cond =>
    exact physMemInv_execCondCompare w isSub true rn (imm5.zeroExtend 64) .xzr nzcv cond s n
  | ldr w sz signed rt addr => exact physMemInv_execLdr w sz signed rt addr s n
  | str sz rt addr => exact physMemInv_execStr sz rt addr s n
  | ldp w signed rt1 rt2 addr => exact physMemInv_execLdp w signed rt1 rt2 addr s n
  | stp w rt1 rt2 addr => exact physMemInv_execStp w rt1 rt2 addr s n
  | ldnp sz rn rt rt2 offset =>
    exact physMemInv_execLdp (match sz with | .X64 => .W64 | _ => .W32) false rt rt2 (.Offset rn offset) s n
  | stnp sz rn rt rt2 offset =>
    exact physMemInv_execStp (match sz with | .X64 => .W64 | _ => .W32) rt rt2 (.Offset rn offset) s n
  | ldpSimd sz vt1 vt2 addr =>
    simp only [execInstWithSvc]
    repeat (first | apply eq_of_ite_physMem | rfl)
    repeat rw [setPhysMemAvail_evalAddrMode]
    cases (evalAddrMode s addr).2 with
    | none => rfl
    | some p => rcases p with ⟨_, _⟩; rfl
  | stpSimd sz vt1 vt2 addr =>
    simp only [execInstWithSvc]
    repeat (first | apply eq_of_ite_physMem | rfl)
    repeat rw [setPhysMemAvail_evalAddrMode]
    cases (evalAddrMode s addr).2 with
    | none => rfl
    | some p => rcases p with ⟨_, _⟩; rfl
  | ldrSimd sz vt addr =>
    simp only [execInstWithSvc]
    repeat (first | apply eq_of_ite_physMem | rfl)
    repeat rw [setPhysMemAvail_evalAddrMode]
    cases (evalAddrMode s addr).2 with
    | none => rfl
    | some p => rcases p with ⟨_, _⟩; rfl
  | strSimd sz vt addr =>
    simp only [execInstWithSvc]
    repeat (first | apply eq_of_ite_physMem | rfl)
    repeat rw [setPhysMemAvail_evalAddrMode]
    cases (evalAddrMode s addr).2 with
    | none => rfl
    | some p => rcases p with ⟨_, _⟩; rfl
  | cas sz _ _ rs rn rt =>
    simp only [execInstWithSvc]
    repeat (first | apply eq_of_ite_physMem | rfl)
    exact eq_of_ite_writeReg_adv_physMem rfl rfl rfl
  | casp sz _ _ rs rs2 rn rt rt2 =>
    simp only [execInstWithSvc]
    repeat (first | apply eq_of_ite_physMem | rfl)
    exact eq_of_ite_writeReg2_adv_physMem rfl rfl rfl rfl
  | simdLdSt1Multi isLoad q _ nregs rn postIdx rm vt =>
    simp only [execInstWithSvc]
    apply eq_of_ite_physMem; · rfl
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply eq_of_ite_physMem; · rfl
      cases postIdx <;> rfl
    · simp only [↓reduceIte]
      apply eq_of_ite_physMem; · rfl
      rw [simdLoadRegs_setPhysMemAvail]
      cases postIdx <;> rfl
  | simdLdStMulti isLoad q size selem rn postIdx rm vt =>
    simp only [execInstWithSvc]
    apply eq_of_ite_physMem; · rfl
    apply eq_of_ite_physMem; · rfl
    cases isLoad
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply eq_of_ite_physMem; · rfl
      cases postIdx <;> rfl
    · simp only [↓reduceIte]
      apply eq_of_ite_physMem; · rfl
      by_cases h3 : selem >= 3
      · simp only [h3, ↓reduceIte]
        by_cases h4 : selem >= 4 <;> simp only [h4, ↓reduceIte] <;> (cases postIdx <;> rfl)
      · simp only [h3, ↓reduceIte]
        by_cases h4 : selem >= 4 <;> simp only [h4, ↓reduceIte] <;> (cases postIdx <;> rfl)
  | simdThreeSame q u size rm opcode rn rd =>
    simp only [execInstWithSvc]
    repeat rw [setPhysMemAvail_readVReg128_fn]
    apply eq_of_ite_physMem
    · rcases u with _ | _ <;> rcases size with ⟨⟨_ | _ | _ | _ | _, hlt⟩⟩ <;>
        first | rfl | exact applySimdSatResult_setPhysMemAvail s n rd _ _ | omega
    · repeat (first | apply eq_of_ite_physMem | rw [applySimdSatResult_setPhysMemAvail] | rfl)
  | simdLd4r q size rn postIdx rm vt =>
    simp only [execInstWithSvc]
    repeat rw [setPhysMemAvail_readReg64]
    repeat rw [setPhysMemAvail_mem]
    apply eq_of_ite_physMem; · rfl
    apply eq_of_ite_physMem; · rfl
    cases postIdx <;> rfl
  | _ =>
    simp only [execInstWithSvc]
    try dsimp only [noSyscalls, execLdrLit, execMoveWide, execBitfield,
      execCondSelect, execDataProc1, execDataProc2, execDataProc3]
    repeat (first
      | rw [setPhysMemAvail_mem]
      | rw [setPhysMemAvail_dit]
      | rw [setPhysMemAvail_readReg64]
      | rw [setPhysMemAvail_readReg32]
      | rw [setPhysMemAvail_readReg]
      | rw [setPhysMemAvail_readVReg64]
      | rw [setPhysMemAvail_readVReg128_fn]
      | apply eq_of_ite_physMem
      | rw [applySimdResult_setPhysMemAvail]
      | rw [applySimdSatResult_setPhysMemAvail]
      | rfl)

private theorem physMemInv_execReadCommon (b : Bool) :
    PhysMemInv (fun s => execReadCommon s b) := by
  intro s n
  dsimp only [execReadCommon]
  repeat rw [setPhysMemAvail_fs]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_readReg64]
  apply eq_of_ite_physMem; · rfl
  apply eq_of_ite_physMem; · rfl
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact eq_of_ite_physMem rfl rfl
  | some desc =>
    cases b <;>
      (try dsimp only; repeat (first | apply eq_of_ite_physMem | rfl))

private theorem physMemInv_execRead : PhysMemInv execRead :=
  physMemInv_execReadCommon false

private theorem physMemInv_execPread64 : PhysMemInv execPread64 :=
  physMemInv_execReadCommon true

private theorem physMemInv_execWrite : PhysMemInv execWrite := by
  intro s n
  dsimp only [execWrite]
  apply eq_of_ite_physMem; · rfl
  apply eq_of_ite_physMem
  · repeat (first | apply eq_of_ite_physMem | rfl)
  · repeat rw [setPhysMemAvail_fs]
    repeat rw [setPhysMemAvail_readReg32]
    cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
    | none => exact eq_of_ite_physMem rfl rfl
    | some desc =>
      try dsimp only
      repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execLseek : PhysMemInv execLseek := by
  intro s n
  dsimp only [execLseek]
  repeat rw [setPhysMemAvail_fs]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_readReg64]
  apply eq_of_ite_physMem; · rfl
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact eq_of_ite_physMem rfl rfl
  | some desc =>
    try dsimp only
    apply eq_of_ite_physMem; · rfl
    apply eq_of_ite_physMem; · exact eq_of_ite_physMem rfl rfl
    cases s.readReg32 Reg.x2 == 0#32
    · simp only [Bool.false_eq_true, ↓reduceIte]
      cases s.readReg32 Reg.x2 == 1#32
      · simp only [Bool.false_eq_true, ↓reduceIte]
        cases s.readReg32 Reg.x2 == 2#32
        · simp only [Bool.false_eq_true, ↓reduceIte]; rfl
        · simp only [↓reduceIte]; exact eq_of_ite_physMem rfl (eq_of_ite_physMem rfl rfl)
      · simp only [↓reduceIte]; exact eq_of_ite_physMem rfl (eq_of_ite_physMem rfl rfl)
    · simp only [↓reduceIte]; exact eq_of_ite_physMem rfl (eq_of_ite_physMem rfl rfl)

private theorem physMemInv_execRwvCommon {step : State → State} (hstep : PhysMemInv step)
    (isRead : Bool) : PhysMemInv (execRwvCommon step isRead) := by
  intro s n
  unfold execRwvCommon
  try dsimp only
  have hprobe :
      step (((s.setPhysMemAvail n).writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64) =
        (step ((s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64)).setPhysMemAvail n :=
    hstep ((s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64) n
  rw [hprobe]
  generalize step ((s.writeReg64 Reg.x1 0#64).writeReg64 Reg.x2 0#64) = probe
  rw [setPhysMemAvail_status]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_readReg32]
  cases probe.status
  · try dsimp only
    apply eq_of_ite_physMem; · rfl
    apply eq_of_ite_physMem; · rfl
    apply eq_of_ite_physMem; · rfl
    apply eq_of_ite_physMem; · rfl
    rw [readIovecs_setPhysMemAvail]
    cases readIovecs s (s.readReg64 Reg.x1) (s.readReg32 Reg.x2).toNat with
    | error _ => rfl
    | ok segs =>
      try dsimp only
      apply eq_of_ite_physMem; · rfl
      apply eq_of_ite_physMem; · rfl
      apply eq_of_ite_physMem; · rfl
      exact eq_of_ite_physMem rfl (execIovLoop_setPhysMemAvail hstep s n n segs s 0)
  all_goals rfl

private theorem physMemInv_execReadv : PhysMemInv execReadv :=
  physMemInv_execRwvCommon physMemInv_execRead true

private theorem physMemInv_execWritev : PhysMemInv execWritev :=
  physMemInv_execRwvCommon physMemInv_execWrite false

private theorem physMemInv_execOpenat : PhysMemInv execOpenat := by
  intro s n
  dsimp only [execOpenat]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_fs]
  cases checkOpenFlags (s.readReg32 Reg.x2) with
  | some v => exact applyOpenVerdict_setPhysMemAvail s n v
  | none =>
    cases readCString s.mem (s.readReg64 Reg.x1) with
    | trap _ => rfl
    | errno _ => cases s.fs.allocFd <;> rfl
    | ok _ => exact applyOpenVerdict_setPhysMemAvail s n _

private theorem physMemInv_execClose : PhysMemInv execClose := by
  intro s n
  dsimp only [execClose]
  apply eq_of_ite_physMem; · rfl
  repeat rw [setPhysMemAvail_fs]
  repeat rw [setPhysMemAvail_readReg32]
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact eq_of_ite_physMem rfl rfl
  | some desc => try dsimp only; exact eq_of_ite_physMem rfl rfl

private theorem physMemInv_execFstat : PhysMemInv execFstat := by
  intro s n
  unfold execFstat
  generalize encodeLinuxStat = enc
  simp only [setPhysMemAvail_fs, setPhysMemAvail_mem, setPhysMemAvail_readReg32,
    setPhysMemAvail_readReg64]
  by_cases h1 : (s.readReg32 Reg.x0).slt 0#32 = true
  · simp only [h1, ↓reduceIte]; rfl
  · simp only [h1, Bool.false_eq_true, ↓reduceIte]
    cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
    | none =>
      by_cases h2 : (s.readReg32 Reg.x0).zeroExtend 64 < 3#64 <;> simp only [h2, ↓reduceIte] <;> rfl
    | some desc =>
      by_cases h3 : (desc.kind != .localFile && desc.kind != .localDir) = true
      · simp only [h3, ↓reduceIte]; rfl
      · simp only [h3, Bool.false_eq_true, ↓reduceIte]
        by_cases h4 : (!s.mem.canWrite (s.readReg64 Reg.x1) 128) = true <;>
          simp only [h4, ↓reduceIte] <;> rfl

private theorem physMemInv_execFcntl : PhysMemInv execFcntl := by
  intro s n
  dsimp only [execFcntl]
  apply eq_of_ite_physMem; · rfl
  repeat rw [setPhysMemAvail_fs]
  repeat rw [setPhysMemAvail_readReg32]
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact eq_of_ite_physMem rfl rfl
  | some desc =>
    try dsimp only
    repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execIoctl : PhysMemInv execIoctl := by
  intro s n
  dsimp only [execIoctl]
  repeat rw [setPhysMemAvail_fs]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_readReg64]
  apply eq_of_ite_physMem; · rfl
  cases s.fs.fds ((s.readReg32 Reg.x0).zeroExtend 64) with
  | none => exact eq_of_ite_physMem rfl rfl
  | some desc =>
    try dsimp only
    repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execPpoll : PhysMemInv execPpoll := by
  intro s n
  dsimp only [execPpoll]
  repeat (first | apply eq_of_ite_physMem | rfl)
  repeat rw [setPhysMemAvail_fs]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_readReg32]
  cases evalPpollEntries s.fs s.mem (s.readReg64 Reg.x0) (s.readReg32 Reg.x1).toNat 0 0 with
  | none => rfl
  | some p =>
    rcases p with ⟨_, _⟩
    try dsimp only
    repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execExit : PhysMemInv execExit := fun _ _ => rfl
private theorem physMemInv_execSetTidAddress : PhysMemInv execSetTidAddress := fun _ _ => rfl
private theorem physMemInv_execGetpid : PhysMemInv execGetpid := fun _ _ => rfl

private theorem physMemInv_execFutex : PhysMemInv execFutex := by
  intro s n
  dsimp only [execFutex]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_mem]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execRtSigprocmask_tail (s : State) (n : Nat) :
    (let s' := s.setPhysMemAvail n
     let deliverable := s'.sigPending &&& ~~~s'.sigMask
     if deliverable == 0#64 then s'
     else if deliverable == SIGABRT_MASK then
       let s3 := s'.setSigPending (s'.sigPending &&& ~~~SIGABRT_MASK)
       let disp := (s3.getSigAction LINUX_SIGABRT).handler
       if disp == SIG_DFL then s3.setStatus (.Signaled 6#7)
       else if disp == SIG_IGN then s3
       else s3.setStatus (.Exception "unmodeled signal handler delivery")
     else s'.setStatus (.Exception "unmodeled pending signal delivery")) =
    (let deliverable := s.sigPending &&& ~~~s.sigMask
     if deliverable == 0#64 then s
     else if deliverable == SIGABRT_MASK then
       let s3 := s.setSigPending (s.sigPending &&& ~~~SIGABRT_MASK)
       let disp := (s3.getSigAction LINUX_SIGABRT).handler
       if disp == SIG_DFL then s3.setStatus (.Signaled 6#7)
       else if disp == SIG_IGN then s3
       else s3.setStatus (.Exception "unmodeled signal handler delivery")
     else s.setStatus (.Exception "unmodeled pending signal delivery")).setPhysMemAvail n := by
  dsimp only
  repeat rw [setPhysMemAvail_sigPending]
  repeat rw [setPhysMemAvail_sigMask]
  repeat rw [setPhysMemAvail_setSigPending]
  repeat rw [setPhysMemAvail_getSigAction]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execRtSigprocmask_s2 (s1 : State) (oldset oldMask : BitVec 64) (n : Nat) :
    (let s1' := s1.setPhysMemAvail n
     if oldset == 0#64 then (s1'.writeReg64 Reg.x0 0#64).advancePC
     else if !decide (oldset.toNat + 8 ≤ 2 ^ 64) || !s1'.mem.canWrite oldset 8 then
       (s1'.writeReg64 Reg.x0 EFAULT_RET).advancePC
     else
       ((s1'.setMem (s1'.mem.writeBytes oldset (leBytes64 oldMask))).writeReg64 Reg.x0 0#64).advancePC) =
    (if oldset == 0#64 then (s1.writeReg64 Reg.x0 0#64).advancePC
     else if !decide (oldset.toNat + 8 ≤ 2 ^ 64) || !s1.mem.canWrite oldset 8 then
       (s1.writeReg64 Reg.x0 EFAULT_RET).advancePC
     else
       ((s1.setMem (s1.mem.writeBytes oldset (leBytes64 oldMask))).writeReg64 Reg.x0 0#64).advancePC).setPhysMemAvail n := by
  dsimp only
  repeat rw [setPhysMemAvail_mem]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execRtSigprocmask : PhysMemInv execRtSigprocmask := by
  intro s n
  unfold execRtSigprocmask
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_sigMask]
  apply eq_of_ite_physMem; · rfl
  apply eq_of_ite_physMem; · rfl
  apply eq_of_ite_physMem; · rfl
  apply eq_of_ite_physMem; · rfl
  apply eq_of_ite_physMem; · rfl
  have hs1 :
      (if s.readReg64 Reg.x1 == 0#64 then s.setPhysMemAvail n
       else
         let m := s.mem.read64 (s.readReg64 Reg.x1)
         (s.setPhysMemAvail n).setSigMask
           ((if s.readReg32 Reg.x0 == 0#32 then s.sigMask ||| m
             else if s.readReg32 Reg.x0 == 1#32 then s.sigMask &&& ~~~m
             else m) &&& ~~~SIG_UNBLOCKABLE_MASK)) =
      (if s.readReg64 Reg.x1 == 0#64 then s
       else
         let m := s.mem.read64 (s.readReg64 Reg.x1)
         s.setSigMask
           ((if s.readReg32 Reg.x0 == 0#32 then s.sigMask ||| m
             else if s.readReg32 Reg.x0 == 1#32 then s.sigMask &&& ~~~m
             else m) &&& ~~~SIG_UNBLOCKABLE_MASK)).setPhysMemAvail n := by
    apply eq_of_ite_physMem <;> rfl
  dsimp only
  rw [hs1, physMemInv_execRtSigprocmask_s2, physMemInv_execRtSigprocmask_tail]

private theorem physMemInv_execSigaltstack : PhysMemInv execSigaltstack := by
  intro s n
  dsimp only [execSigaltstack]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_sigAltStack]
  repeat rw [setPhysMemAvail_sp]
  cases s.readReg64 Reg.x0 == 0#64
  · simp only [Bool.false_eq_true, ↓reduceIte]
    cases (s.mem.read32 (s.readReg64 Reg.x0 + 8#64) &&& ~~~SS_AUTODISARM) == SS_DISABLE
    · simp only [Bool.false_eq_true, ↓reduceIte]
      repeat rw [setPhysMemAvail_setSigAltStack]
      repeat rw [setPhysMemAvail_mem]
      repeat (first | apply eq_of_ite_physMem | rfl)
    · simp only [↓reduceIte]
      repeat rw [setPhysMemAvail_setSigAltStack]
      repeat rw [setPhysMemAvail_mem]
      repeat (first | apply eq_of_ite_physMem | rfl)
  · simp only [↓reduceIte]
    repeat rw [setPhysMemAvail_mem]
    repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execRtSigaction : PhysMemInv execRtSigaction := by
  intro s n
  dsimp only [execRtSigaction]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_getSigAction]
  repeat rw [setPhysMemAvail_sigPending]
  cases s.readReg64 Reg.x1 == 0#64
  · simp only [Bool.false_eq_true, ↓reduceIte]
    repeat rw [setPhysMemAvail_setSigAction]
    repeat rw [setPhysMemAvail_sigPending]
    cases (s.readReg32 Reg.x0 == LINUX_SIGABRT && s.mem.read64 (s.readReg64 Reg.x1) == SIG_IGN)
    · simp only [Bool.false_eq_true, ↓reduceIte]
      repeat rw [setPhysMemAvail_mem]
      repeat (first | apply eq_of_ite_physMem | rfl)
    · simp only [↓reduceIte]
      repeat rw [setPhysMemAvail_setSigPending]
      repeat rw [setPhysMemAvail_mem]
      repeat (first | apply eq_of_ite_physMem | rfl)
  · simp only [↓reduceIte]
    repeat rw [setPhysMemAvail_mem]
    repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execTkill : PhysMemInv execTkill := by
  intro s n
  dsimp only [execTkill]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_getSigAction]
  repeat rw [setPhysMemAvail_sigMask]
  repeat rw [setPhysMemAvail_sigPending]
  repeat rw [setPhysMemAvail_setSigPending]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execTgkill : PhysMemInv execTgkill := by
  intro s n
  dsimp only [execTgkill]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_getSigAction]
  repeat rw [setPhysMemAvail_sigMask]
  repeat rw [setPhysMemAvail_sigPending]
  repeat rw [setPhysMemAvail_setSigPending]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execClockGettime : PhysMemInv execClockGettime := by
  intro s n
  dsimp only [execClockGettime]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_oracle]
  repeat rw [setPhysMemAvail_oracleIdx]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execGetrandom : PhysMemInv execGetrandom := by
  intro s n
  dsimp only [execGetrandom]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_oracle]
  repeat rw [setPhysMemAvail_oracleIdx]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execSchedGetaffinity : PhysMemInv execSchedGetaffinity := by
  intro s n
  dsimp only [execSchedGetaffinity]
  repeat rw [setPhysMemAvail_readReg32]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem physMemInv_execMadvise : PhysMemInv execMadvise := by
  intro s n
  dsimp only [execMadvise]
  repeat (first | apply eq_of_ite_physMem | rfl)

private theorem setPhysMemAvail_physMemAvail (s : State) (n : Nat) :
    (s.setPhysMemAvail n).physMemAvail = n := rfl

private theorem setPhysMemAvail_mem_write_adv (s : State) (n k1 k2 : Nat)
    (m : Memory) (v : BitVec 64) (delta : Nat) (hk : k1 = k2 + delta) :
    ((((s.setPhysMemAvail n).setMem m).setPhysMemAvail k1).writeReg64 Reg.x0 v).advancePC =
      (((((s.setMem m).setPhysMemAvail k2).writeReg64 Reg.x0 v).advancePC).setPhysMemAvail
        (((((s.setMem m).setPhysMemAvail k2).writeReg64 Reg.x0 v).advancePC).physMemAvail + delta)) := by
  subst hk; rfl

private theorem setPhysMemAvail_brk_mem_write_adv (s : State) (n k1 k2 : Nat)
    (b : BitVec 64) (m : Memory) (v : BitVec 64) (delta : Nat) (hk : k1 = k2 + delta) :
    (((((s.setPhysMemAvail n).setBrk b).setMem m).setPhysMemAvail k1).writeReg64 Reg.x0 v).advancePC =
      ((((((s.setBrk b).setMem m).setPhysMemAvail k2).writeReg64 Reg.x0 v).advancePC).setPhysMemAvail
        ((((((s.setBrk b).setMem m).setPhysMemAvail k2).writeReg64 Reg.x0 v).advancePC).physMemAvail + delta)) := by
  subst hk; rfl

private theorem setPhysMemAvail_mem_oracle_write_adv (s : State) (n k1 k2 : Nat)
    (m : Memory) (v : BitVec 64) (delta : Nat) (hk : k1 = k2 + delta) :
    (((((s.setPhysMemAvail n).setMem m).setPhysMemAvail k1).nextOracle).writeReg64 Reg.x0 v).advancePC =
      ((((((s.setMem m).setPhysMemAvail k2).nextOracle).writeReg64 Reg.x0 v).advancePC).setPhysMemAvail
        ((((((s.setMem m).setPhysMemAvail k2).nextOracle).writeReg64 Reg.x0 v).advancePC).physMemAvail + delta)) := by
  subst hk; rfl

private theorem svcSim_of_ite {c : Prop} [inst : Decidable c] {aHi bHi aLo bLo : State} {delta : Nat}
    (ht : aLo.status = .OutOfMemory ∨ aHi = aLo.setPhysMemAvail (aLo.physMemAvail + delta))
    (hf : bLo.status = .OutOfMemory ∨ bHi = bLo.setPhysMemAvail (bLo.physMemAvail + delta)) :
    (if c then aLo else bLo).status = .OutOfMemory ∨
      (if c then aHi else bHi) =
        (if c then aLo else bLo).setPhysMemAvail
          ((if c then aLo else bLo).physMemAvail + delta) := by
  cases inst
  · exact hf
  · exact ht

private theorem svcSim_of_budget_ite {need availLo availHi delta : Nat}
    {sHi sLo okHi okLo : State}
    (hle : need ≤ availLo → need ≤ availHi)
    (hok : need ≤ availLo → okHi = okLo.setPhysMemAvail (okLo.physMemAvail + delta)) :
    (if !decide (need ≤ availLo) then sLo.setStatus .OutOfMemory else okLo).status = .OutOfMemory ∨
      (if !decide (need ≤ availHi) then sHi.setStatus .OutOfMemory else okHi) =
        (if !decide (need ≤ availLo) then sLo.setStatus .OutOfMemory else okLo).setPhysMemAvail
          ((if !decide (need ≤ availLo) then sLo.setStatus .OutOfMemory else okLo).physMemAvail +
            delta) := by
  by_cases h : need ≤ availLo
  · have h' : need ≤ availHi := hle h
    cases hd : decide (need ≤ availLo)
    · exact absurd h (of_decide_eq_false hd)
    · cases hd' : decide (need ≤ availHi)
      · exact absurd h' (of_decide_eq_false hd')
      · exact Or.inr (hok h)
  · cases hd : decide (need ≤ availLo)
    · exact Or.inl rfl
    · exact absurd (of_decide_eq_true hd) h

private theorem svcSim_execMunmap (delta : Nat) : SvcSim delta execMunmap := by
  intro s
  dsimp only [execMunmap]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_physMemAvail]
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  exact Or.inr (setPhysMemAvail_mem_write_adv s _ _ _ _ _ delta (by omega))

private theorem svcSim_execBrk (delta : Nat) : SvcSim delta execBrk := by
  intro s
  dsimp only [execBrk]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_brkStart]
  repeat rw [setPhysMemAvail_brk]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_physMemAvail]
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite
  · apply svcSim_of_ite; · exact Or.inr rfl
    apply svcSim_of_ite; · exact Or.inr rfl
    exact Or.inr (setPhysMemAvail_brk_mem_write_adv s _ _ _ _ _ _ delta (by omega))
  · apply svcSim_of_ite
    · exact Or.inr rfl
    · exact svcSim_of_budget_ite (by omega)
        (fun _ => setPhysMemAvail_brk_mem_write_adv s _ _ _ _ _ _ delta (by omega))

private theorem svcSim_execMprotect (delta : Nat) : SvcSim delta execMprotect := by
  intro s
  dsimp only [execMprotect]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_physMemAvail]
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite
  · exact svcSim_of_ite (Or.inr rfl)
      (svcSim_of_ite (Or.inr rfl) (svcSim_of_ite (Or.inr rfl) (Or.inr rfl)))
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite
  · exact svcSim_of_ite (Or.inr rfl) (Or.inr rfl)
  · apply svcSim_of_ite
    · exact Or.inr rfl
    · exact svcSim_of_budget_ite (by omega)
        (fun _ => setPhysMemAvail_mem_write_adv s _ _ _ _ _ delta (by omega))

private theorem svcSim_execMmap (delta : Nat) : SvcSim delta execMmap := by
  intro s
  dsimp only [execMmap]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_oracle]
  repeat rw [setPhysMemAvail_oracleIdx]
  repeat rw [setPhysMemAvail_physMemAvail]
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite
  · apply svcSim_of_ite; · exact Or.inr rfl
    apply svcSim_of_ite; · exact Or.inr rfl
    apply svcSim_of_ite
    · exact Or.inr (setPhysMemAvail_mem_write_adv s _ _ _ _ _ delta (by omega))
    · exact svcSim_of_budget_ite (by omega)
        (fun _ => setPhysMemAvail_mem_write_adv s _ _ _ _ _ delta (by omega))
  · cases sanitizeMmapAddr s.mem (s.oracle.mmap s.oracleIdx)
        (Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat) with
    | none => exact Or.inl rfl
    | some base =>
      try dsimp only
      apply svcSim_of_ite
      · exact Or.inr rfl
      · exact svcSim_of_budget_ite (by omega)
          (fun _ => setPhysMemAvail_mem_oracle_write_adv s _ _ _ _ _ delta (by omega))

private theorem svcSim_execMremap (delta : Nat) : SvcSim delta execMremap := by
  intro s
  dsimp only [execMremap]
  repeat rw [setPhysMemAvail_readReg64]
  repeat rw [setPhysMemAvail_mem]
  repeat rw [setPhysMemAvail_oracle]
  repeat rw [setPhysMemAvail_oracleIdx]
  repeat rw [setPhysMemAvail_physMemAvail]
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite
  · exact svcSim_of_ite (Or.inr rfl)
      (svcSim_of_ite (Or.inr rfl) (svcSim_of_ite (Or.inr rfl) (Or.inr rfl)))
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite; · exact Or.inr rfl
  apply svcSim_of_ite
  · cases hd : decide (Arm64.pageAlignUp (s.readReg64 Reg.x2).toNat ≤
        Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat)
    · simp only [Bool.false_eq_true, ↓reduceIte]
      apply svcSim_of_ite; · exact Or.inr rfl
      exact svcSim_of_budget_ite (by omega)
        (fun _ => setPhysMemAvail_mem_oracle_write_adv s _ _ _ _ _ delta (by omega))
    · simp only [↓reduceIte]
      have hle := of_decide_eq_true hd
      exact Or.inr (setPhysMemAvail_mem_oracle_write_adv s _ _ _ _ _ delta (by omega))
  · cases sanitizeMmapAddr
        (s.mem.unmapNonFrozen (untaggedAddr (s.readReg64 Reg.x0))
          (Arm64.pageAlignUp (s.readReg64 Reg.x1).toNat))
        (s.oracle.mmap s.oracleIdx)
        (Arm64.pageAlignUp (s.readReg64 Reg.x2).toNat) with
    | none => exact Or.inr rfl
    | some newBase =>
      try dsimp only
      exact svcSim_of_budget_ite (by omega)
        (fun _ => setPhysMemAvail_mem_oracle_write_adv s _ _ _ _ _ delta (by omega))

private theorem svcSim_dispatch (delta : Nat) :
    ∀ (table : List (BitVec 64 × (State → State))),
      (∀ p ∈ table, SvcSim delta p.2) →
      SvcSim delta (Syscall.dispatch table)
  | [], _ => fun _ => Or.inr rfl
  | (nr, h) :: rest, hall => by
    intro s
    unfold Syscall.dispatch List.find?
    rw [setPhysMemAvail_readReg64]
    cases nr == s.readReg64 Reg.x8
    · exact svcSim_dispatch delta rest (fun p hp => hall p (List.mem_cons_of_mem _ hp)) s
    · exact hall (nr, h) (List.Mem.head _) s

private theorem svcSim_standard (delta : Nat) : SvcSim delta Syscall.standard := by
  apply svcSim_dispatch delta Syscall.standardTable
  intro p hp
  simp only [Syscall.standardTable, Syscall.stdioTable, Syscall.fileIoOnlyTable,
    Syscall.pollTable, Syscall.allocTable, Syscall.signalsTable, Syscall.timeTable,
    Syscall.randomTable, Syscall.miscTable, List.mem_append, List.mem_cons,
    List.not_mem_nil, or_false] at hp
  rcases hp with (((((((hp | hp) | hp) | hp) | hp) | hp) | hp) | hp)
  · rcases hp with rfl | rfl | rfl | rfl | rfl | rfl
    · exact svcSim_of_physMemInv delta physMemInv_execRead
    · exact svcSim_of_physMemInv delta physMemInv_execWrite
    · exact svcSim_of_physMemInv delta physMemInv_execReadv
    · exact svcSim_of_physMemInv delta physMemInv_execWritev
    · exact svcSim_of_physMemInv delta physMemInv_execExit
    · exact svcSim_of_physMemInv delta physMemInv_execExit
  · rcases hp with rfl | rfl | rfl | rfl | rfl | rfl | rfl
    · exact svcSim_of_physMemInv delta physMemInv_execFcntl
    · exact svcSim_of_physMemInv delta physMemInv_execIoctl
    · exact svcSim_of_physMemInv delta physMemInv_execOpenat
    · exact svcSim_of_physMemInv delta physMemInv_execClose
    · exact svcSim_of_physMemInv delta physMemInv_execLseek
    · exact svcSim_of_physMemInv delta physMemInv_execPread64
    · exact svcSim_of_physMemInv delta physMemInv_execFstat
  · rcases hp with rfl
    exact svcSim_of_physMemInv delta physMemInv_execPpoll
  · rcases hp with rfl | rfl | rfl | rfl | rfl | rfl
    · exact svcSim_execBrk delta
    · exact svcSim_execMunmap delta
    · exact svcSim_execMremap delta
    · exact svcSim_execMmap delta
    · exact svcSim_execMprotect delta
    · exact svcSim_of_physMemInv delta physMemInv_execMadvise
  · rcases hp with rfl | rfl | rfl | rfl | rfl
    · exact svcSim_of_physMemInv delta physMemInv_execTkill
    · exact svcSim_of_physMemInv delta physMemInv_execTgkill
    · exact svcSim_of_physMemInv delta physMemInv_execSigaltstack
    · exact svcSim_of_physMemInv delta physMemInv_execRtSigaction
    · exact svcSim_of_physMemInv delta physMemInv_execRtSigprocmask
  · rcases hp with rfl
    exact svcSim_of_physMemInv delta physMemInv_execClockGettime
  · rcases hp with rfl
    exact svcSim_of_physMemInv delta physMemInv_execGetrandom
  · rcases hp with rfl | rfl | rfl | rfl | rfl
    · exact svcSim_of_physMemInv delta physMemInv_execSetTidAddress
    · exact svcSim_of_physMemInv delta physMemInv_execFutex
    · exact svcSim_of_physMemInv delta physMemInv_execSchedGetaffinity
    · exact svcSim_of_physMemInv delta physMemInv_execGetpid
    · exact svcSim_of_physMemInv delta physMemInv_execGetpid

private theorem svcSim_evalSvc {svc : State → State} (delta : Nat) (hsvc : SvcSim delta svc) :
    SvcSim delta (evalSvc svc) := by
  intro s
  rcases hsvc s with hoom | heq
  · exact Or.inl hoom
  · refine Or.inr ?_
    unfold evalSvc
    rw [heq]
    rfl

private theorem svcSim_pureMem_evalInst (delta : Nat) (inst : Instr) :
    SvcSim delta (Program.pureMem.evalInst inst) := by
  by_cases h : inst = .system false 0#16
  · subst h
    intro s
    change (evalSvc Syscall.standard s).status = .OutOfMemory ∨
      evalSvc Syscall.standard (s.setPhysMemAvail (s.physMemAvail + delta)) =
        (evalSvc Syscall.standard s).setPhysMemAvail ((evalSvc Syscall.standard s).physMemAvail + delta)
    exact svcSim_evalSvc delta (svcSim_standard delta) s
  · have heq : Program.pureMem.evalInst inst = execInstWithSvc noSyscalls inst := by
      funext s
      exact execInstWithSvc_eq_noSyscalls_of_ne_svc (evalSvc Syscall.standard) inst h s
    rw [heq]
    exact svcSim_of_physMemInv delta (physMemInv_execInst_noSyscalls inst)

private theorem step_pureMem_exists_of_running {s : State} (hrun : s.status = .Running) :
    ∃ s', Step Program.pureMem s s' := by
  cases hfetch : Program.pureMem.fetchMem s.mem s.pc with
  | none => exact ⟨_, Step.halt_unmapped hrun hfetch rfl⟩
  | some inst => exact ⟨_, Step.exec hrun hfetch⟩

private theorem step_pureMem_physMem_shift {sLo sLo' : State} (delta : Nat)
    (hstep : Step Program.pureMem sLo sLo') :
    ∃ sHi',
      Step Program.pureMem (sLo.setPhysMemAvail (sLo.physMemAvail + delta)) sHi' ∧
      (sLo'.status = .OutOfMemory ∨ sHi' = sLo'.setPhysMemAvail (sLo'.physMemAvail + delta)) := by
  cases hstep with
  | exec h_run h_fetch =>
    exact ⟨_, Step.exec h_run h_fetch, svcSim_pureMem_evalInst delta _ sLo⟩
  | halt_unmapped h_run h_fetch h_ext =>
    exact ⟨_, Step.halt_unmapped h_run h_fetch h_ext, Or.inr rfl⟩
  | extern _ h_ext _ _ => cases h_ext
  | extern_fault _ h_ext _ => cases h_ext

private theorem step_status_running' {prog : Program} {s s' : State}
    (h : Step prog s s') : s.status = .Running := by
  cases h <;> assumption

private theorem step_pureMem_det' {s s1 s2 : State}
    (h1 : Step Program.pureMem s s1) (h2 : Step Program.pureMem s s2) : s1 = s2 := by
  cases h1 with
  | exec _ hf1 =>
    cases h2 with
    | exec _ hf2 => rw [hf1] at hf2; injection hf2 with heq; subst heq; rfl
    | halt_unmapped _ hf2 _ => rw [hf1] at hf2; cases hf2
    | extern _ he _ _ => cases he
    | extern_fault _ he _ => cases he
  | halt_unmapped _ hf1 _ =>
    cases h2 with
    | exec _ hf2 => rw [hf1] at hf2; cases hf2
    | halt_unmapped _ _ _ => rfl
    | extern _ he _ _ => cases he
    | extern_fault _ he _ => cases he
  | extern _ he _ _ => cases he
  | extern_fault _ he _ => cases he

private theorem processRunsTo_mono_oom' {prog : Program} {s0 : State}
    {post : ProcessOutcome → Prop} {oom1 oom2 : State → Prop}
    (hoom : ∀ s, oom1 s → oom2 s)
    (h : ProcessRunsTo prog s0 post oom1) :
    ProcessRunsTo prog s0 post oom2 := by
  refine ⟨?_, fun s' hsteps => ?_⟩
  · rcases h.1 with hex | ⟨sf, hsteps, hst, ho⟩
    · exact Or.inl hex
    · exact Or.inr ⟨sf, hsteps, hst, hoom sf ho⟩
  · rcases h.2 s' hsteps with hex | ⟨hst, ho⟩ | hrun
    · exact Or.inl hex
    · exact Or.inr (Or.inl ⟨hst, hoom s' ho⟩)
    · exact Or.inr (Or.inr hrun)

private inductive SafeRunGen (onExit : ProcessOutcome → Prop) (onOom : State → Prop) :
    State → Prop where
  | exited {s : State} {code : BitVec 64}
      (hst : s.status = .Exited code)
      (hout : onExit (ProcessOutcome.ofState code s)) :
      SafeRunGen onExit onOom s
  | signaled {s : State} {sig : BitVec 7}
      (hst : s.status = .Signaled sig)
      (hout : onExit (ProcessOutcome.ofSignal sig s)) :
      SafeRunGen onExit onOom s
  | oom {s : State}
      (hst : s.status = .OutOfMemory)
      (hoom : onOom s) :
      SafeRunGen onExit onOom s
  | step {s s' : State}
      (hrun : s.status = .Running)
      (hstep : Step Program.pureMem s s')
      (hnext : SafeRunGen onExit onOom s') :
      SafeRunGen onExit onOom s

private theorem safeRunGen_to_processTerminates {onExit : ProcessOutcome → Prop}
    {onOom : State → Prop} {s0 : State}
    (h : SafeRunGen onExit onOom s0) :
    ProcessTerminates Program.pureMem s0 onExit onOom := by
  induction h with
  | exited hst hout =>
    exact Or.inl ⟨_, ⟨_, .refl _, Or.inl ⟨_, hst, rfl⟩⟩, hout⟩
  | signaled hst hout =>
    exact Or.inl ⟨_, ⟨_, .refl _, Or.inr ⟨_, hst, rfl⟩⟩, hout⟩
  | oom hst hoom =>
    exact Or.inr ⟨_, .refl _, hst, hoom⟩
  | step _ hstep _ ih =>
    rcases ih with ⟨out, ⟨sf, hsteps, hterm⟩, hout⟩ | ⟨sf, hsteps, hoom, ho⟩
    · exact Or.inl ⟨out, ⟨sf, .step hstep hsteps, hterm⟩, hout⟩
    · exact Or.inr ⟨sf, .step hstep hsteps, hoom, ho⟩

private theorem safeRunGen_steps_inv {onExit : ProcessOutcome → Prop}
    {onOom : State → Prop} {s0 s' : State}
    (h : SafeRunGen onExit onOom s0) (hsteps : Steps Program.pureMem s0 s') :
    SafeRunGen onExit onOom s' := by
  induction hsteps with
  | refl => exact h
  | step h1 _ ih =>
    cases h with
    | exited hst _ =>
      have hr := step_status_running' h1; rw [hst] at hr; cases hr
    | signaled hst _ =>
      have hr := step_status_running' h1; rw [hst] at hr; cases hr
    | oom hst _ =>
      have hr := step_status_running' h1; rw [hst] at hr; cases hr
    | step _ hstep hnext =>
      have heq := step_pureMem_det' h1 hstep
      subst heq
      exact ih hnext

private theorem safeRunGen_to_processRunsTo {onExit : ProcessOutcome → Prop}
    {onOom : State → Prop} {s0 : State}
    (h : SafeRunGen onExit onOom s0) :
    ProcessRunsTo Program.pureMem s0 onExit onOom := by
  refine ⟨safeRunGen_to_processTerminates h, fun s' hsteps => ?_⟩
  cases safeRunGen_steps_inv h hsteps with
  | exited hst hout =>
    exact Or.inl ⟨_, Or.inl ⟨_, hst, rfl⟩, hout⟩
  | signaled hst hout =>
    exact Or.inl ⟨_, Or.inr ⟨_, hst, rfl⟩, hout⟩
  | oom hst hoom =>
    exact Or.inr (Or.inl ⟨hst, hoom⟩)
  | step hrun hstep _ =>
    exact Or.inr (Or.inr ⟨hrun, _, hstep⟩)

private theorem safeRunGen_of_steps_terminated {onExit : ProcessOutcome → Prop}
    {s sf : State} {out : ProcessOutcome}
    (hsteps : Steps Program.pureMem s sf)
    (hterm : ProcessTerminatedOutcome sf out)
    (hout : onExit out) :
    SafeRunGen onExit (fun _ => False) s := by
  induction hsteps with
  | refl =>
    rcases hterm with ⟨code, hst, heq⟩ | ⟨sig, hst, heq⟩
    · exact .exited hst (heq ▸ hout)
    · exact .signaled hst (heq ▸ hout)
  | step h1 _ ih =>
    exact .step (step_status_running' h1) h1 (ih hterm)

private theorem safeRunGen_of_processRunsTo {s0 : State} {post : ProcessOutcome → Prop}
    (h : ProcessRunsTo Program.pureMem s0 post (fun _ => False)) :
    SafeRunGen post (fun _ => False) s0 := by
  rcases h.1 with ⟨out, ⟨sf, hsteps, hterm⟩, hout⟩ | ⟨_, _, _, hfalse⟩
  · exact safeRunGen_of_steps_terminated hsteps hterm hout
  · exact False.elim hfalse

private theorem safeRunGen_not_oom {onExit : ProcessOutcome → Prop} {s : State}
    (h : SafeRunGen onExit (fun _ => False) s) : s.status ≠ .OutOfMemory := by
  intro hoom
  cases h with
  | exited hst _ => rw [hst] at hoom; cases hoom
  | signaled hst _ => rw [hst] at hoom; cases hoom
  | oom _ hfalse => exact False.elim hfalse
  | step hrun _ _ => rw [hrun] at hoom; cases hoom

private theorem safeRunGen_physMem_shift {onExit : ProcessOutcome → Prop} {s : State}
    (delta : Nat) (h : SafeRunGen onExit (fun _ => False) s) :
    SafeRunGen onExit (fun _ => False) (s.setPhysMemAvail (s.physMemAvail + delta)) := by
  induction h with
  | exited hst hout =>
    exact .exited hst hout
  | signaled hst hout =>
    exact .signaled hst hout
  | oom _ hfalse =>
    exact False.elim hfalse
  | step hrun hstep hnext ih =>
    obtain ⟨sHi', hstepHi, hcases⟩ := step_pureMem_physMem_shift delta hstep
    rcases hcases with hoom | heq
    · exact absurd hoom (safeRunGen_not_oom hnext)
    · rw [← heq] at ih
      exact .step hrun hstepHi ih

private theorem safeRunGen_down_of_shift_aux {onExit : ProcessOutcome → Prop}
    {sHi : State} (h : SafeRunGen onExit (fun _ => False) sHi) :
    ∀ (sLo : State) (delta : Nat),
      sHi = sLo.setPhysMemAvail (sLo.physMemAvail + delta) →
      SafeRunGen onExit (fun _ => True) sLo := by
  induction h with
  | exited hst hout =>
    intro sLo delta heq; subst heq
    exact .exited hst hout
  | signaled hst hout =>
    intro sLo delta heq; subst heq
    exact .signaled hst hout
  | oom _ hfalse =>
    exact False.elim hfalse
  | step hrunHi hstepHi _ ih =>
    intro sLo delta heq; subst heq
    have hrunLo : sLo.status = .Running := hrunHi
    obtain ⟨sLo', hstepLo⟩ := step_pureMem_exists_of_running hrunLo
    obtain ⟨sHi', hstepHi', hcases⟩ := step_pureMem_physMem_shift delta hstepLo
    have hdet := step_pureMem_det' hstepHi hstepHi'
    subst hdet
    rcases hcases with hoom | hsim
    · exact .step hrunLo hstepLo (.oom hoom trivial)
    · exact .step hrunLo hstepLo (ih sLo' delta hsim)

/-- Upward physical-memory monotonicity (`+ delta`) for `Program.pureMem`: adding `delta` bytes of
    initial `physMemAvail` to an OOM-free (`oom := fun _ => False`) run preserves termination,
    step safety, and zero-OOM freedom with the exact same `post`. -/
theorem processRunsTo_of_physMem_add {s : State} {post : ProcessOutcome → Prop} (delta : Nat)
    (h : ProcessRunsTo Program.pureMem s post (fun _ => False)) :
    ProcessRunsTo Program.pureMem (s.setPhysMemAvail (s.physMemAvail + delta)) post
      (fun _ => False) :=
  safeRunGen_to_processRunsTo (safeRunGen_physMem_shift delta (safeRunGen_of_processRunsTo h))

/-- Upward physical-memory monotonicity (`s.physMemAvail ≤ m`) for `Program.pureMem`: raising
    `physMemAvail` to any `m ≥ s.physMemAvail` preserves `ProcessRunsTo ... (fun _ => False)`. -/
theorem processRunsTo_of_physMem_ge {s : State} {post : ProcessOutcome → Prop} {m : Nat}
    (hle : s.physMemAvail ≤ m)
    (h : ProcessRunsTo Program.pureMem s post (fun _ => False)) :
    ProcessRunsTo Program.pureMem (s.setPhysMemAvail m) post (fun _ => False) := by
  have hm : m = s.physMemAvail + (m - s.physMemAvail) := by omega
  rw [hm]
  exact processRunsTo_of_physMem_add (m - s.physMemAvail) h

/-- Bidirectional physical-memory shift simulation for `Program.pureMem`: if `s.setPhysMemAvail B`
    runs to completion without OOM (`oom := fun _ => False`) for some budget `B : Nat`, then for
    **any** initial physical-memory budget (`s.physMemAvail < B` or `B ≤ s.physMemAvail`), `s`
    either terminates with the same `post` or stops cleanly with `.OutOfMemory`
    (`oom := fun _ => True`). -/
theorem processRunsTo_of_physMem_shift {s : State} {post : ProcessOutcome → Prop} (B : Nat)
    (h : ProcessRunsTo Program.pureMem (s.setPhysMemAvail B) post (fun _ => False)) :
    ProcessRunsTo Program.pureMem s post (fun _ => True) := by
  by_cases hle : B ≤ s.physMemAvail
  · have hge : (s.setPhysMemAvail B).physMemAvail ≤ s.physMemAvail := hle
    have hup := processRunsTo_of_physMem_ge hge h
    rw [setPhysMemAvail_idem, setPhysMemAvail_self] at hup
    exact processRunsTo_mono_oom' (fun _ hf => False.elim hf) hup
  · have hB : B = s.physMemAvail + (B - s.physMemAvail) := by omega
    have hsr := safeRunGen_of_processRunsTo h
    refine safeRunGen_to_processRunsTo
      (safeRunGen_down_of_shift_aux hsr s (B - s.physMemAvail) ?_)
    exact congrArg s.setPhysMemAvail hB

/-- `ElfImage.loadState` depends on `inputs.init.physMemAvail` solely by setting
    `s0.physMemAvail := inputs.init.physMemAvail`. -/
theorem loadState_with_physMemAvail (img : ElfImage) (inputs : ProcessInputs) (m : Nat) :
    img.loadState { inputs with init := { inputs.init with physMemAvail := m } } =
      (img.loadState inputs).map (fun s0 => s0.setPhysMemAvail m) := by
  unfold ElfImage.loadState
  have hstk :
      buildInitialStack img { inputs with init := { inputs.init with physMemAvail := m } } =
        buildInitialStack img inputs := rfl
  have hfs :
      initFsState { inputs with init := { inputs.init with physMemAvail := m } } =
        initFsState inputs := rfl
  dsimp only
  rw [hstk, hfs]
  split
  · rfl
  · split
    · rfl
    · split
      · rfl
      · cases buildInitialStack img inputs <;> rfl

/-- `ProcessInputs.Valid` is independent of `inputs.init.physMemAvail`. -/
@[simp] theorem valid_with_physMemAvail (inputs : ProcessInputs) (m : Nat) :
    ({ inputs with init := { inputs.init with physMemAvail := m } } : ProcessInputs).Valid ↔
      inputs.Valid := by
  constructor <;>
    rintro ⟨⟨h1, h2, h3, h4, h5⟩, ⟨haux, ⟨s1, s2, s3, s4, s5⟩⟩, ⟨f1, f2, f3, f4, f5⟩⟩ <;>
    exact ⟨⟨h1, h2, h3, h4, h5⟩, ⟨haux, ⟨s1, s2, s3, s4, s5⟩⟩, ⟨f1, f2, f3, f4, f5⟩⟩

/-- Lift a budgeted OOM-free whole-binary theorem (`ElfRunsTo` under
    `pre inputs ∧ minPhysMem inputs ≤ inputs.init.physMemAvail` with `oom := fun _ _ => False`) to
    an unconditional-memory whole-binary theorem (`ElfRunsTo elfBytes pre post (fun _ _ => True)`)
    requiring neither `img.brkStart` nor `inputs.Valid` side-conditions. -/
theorem elfRunsTo_oomTrue_of_budgeted {elfBytes : List (BitVec 8)}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    (minPhysMem : ProcessInputs → Nat)
    (hbud : ElfRunsTo elfBytes
      (fun inputs => pre inputs ∧ minPhysMem inputs ≤ inputs.init.physMemAvail)
      post (fun _ _ => False) Program.pureMem)
    (hpre_shift : ∀ inputs m, pre inputs →
      pre { inputs with init := { inputs.init with physMemAvail := m } } := by
        intro inputs m h; simpa using h)
    (hpost_eq : ∀ inputs m,
      post { inputs with init := { inputs.init with physMemAvail := m } } = post inputs := by
        intros; rfl)
    (hmin_eq : ∀ inputs m,
      minPhysMem { inputs with init := { inputs.init with physMemAvail := m } } =
        minPhysMem inputs := by intros; rfl) :
    ElfRunsTo elfBytes pre post (fun _ _ => True) Program.pureMem := by
  obtain ⟨img, hparse, hrun⟩ := hbud
  refine ⟨img, hparse, fun inputs hpre => ?_⟩
  let B := minPhysMem inputs
  let inputsB : ProcessInputs := { inputs with init := { inputs.init with physMemAvail := B } }
  have hpreB : pre inputsB := hpre_shift inputs B hpre
  have hminB : minPhysMem inputsB ≤ inputsB.init.physMemAvail := by
    change minPhysMem inputsB ≤ B
    rw [hmin_eq inputs B]
    exact Nat.le_refl B
  obtain ⟨sB, hsB, hrunsB⟩ := hrun inputsB ⟨hpreB, hminB⟩
  rw [loadState_with_physMemAvail] at hsB
  cases hs0 : img.loadState inputs with
  | error _ =>
    rw [hs0] at hsB
    simp only [Except.map] at hsB
    cases hsB
  | ok s0 =>
    rw [hs0] at hsB
    simp only [Except.map] at hsB
    injection hsB with hsB_eq
    subst hsB_eq
    rw [hpost_eq inputs B] at hrunsB
    exact ⟨s0, rfl, processRunsTo_of_physMem_shift B hrunsB⟩

/-- Whole-binary `ElfRunsTo ... (fun _ _ => True)` adequacy at VA slot granularity `g` from
    budgeted `ExecAt`: if `ExecAt` holds whenever `minPhysMem inputs ≤ inputs.init.physMemAvail`,
    then `ElfRunsTo` holds with `oom := fun _ _ => True` for **all** `inputs` satisfying `pre`
    regardless of initial `physMemAvail`. -/
theorem elfRunsTo_universal_of_execAt_budgeted_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    (minPhysMem : ProcessInputs → Nat)
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → minPhysMem inputs ≤ inputs.init.physMemAvail →
      img.loadState inputs = .ok s0 →
      fullStateWorldAt g s0 ⊢ ExecAt (post inputs) img.entry)
    (hpre_shift : ∀ inputs m, pre inputs →
      pre { inputs with init := { inputs.init with physMemAvail := m } } := by
        intro inputs m h; simpa using h)
    (hpost_eq : ∀ inputs m,
      post { inputs with init := { inputs.init with physMemAvail := m } } = post inputs := by
        intros; rfl)
    (hmin_eq : ∀ inputs m,
      minPhysMem { inputs with init := { inputs.init with physMemAvail := m } } =
        minPhysMem inputs := by intros; rfl) :
    ElfRunsTo elfBytes pre post (fun _ _ => True) Program.pureMem :=
  elfRunsTo_oomTrue_of_budgeted minPhysMem
    (elfRunsTo_of_loadState_execAt_at g hparse hbrk
      (fun inputs h => hvalid inputs h.1)
      (fun inputs s0 h hs0 => hexec inputs s0 h.1 h.2 hs0))
    hpre_shift hpost_eq hmin_eq

theorem elfRunsTo_universal_of_execAt_budgeted {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    (minPhysMem : ProcessInputs → Nat)
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hexec : ∀ inputs s0, pre inputs → minPhysMem inputs ≤ inputs.init.physMemAvail →
      img.loadState inputs = .ok s0 →
      fullStateWorld s0 ⊢ ExecAt (post inputs) img.entry)
    (hpre_shift : ∀ inputs m, pre inputs →
      pre { inputs with init := { inputs.init with physMemAvail := m } } := by
        intro inputs m h; simpa using h)
    (hpost_eq : ∀ inputs m,
      post { inputs with init := { inputs.init with physMemAvail := m } } = post inputs := by
        intros; rfl)
    (hmin_eq : ∀ inputs m,
      minPhysMem { inputs with init := { inputs.init with physMemAvail := m } } =
        minPhysMem inputs := by intros; rfl) :
    ElfRunsTo elfBytes pre post (fun _ _ => True) Program.pureMem :=
  elfRunsTo_oomTrue_of_budgeted minPhysMem
    (elfRunsTo_of_loadState_execAt hparse hbrk
      (fun inputs h => hvalid inputs h.1)
      (fun inputs s0 h hs0 => hexec inputs s0 h.1 h.2 hs0))
    hpre_shift hpost_eq hmin_eq

/-- Whole-binary `ElfRunsTo ... (fun _ _ => True)` adequacy at VA slot granularity `g` from
    budgeted `Reaches ... ⌜False⌝`. -/
theorem elfRunsTo_universal_of_budgeted_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    (minPhysMem : ProcessInputs → Nat)
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hrun : ∀ inputs s0, pre inputs → minPhysMem inputs ≤ inputs.init.physMemAvail →
      img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry (fullStateWorldAt g s0) (fun _ => ⌜False⌝))
    (hpre_shift : ∀ inputs m, pre inputs →
      pre { inputs with init := { inputs.init with physMemAvail := m } } := by
        intro inputs m h; simpa using h)
    (hpost_eq : ∀ inputs m,
      post { inputs with init := { inputs.init with physMemAvail := m } } = post inputs := by
        intros; rfl)
    (hmin_eq : ∀ inputs m,
      minPhysMem { inputs with init := { inputs.init with physMemAvail := m } } =
        minPhysMem inputs := by intros; rfl) :
    ElfRunsTo elfBytes pre post (fun _ _ => True) Program.pureMem :=
  elfRunsTo_oomTrue_of_budgeted minPhysMem
    (elfRunsTo_of_loadState_reaches_at g hparse hbrk
      (fun inputs h => hvalid inputs h.1)
      (fun inputs s0 h hs0 => hrun inputs s0 h.1 h.2 hs0))
    hpre_shift hpost_eq hmin_eq

/-- Whole-binary `ElfRunsTo ... (fun _ _ => True)` adequacy from budgeted `Reaches ... ⌜False⌝`:
    prove `Reaches (post inputs) img.entry (fullStateWorld s0) (fun _ => ⌜False⌝)` under a dynamic
    memory floor `minPhysMem inputs ≤ inputs.init.physMemAvail`, and conclude unconditional-memory
    `ElfRunsTo elfBytes pre post (fun _ _ => True) Program.pureMem` for **every** `inputs`
    satisfying `pre`. -/
theorem elfRunsTo_universal_of_budgeted {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    (minPhysMem : ProcessInputs → Nat)
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, pre inputs → inputs.Valid)
    (hrun : ∀ inputs s0, pre inputs → minPhysMem inputs ≤ inputs.init.physMemAvail →
      img.loadState inputs = .ok s0 →
      Reaches (post inputs) img.entry (fullStateWorld s0) (fun _ => ⌜False⌝))
    (hpre_shift : ∀ inputs m, pre inputs →
      pre { inputs with init := { inputs.init with physMemAvail := m } } := by
        intro inputs m h; simpa using h)
    (hpost_eq : ∀ inputs m,
      post { inputs with init := { inputs.init with physMemAvail := m } } = post inputs := by
        intros; rfl)
    (hmin_eq : ∀ inputs m,
      minPhysMem { inputs with init := { inputs.init with physMemAvail := m } } =
        minPhysMem inputs := by intros; rfl) :
    ElfRunsTo elfBytes pre post (fun _ _ => True) Program.pureMem :=
  elfRunsTo_oomTrue_of_budgeted minPhysMem
    (elfRunsTo_of_loadState_reaches hparse hbrk
      (fun inputs h => hvalid inputs h.1)
      (fun inputs s0 h hs0 => hrun inputs s0 h.1 h.2 hs0))
    hpre_shift hpost_eq hmin_eq

/-! ## 4. Batch Disjoint `memPool` Carving & `ObjLink` Slice Bridges -/

private theorem addrRangeDom_iff {base : BitVec 64} {len : Nat} {a : BitVec 64}
    (hbound : base.toNat + len ≤ 2 ^ 64) :
    addrRangeDom base len a = true ↔ base.toNat ≤ a.toNat ∧ a.toNat < base.toNat + len := by
  unfold addrRangeDom
  rw [decide_eq_true_eq, BitVec.toNat_sub]
  have ha := a.isLt
  have hb := base.isLt
  omega

/-- Split the full 64-bit `memPool` into addresses `< bound` (static ELF segments) and addresses
    `≥ bound` (e.g. `STACK_BASE_MIN` for the dynamic user stack). -/
theorem memPool_split_at_bound (m : Memory) (bound : Nat) :
    memPool m (fun _ => true) =
      (memPool m (fun a => decide (a.toNat < bound)) ∗
       memPool m (fun a => decide (bound ≤ a.toNat))) := by
  have hcarve := memPool_carve m (dom := fun _ => true) (sub := fun a => decide (a.toNat < bound))
    (fun _ _ => rfl)
  have hdom : (fun a : BitVec 64 => true && !decide (a.toNat < bound)) =
      (fun a : BitVec 64 => decide (bound ≤ a.toNat)) := by
    funext a
    by_cases hlt : a.toNat < bound
    · have hle : ¬ (bound ≤ a.toNat) := by omega
      simp [hlt, hle]
    · have hle : bound ≤ a.toNat := by omega
      simp [hlt, hle]
  rw [hdom] at hcarve
  exact hcarve

private def DomDisjoint (x y : BitVec 64 × Nat) : Prop :=
  ∀ a : BitVec 64, addrRangeDom x.1 x.2 a = true → addrRangeDom y.1 y.2 a = false

private theorem memPool_carve_pairwise (m : Memory)
    (ivs : List (BitVec 64 × Nat)) (dom : BitVec 64 → Bool)
    (hpair : ivs.Pairwise DomDisjoint)
    (hsub : ∀ iv ∈ ivs, ∀ a : BitVec 64, addrRangeDom iv.1 iv.2 a = true → dom a = true) :
    memPool m dom ⊢ sepBig (ivs.map fun iv => memPool m (addrRangeDom iv.1 iv.2)) := by
  induction ivs generalizing dom with
  | nil =>
    simp only [List.map_nil, sepBig_nil]
    exact affine_elim _
  | cons iv rest ih =>
    rw [List.pairwise_cons] at hpair
    rcases hpair with ⟨hhead_disj, hrest_pair⟩
    have hiv_sub : ∀ a : BitVec 64, addrRangeDom iv.1 iv.2 a = true → dom a = true :=
      hsub iv (List.mem_cons_self ..)
    rw [memPool_carve m hiv_sub, List.map_cons, sepBig_cons]
    apply sepConj_mono_right
    apply ih (fun a => dom a && !addrRangeDom iv.1 iv.2 a) hrest_pair
    intro iv' hiv' a ha'
    have hdom_a : dom a = true := hsub iv' (List.mem_cons_of_mem iv hiv') a ha'
    have hnot_iv : addrRangeDom iv.1 iv.2 a = false := by
      cases h : addrRangeDom iv.1 iv.2 a
      · rfl
      · have hf := hhead_disj iv' hiv' a h
        rw [ha'] at hf
        cases hf
    rw [hdom_a, hnot_iv]
    rfl

/-- Batch-carve pairwise-disjoint intervals checked by `ObjLink.rangesDisjointIn ivs bound = true`
    out of `memPool m (fun a => decide (a.toNat < bound))`. -/
theorem memPool_carve_below {m : Memory} {ivs : List (BitVec 64 × Nat)} {bound : Nat}
    (hbound : bound ≤ 2 ^ 64)
    (hdisj : ObjLink.rangesDisjointIn ivs bound = true) :
    memPool m (fun a => decide (a.toNat < bound)) ⊢
      sepBig (ivs.map fun iv => memPool m (addrRangeDom iv.1 iv.2)) := by
  obtain ⟨hall_le, _⟩ := ObjLink.rangesDisjointIn_sound hdisj
  apply memPool_carve_pairwise
  · rw [List.pairwise_iff_getElem]
    intro i j hi hj hlt a ha_i
    cases ha_j : addrRangeDom ivs[j].1 ivs[j].2 a
    · rfl
    · exfalso
      have hk1 : (a - ivs[i].1).toNat < ivs[i].2 := of_decide_eq_true ha_i
      have hk2 : (a - ivs[j].1).toNat < ivs[j].2 := of_decide_eq_true ha_j
      have hne := ObjLink.rangesDisjointIn_addr_ne hdisj hbound hi hj (Nat.ne_of_lt hlt) hk1 hk2
      have heq1 : ivs[i].1 + BitVec.ofNat 64 (a - ivs[i].1).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
      have heq2 : ivs[j].1 + BitVec.ofNat 64 (a - ivs[j].1).toNat = a := by
        rw [BitVec.ofNat_toNat, BitVec.setWidth_eq, BitVec.add_comm, BitVec.sub_add_cancel]
      exact hne (heq1.trans heq2.symm)
  · intro iv hiv a ha
    have hb_iv : iv.1.toNat + iv.2 ≤ bound := hall_le iv hiv
    have ha_range := (addrRangeDom_iff (Nat.le_trans hb_iv hbound)).mp ha
    exact decide_eq_true (by omega)

/-- Batch-carve pairwise-disjoint intervals across the full 64-bit address space
    (`ObjLink.rangesDisjointIn ivs (2 ^ 64) = true`) from `memPool m (fun _ => true)`. -/
theorem memPool_carve_ranges {m : Memory} {ivs : List (BitVec 64 × Nat)}
    (hdisj : ObjLink.rangesDisjointIn ivs (2 ^ 64) = true) :
    memPool m (fun _ => true) ⊢
      sepBig (ivs.map fun (base, len) => memPool m (addrRangeDom base len)) := by
  have hdom : (fun _ : BitVec 64 => true) = (fun a : BitVec 64 => decide (a.toNat < 2 ^ 64)) := by
    funext a
    exact (decide_eq_true a.isLt).symm
  rw [hdom]
  exact memPool_carve_below (Nat.le_refl _) hdisj

/-- Carve a single interval `[base, base + len)` at or above `lo` from the upper `memPool`. -/
theorem memPool_carve_above {m : Memory} {lo : Nat} {base : BitVec 64} {len : Nat}
    (hlo : lo ≤ base.toNat)
    (hhi : base.toNat + len ≤ 2 ^ 64) :
    memPool m (fun a => decide (lo ≤ a.toNat)) ⊢
      memPool m (addrRangeDom base len) := by
  have hsub : ∀ a : BitVec 64, addrRangeDom base len a = true → decide (lo ≤ a.toNat) = true := by
    intro a ha
    have hr := (addrRangeDom_iff hhi).mp ha
    exact decide_eq_true (by omega)
  rw [memPool_carve m hsub]
  exact sepConj_elim_left _ _

/-- Split a contiguous `addrRangeDom addr (n1 + n2)` `memPool` into two adjacent slices. -/
theorem memPool_range_split (m : Memory) (addr : BitVec 64) {n1 n2 : Nat}
    (h : n1 + n2 ≤ 2 ^ 64) :
    memPool m (addrRangeDom addr (n1 + n2)) =
      (memPool m (addrRangeDom addr n1) ∗
       memPool m (addrRangeDom (addr + BitVec.ofNat 64 n1) n2)) := by
  by_cases hn2 : n2 = 0
  · subst hn2
    have hf : addrRangeDom (addr + BitVec.ofNat 64 n1) 0 = (fun _ => false) := by
      funext a; unfold addrRangeDom; simp
    rw [Nat.add_zero, hf, memPool_false, sepConj_emp]
  · have hn1_lt : n1 < 2 ^ 64 := by omega
    have hsub_eq : ∀ a : BitVec 64,
        (a - (addr + BitVec.ofNat 64 n1)).toNat =
          (2 ^ 64 + (a - addr).toNat - n1) % 2 ^ 64 := by
      intro a
      have heq : a - (addr + BitVec.ofNat 64 n1) = (a - addr) - BitVec.ofNat 64 n1 := by
        apply BitVec.eq_of_toNat_eq
        simp only [BitVec.toNat_sub, BitVec.toNat_add, BitVec.toNat_ofNat]
        omega
      rw [heq, BitVec.toNat_sub, BitVec.toNat_ofNat, Nat.mod_eq_of_lt hn1_lt]
      congr 1
      omega
    have hdisj : ∀ a : BitVec 64,
        !(addrRangeDom addr n1 a && addrRangeDom (addr + BitVec.ofNat 64 n1) n2 a) = true := by
      intro a
      unfold addrRangeDom
      rw [hsub_eq a]
      have hd := (a - addr).isLt
      by_cases hlt : (a - addr).toNat < n1
      · have hmod : (2 ^ 64 + (a - addr).toNat - n1) % 2 ^ 64 = 2 ^ 64 + (a - addr).toNat - n1 :=
          Nat.mod_eq_of_lt (by omega)
        have hge : ¬ (2 ^ 64 + (a - addr).toNat - n1 < n2) := by omega
        rw [decide_eq_true hlt, hmod, decide_eq_false hge]
        rfl
      · rw [decide_eq_false hlt]
        rfl
    have hunion : addrRangeDom addr (n1 + n2) =
        (fun a => addrRangeDom addr n1 a || addrRangeDom (addr + BitVec.ofNat 64 n1) n2 a) := by
      funext a
      unfold addrRangeDom
      rw [hsub_eq a]
      have hd := (a - addr).isLt
      by_cases hlt : (a - addr).toNat < n1
      · have hlt2 : (a - addr).toNat < n1 + n2 := by omega
        rw [decide_eq_true hlt2, decide_eq_true hlt, Bool.true_or]
      · have hmod : (2 ^ 64 + (a - addr).toNat - n1) % 2 ^ 64 = (a - addr).toNat - n1 := by
          have : 2 ^ 64 + (a - addr).toNat - n1 = 2 ^ 64 + ((a - addr).toNat - n1) := by omega
          rw [this, Nat.add_mod_left, Nat.mod_eq_of_lt (by omega)]
        rw [hmod, decide_eq_false hlt, Bool.false_or]
        by_cases hlt2 : (a - addr).toNat < n1 + n2
        · rw [decide_eq_true hlt2, decide_eq_true (by omega)]
        · rw [decide_eq_false hlt2, decide_eq_false (by omega)]
    rw [hunion, memPool_disjoint m hdisj]

private theorem memPool_range_ro_or_rx (m : Memory) :
    ∀ (bs : List (BitVec 8)) (addr : BitVec 64),
      bs.length ≤ 2 ^ 64 →
      (∀ i (hi : i < bs.length),
        (m.perm (addr + BitVec.ofNat 64 i) = some Perm.ro ∨
         m.perm (addr + BitVec.ofNat 64 i) = some Perm.rx) ∧
        m.isLazyFree (addr + BitVec.ofNat 64 i) = false ∧
        m.read8 (addr + BitVec.ofNat 64 i) = bs[i]'hi) →
      memPool m (addrRangeDom addr bs.length) ⊢ ptsTo addr .discarded bs
  | [], addr, _, _ => by
    have hf : addrRangeDom addr 0 = (fun _ => false) := by
      funext a; unfold addrRangeDom; simp
    simp only [List.length_nil, hf, memPool_false, ptsTo_nil]
    exact Entails.refl _
  | b :: rest, addr, hlen, hcells => by
    have hsplit := memPool_range_split m addr (n1 := 1) (n2 := rest.length)
      (by simp at hlen; omega)
    have hhead : memPool m (addrRangeDom addr 1) ⊢ ptsTo addr .discarded [b] := by
      have hc0 := hcells 0 (by simp)
      simp only [BitVec.add_zero, List.getElem_cons_zero] at hc0
      rcases hc0.1 with hro | hrx
      · have heq := memPool_range_ro m addr [b] (by simp) fun i hi => by
          have hi0 : i = 0 := by simp at hi; omega
          subst hi0
          simpa using ⟨hro, hc0.2⟩
        exact Entails.of_eq (by simpa only [List.length_singleton] using heq)
      · have heq := memPool_range_rx m addr [b] (by simp) fun i hi => by
          have hi0 : i = 0 := by simp at hi; omega
          subst hi0
          simpa using ⟨hrx, hc0.2⟩
        have heq' : memPool m (addrRangeDom addr 1) =
            (codeAt addr [b] ∗ ptsTo addr .discarded [b]) := by
          simpa only [List.length_singleton] using heq
        rw [heq']
        exact sepConj_elim_right _ _
    have htail : memPool m (addrRangeDom (addr + BitVec.ofNat 64 1) rest.length) ⊢
        ptsTo (addr + BitVec.ofNat 64 1) .discarded rest := by
      apply memPool_range_ro_or_rx m rest (addr + BitVec.ofNat 64 1) (by simp at hlen; omega)
      intro i hi
      have hci := hcells (1 + i) (by simp; omega)
      have hadd : (addr + BitVec.ofNat 64 1) + BitVec.ofNat 64 i = addr + BitVec.ofNat 64 (1 + i) := by
        apply BitVec.eq_of_toNat_eq
        simp [BitVec.toNat_add]
        omega
      rw [hadd]
      simpa [Nat.add_comm 1 i] using hci
    have happ : ptsTo addr .discarded (b :: rest) =
        (ptsTo addr .discarded [b] ∗ ptsTo (addr + BitVec.ofNat 64 1) .discarded rest) :=
      ptsTo_append (addr := addr) (dq := .discarded) (bs1 := [b]) (bs2 := rest)
        (by simp at hlen ⊢; omega)
    have hlen_cons : (b :: rest).length = 1 + rest.length := by simp [Nat.add_comm]
    rw [hlen_cons, hsplit, happ]
    exact sepConj_mono hhead htail

/-- Convert a carved `memPool` slice verified by `phdrMapsFileSlice ... 5 2 = true` (`PF_R | PF_X`,
    not `PF_W`) into `(codeAt vaddr slice ∗ ptsTo vaddr .discarded slice)`. -/
theorem memPool_of_phdrMapsFileSlice_rx {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat} {vaddr : BitVec 64} {len : Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take len)
    (hcheck : ObjLink.phdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len 5 2 = true) :
    memPool s0.mem (addrRangeDom vaddr len) =
      (codeAt vaddr slice ∗ ptsTo vaddr .discarded slice) := by
  obtain ⟨hbrk_le, hlen_eq, _, hcells⟩ :=
    ObjLink.phdrMapsFileSlice_rx_sound hparse hload hhdr hslice hcheck
  have hbrk_bound : img.brkStart.toNat ≤ 2 ^ 64 := Nat.le_of_lt img.brkStart.isLt
  rw [← hlen_eq]
  exact memPool_range_rx s0.mem vaddr slice (by omega) fun i hi => hcells i (hlen_eq ▸ hi)

/-- Convert a carved `memPool` slice verified by `phdrMapsFileSlice ... 6 1 = true` (`PF_R | PF_W`,
    not `PF_X`) into exclusive `ptsTo vaddr .full slice`. -/
theorem memPool_of_phdrMapsFileSlice_rw {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat} {vaddr : BitVec 64} {len : Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take len)
    (hcheck : ObjLink.phdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len 6 1 = true) :
    memPool s0.mem (addrRangeDom vaddr len) = ptsTo vaddr .full slice := by
  obtain ⟨hbrk_le, hlen_eq, _, hcells⟩ :=
    ObjLink.phdrMapsFileSlice_rw_sound hparse hload hhdr hslice hcheck
  have hbrk_bound : img.brkStart.toNat ≤ 2 ^ 64 := Nat.le_of_lt img.brkStart.isLt
  rw [← hlen_eq]
  exact memPool_range_rw s0.mem vaddr slice (by omega) fun i hi => hcells i (hlen_eq ▸ hi)

/-- Convert a carved `memPool` slice verified by `checkPhdrSliceCodeAtom` into persistent
    `(codeAt base slice ∗ ptsTo base .discarded slice)`. -/
theorem memPool_of_checkPhdrSliceCodeAtom {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {atom : ObjLink.CodeAtom} {pl : ObjLink.LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take atom.bytes.length)
    (hcheck : ObjLink.checkPhdrSliceCodeAtom hdrBytes fileOff atom pl slice = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.bytes.length) =
      (codeAt (pl.atomAddr atom.id) slice ∗ ptsTo (pl.atomAddr atom.id) .discarded slice) := by
  have hsnd := ObjLink.checkPhdrSliceCodeAtom_sound hparse hload hhdr hslice hcheck
  rcases hsnd with ⟨_, _, _, hlen_eq, hreal, _, _, hcells⟩
  have hb := ObjLink.codeAtomRealizesSlice_bounds hreal
  have hlen_le : slice.length ≤ 2 ^ 64 := by omega
  rw [← hlen_eq]
  exact memPool_range_rx s0.mem (pl.atomAddr atom.id) slice hlen_le fun i hi =>
    hcells i (hlen_eq ▸ hi)

/-- Convert a carved `memPool` slice verified by `phdrMapsFileSlice ... 4 2 = true` (`PF_R`, not
    `PF_W`, covering both `R--` and `R-X` `PT_LOAD` segments such as mapped ELF `AT_PHDR` tables
    and `.rodata`/`.data.rel.ro` slices) into persistent `ptsTo vaddr .discarded slice`. -/
theorem memPool_of_phdrMapsFileSlice_ro {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat} {vaddr : BitVec 64} {len : Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take len)
    (hcheck : ObjLink.phdrMapsFileSlice hdrBytes ePhnum fileOff vaddr len 4 2 = true) :
    memPool s0.mem (addrRangeDom vaddr len) ⊢ ptsTo vaddr .discarded slice := by
  obtain ⟨hbrk_le, hlen_eq, _, hcells⟩ :=
    ObjLink.phdrMapsFileSlice_ro_sound hparse hload hhdr hslice hcheck
  have hbrk_bound : img.brkStart.toNat ≤ 2 ^ 64 := Nat.le_of_lt img.brkStart.isLt
  rw [← hlen_eq]
  exact memPool_range_ro_or_rx s0.mem slice vaddr (by omega) fun i hi => by
    have hc := hcells i (hlen_eq ▸ hi)
    exact ⟨hc.1, hc.2.2⟩

/-- Convert a carved `memPool` slice verified by `checkPhdrSliceRODataAtom` into persistent
    `ptsTo base .discarded slice`. -/
theorem memPool_of_checkPhdrSliceRODataAtom {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes slice : List (BitVec 8)} {ePhnum fileOff : Nat}
    {atom : ObjLink.ObjDataAtom} {pl : ObjLink.LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hslice : slice = (elfBytes.drop fileOff).take atom.size)
    (hcheck : ObjLink.checkPhdrSliceRODataAtom hdrBytes fileOff atom pl slice = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) ⊢
      ptsTo (pl.atomAddr atom.id) .discarded slice := by
  obtain ⟨_, hbrk_le, _, hlen_eq, _, _, hcells⟩ :=
    ObjLink.checkPhdrSliceRODataAtom_sound hparse hload hhdr hslice hcheck
  have hbrk_bound : img.brkStart.toNat ≤ 2 ^ 64 := Nat.le_of_lt img.brkStart.isLt
  rw [← hlen_eq]
  exact memPool_range_ro_or_rx s0.mem slice (pl.atomAddr atom.id) (by omega) fun i hi => by
    have hc := hcells i (hlen_eq ▸ hi)
    exact ⟨hc.1, hc.2.2⟩

/-- Convert a carved `memPool` `.bss` atom verified by `checkPhdrBssDataAtom` into zero-initialized
    writable `ptsTo base .full (List.replicate atom.size 0#8)`. -/
theorem memPool_of_checkPhdrBssDataAtom {elfBytes : List (BitVec 8)} {img : ElfImage}
    {inputs : ProcessInputs} {s0 : State}
    {hdrBytes : List (BitVec 8)} {ePhnum : Nat}
    {atom : ObjLink.ObjDataAtom} {pl : ObjLink.LinkPlacement}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hload : img.loadState inputs = .ok s0)
    (hhdr : hdrBytes = elfBytes.take (64 + 56 * ePhnum))
    (hcheck : ObjLink.checkPhdrBssDataAtom hdrBytes atom pl = true) :
    memPool s0.mem (addrRangeDom (pl.atomAddr atom.id) atom.size) =
      ptsTo (pl.atomAddr atom.id) .full (List.replicate atom.size 0#8) := by
  obtain ⟨hbrk_le, _, _, hcells⟩ :=
    ObjLink.checkPhdrBssDataAtom_sound hparse hload hhdr hcheck
  have hbrk_bound : img.brkStart.toNat ≤ 2 ^ 64 := Nat.le_of_lt img.brkStart.isLt
  have hrep_len : (List.replicate atom.size (0#8)).length = atom.size := List.length_replicate
  conv => lhs; rw [← hrep_len]
  apply memPool_range_rw s0.mem (pl.atomAddr atom.id) (List.replicate atom.size 0#8) (by omega)
  intro i hi
  have hc := hcells i (hrep_len ▸ hi)
  simpa [List.getElem_replicate] using hc

/-! ## 5. `execve(2)` Stack Bounds, `scanAuxvPairs`, & Persistent `ExecveStackLayout` -/

private theorem bv_toNat_ofNat_lt {w x : Nat} (hx : x < 2 ^ w) :
    (BitVec.ofNat w x).toNat = x := by
  rw [BitVec.toNat_ofNat, Nat.mod_eq_of_lt hx]

/-- Exact natural-number address ordering and `BitVec.toNat` identities across the initial stack
    mapping `[stackBase, sp, infoBase, stackTop)` under `inputs.Valid`. -/
theorem execve_nat_bounds {inputs : ProcessInputs} (hv : inputs.Valid) :
    STACK_BASE_MIN ≤ execveStackBaseNat inputs ∧
    execveStackBaseNat inputs + inputs.init.stackSize = inputs.init.stackTop.toNat ∧
    inputs.init.stackTop.toNat ≤ TASK_SIZE ∧
    execveStackBaseNat inputs + 0x5ff000 ≤ execveInitialSpNat inputs ∧
    execveInitialSpNat inputs + 8 * execveTableWordCount inputs = execveInfoBaseNat inputs ∧
    execveInfoBaseNat inputs + execveInfoLen inputs = inputs.init.stackTop.toNat ∧
    (execveInitialSp inputs).toNat = execveInitialSpNat inputs ∧
    (execveStackBase inputs).toNat = execveStackBaseNat inputs ∧
    (execveRandomAddr inputs).toNat = execveInfoBaseNat inputs := by
  have hbud := execve_frame_budget hv
  rcases hv with ⟨_, ⟨_, hstk⟩, _⟩
  have hbase_fl := hstk.base_floor
  have hsz_le := hstk.size_aligned.2
  have htop_le := hstk.top_aligned.2
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  unfold execveInitialSp execveStackBase execveRandomAddr
  unfold execveStackBaseNat execveInitialSpNat execveInfoBaseNat at *
  refine ⟨hbase_fl, by omega, htop_le, by omega, by omega, by omega, ?_, ?_, ?_⟩
  · exact bv_toNat_ofNat_lt (by rw [htask] at htop_le; omega)
  · exact bv_toNat_ofNat_lt (by rw [htask] at htop_le; omega)
  · exact bv_toNat_ofNat_lt (by rw [htask] at htop_le; omega)

/-- The initial user stack pointer `execveInitialSp inputs` is 16-byte aligned under `inputs.Valid`. -/
theorem execveInitialSp_aligned16 {inputs : ProcessInputs} (hv : inputs.Valid) :
    (execveInitialSp inputs).toNat % 16 = 0 := by
  have hb := execve_nat_bounds hv
  have htop_al : inputs.init.stackTop.toNat % Obj.pageSize = 0 := hv.2.1.2.top_aligned.1
  have hpage : Obj.pageSize = 4096 := rfl
  rw [hpage] at htop_al
  have hal16 : execveInfoLen inputs % 16 = 0 := by
    unfold execveInfoLen
    have := (alignUp16_bounds (execveUpperRawLen inputs)).2.2
    omega
  have hev := execveTableWordCount_even inputs
  omega

/-- The `AT_RANDOM` 16-byte buffer address `execveRandomAddr inputs` is 16-byte aligned under `inputs.Valid`. -/
theorem execveRandomAddr_aligned16 {inputs : ProcessInputs} (hv : inputs.Valid) :
    (execveRandomAddr inputs).toNat % 16 = 0 := by
  have hb := execve_nat_bounds hv
  have htop_al : inputs.init.stackTop.toNat % Obj.pageSize = 0 := hv.2.1.2.top_aligned.1
  have hpage : Obj.pageSize = 4096 := rfl
  rw [hpage] at htop_al
  have hal16 : execveInfoLen inputs % 16 = 0 := by
    unfold execveInfoLen
    have := (alignUp16_bounds (execveUpperRawLen inputs)).2.2
    omega
  omega

/-- `_start` stack-alignment mask identity: `sp &&& ~15 = sp` when `sp.toNat % 16 = 0`. -/
theorem sp_and_neg16_eq_self {sp : BitVec 64} (h : sp.toNat % 16 = 0) :
    sp &&& 0xfffffffffffffff0#64 = sp := by
  let q : BitVec 60 := BitVec.ofNat 60 (sp.toNat / 16)
  have hsp : sp = q ++ 0#4 := by
    apply BitVec.eq_of_toNat_eq
    have hlt : sp.toNat < 2 ^ 64 := sp.isLt
    have hq : q.toNat = sp.toNat / 16 := bv_toNat_ofNat_lt (by omega)
    rw [BitVec.toNat_append, hq]
    change sp.toNat = ((sp.toNat / 16) <<< 4) ||| 0
    rw [Nat.or_zero, Nat.shiftLeft_eq]
    omega
  rw [hsp]
  change (q ++ 0#4) &&& (BitVec.allOnes 60 ++ 0#4) = q ++ 0#4
  ext i hi
  rw [BitVec.getElem_and, BitVec.getElem_append, BitVec.getElem_append]
  split
  · exact Bool.and_self _
  · rw [BitVec.getElem_allOnes, Bool.and_true]

/-- Under `inputs.Valid`, at least `0x5ff000` bytes (`> 5.99 MiB`) of uninitialized RW stack
    headroom lie below `execveInitialSp inputs`. -/
theorem execveStackCap_ge_0x5ff000 {inputs : ProcessInputs} (hv : inputs.Valid) :
    0x5ff000 ≤ execveStackCap inputs := by
  have hb := execve_nat_bounds hv
  unfold execveStackCap
  omega

/-- Generous `64 KiB` stack-headroom lower bound under `inputs.Valid`. -/
theorem execveStackCap_ge_0x10000 {inputs : ProcessInputs} (hv : inputs.Valid) :
    0x10000 ≤ execveStackCap inputs := by
  have := execveStackCap_ge_0x5ff000 hv
  omega

/-- Under `inputs.Valid`, `argc ≥ 1` and `argc + envc ≤ 786432` (`< 2 ^ 20 < 2 ^ 31`). -/
theorem argv_envp_count_bounds {inputs : ProcessInputs} (hv : inputs.Valid) :
    1 ≤ inputs.argv.length ∧
    inputs.argv.length + inputs.envp.length ≤ 786432 ∧
    inputs.argv.length < 2 ^ 31 ∧
    inputs.argv.length + 1 < 2 ^ 31 ∧
    inputs.envp.length < 2 ^ 31 := by
  rcases hv with ⟨hargs, _, _⟩
  have hpos : 1 ≤ inputs.argv.length := List.length_pos_iff.mpr hargs.argc_pos
  have htot := hargs.total
  have harg_ge : 8 * (inputs.argv.length + inputs.envp.length) ≤ argBytes inputs := by
    unfold argBytes; omega
  have hlim_le : argLimit inputs.init.stackSize ≤ 6291456 := by
    unfold argLimit ARG_MAX STK_LIM; omega
  refine ⟨hpos, by omega, by omega, by omega, by omega⟩

/-- Sign-extended 32-bit left-shift by 3 (`ADD Xd, Xn, Wm, SXTW #3` in `__libc_start_main`) equals
    `BitVec.ofNat 64 (8 * n)` whenever `n < 2 ^ 31`. -/
theorem sxtw_w_lsl3_eq {n : Nat} (hn : n < 2 ^ 31) :
    ((BitVec.ofNat 64 n).truncate 32).signExtend 64 <<< 3 = BitVec.ofNat 64 (8 * n) := by
  let w : BitVec 32 := (BitVec.ofNat 64 n).truncate 32
  have hw_nat : w.toNat = n := by
    dsimp only [w]
    rw [BitVec.toNat_setWidth, BitVec.toNat_ofNat]
    omega
  have hmsb : w.msb = false := BitVec.msb_eq_false_iff_two_mul_lt.mpr (by omega)
  change w.signExtend 64 <<< 3 = BitVec.ofNat 64 (8 * n)
  rw [BitVec.signExtend_eq_setWidth_of_msb_false hmsb]
  apply BitVec.eq_of_toNat_eq
  rw [BitVec.toNat_shiftLeft, BitVec.toNat_setWidth, hw_nat, Nat.shiftLeft_eq, BitVec.toNat_ofNat]
  omega

theorem execveEnvpPtr_eq_argvPtr_add (sp : BitVec 64) (inputs : ProcessInputs) :
    execveEnvpPtr sp inputs =
      execveArgvPtr sp + BitVec.ofNat 64 (8 * (inputs.argv.length + 1)) := by
  unfold execveEnvpPtr execveArgvPtr
  rw [BitVec.add_assoc]
  congr 1
  change BitVec.ofNat 64 (8 * (inputs.argv.length + 2)) =
    BitVec.ofNat 64 8 + BitVec.ofNat 64 (8 * (inputs.argv.length + 1))
  rw [← BitVec.ofNat_add]
  exact congrArg (BitVec.ofNat 64) (by omega)

theorem execveAuxvPtr_eq_envpPtr_add (sp : BitVec 64) (inputs : ProcessInputs) :
    execveAuxvPtr sp inputs =
      execveEnvpPtr sp inputs + BitVec.ofNat 64 (8 * (inputs.envp.length + 1)) := by
  unfold execveAuxvPtr execveEnvpPtr
  rw [BitVec.add_assoc, ← BitVec.ofNat_add]
  exact congrArg (sp + BitVec.ofNat 64 ·) (by omega)

private theorem execve_info_addrs_toNat {inputs : ProcessInputs} (hv : inputs.Valid) :
    let raw := execveUpperRawLen inputs
    let pad := alignUp16 raw - raw
    raw = 16 + (inputs.execfn.length + 1) + cstrTotalBytes inputs.argv + cstrTotalBytes inputs.envp ∧
    execveInfoLen inputs = 16 + pad + raw ∧
    (execvePlatformAddr inputs).toNat = execveInfoBaseNat inputs + (16 + pad) ∧
    (execveArgvStrBase inputs).toNat = execveInfoBaseNat inputs + (16 + pad + 8) ∧
    (execveEnvpStrBase inputs).toNat =
      execveInfoBaseNat inputs + (16 + pad + 8 + cstrTotalBytes inputs.argv) ∧
    (execveExecfnAddr inputs).toNat =
      execveInfoBaseNat inputs +
        (16 + pad + 8 + cstrTotalBytes inputs.argv + cstrTotalBytes inputs.envp) := by
  have hb := execve_nat_bounds hv
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  have hraw : execveUpperRawLen inputs =
      16 + (inputs.execfn.length + 1) + cstrTotalBytes inputs.argv + cstrTotalBytes inputs.envp := by
    unfold execveUpperRawLen platformCStringBytes
    rw [foldl_cstr_len_flat, foldl_cstr_len_flat]
    simp only [List.length_append, List.length_replicate, List.length_cons, List.length_nil]
    omega
  have hal := (alignUp16_bounds (execveUpperRawLen inputs)).1
  have hinfo : execveInfoLen inputs =
      16 + (alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs) +
        execveUpperRawLen inputs := by
    unfold execveInfoLen; omega
  have hplat : (execvePlatformAddr inputs).toNat =
      execveInfoBaseNat inputs +
        (16 + (alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs)) := by
    unfold execvePlatformAddr
    rw [BitVec.toNat_add, hb.2.2.2.2.2.2.2.2, bv_toNat_ofNat_lt (by omega),
      Nat.mod_eq_of_lt (by omega)]
  have hargv_b : (execveArgvStrBase inputs).toNat =
      execveInfoBaseNat inputs +
        (16 + (alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs) + 8) := by
    unfold execveArgvStrBase
    rw [BitVec.toNat_add, hplat]
    change (execveInfoBaseNat inputs + _ + 8) % 2 ^ 64 = _
    omega
  have henvp_b : (execveEnvpStrBase inputs).toNat =
      execveInfoBaseNat inputs +
        (16 + (alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs) + 8 +
          cstrTotalBytes inputs.argv) := by
    unfold execveEnvpStrBase
    rw [packCStringList_eq, BitVec.toNat_add, hargv_b, bv_toNat_ofNat_lt (by omega),
      Nat.mod_eq_of_lt (by omega)]
    dsimp only; omega
  have hexec_b : (execveExecfnAddr inputs).toNat =
      execveInfoBaseNat inputs +
        (16 + (alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs) + 8 +
          cstrTotalBytes inputs.argv + cstrTotalBytes inputs.envp) := by
    unfold execveExecfnAddr
    rw [packCStringList_eq, BitVec.toNat_add, henvp_b, bv_toNat_ofNat_lt (by omega),
      Nat.mod_eq_of_lt (by omega)]
    dsimp only; omega
  exact ⟨hraw, hinfo, hplat, hargv_b, henvp_b, hexec_b⟩

theorem execveRandomAddr_ne_zero {inputs : ProcessInputs} (hv : inputs.Valid) :
    execveRandomAddr inputs ≠ 0#64 := by
  have hb := execve_nat_bounds hv
  have hsbm : STACK_BASE_MIN = 2 ^ 38 := rfl
  intro h; have := congrArg BitVec.toNat h; simp only [BitVec.toNat_ofNat] at this; omega

theorem execvePlatformAddr_ne_zero {inputs : ProcessInputs} (hv : inputs.Valid) :
    execvePlatformAddr inputs ≠ 0#64 := by
  have hb := execve_nat_bounds hv
  have hi := execve_info_addrs_toNat hv
  have hsbm : STACK_BASE_MIN = 2 ^ 38 := rfl
  intro h; have := congrArg BitVec.toNat h; simp only [BitVec.toNat_ofNat] at this; omega

theorem execveExecfnAddr_ne_zero {inputs : ProcessInputs} (hv : inputs.Valid) :
    execveExecfnAddr inputs ≠ 0#64 := by
  have hb := execve_nat_bounds hv
  have hi := execve_info_addrs_toNat hv
  have hsbm : STACK_BASE_MIN = 2 ^ 38 := rfl
  intro h; have := congrArg BitVec.toNat h; simp only [BitVec.toNat_ofNat] at this; omega

theorem execveArgvAddr_ne_zero {inputs : ProcessInputs} (hv : inputs.Valid)
    {i : Nat} (hi : i < inputs.argv.length) :
    (execveArgvAddrs inputs)[i]'(by simp [hi]) ≠ 0#64 := by
  have hb := execve_nat_bounds hv
  have hinfo := execve_info_addrs_toNat hv
  have hsbm : STACK_BASE_MIN = 2 ^ 38 := rfl
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  obtain ⟨pre, post, _, haddr, hlen⟩ :=
    cstrFlatBytes_split_getElem (execveArgvStrBase inputs) 0 inputs.argv hi
  have hget : (execveArgvAddrs inputs)[i]'(by simp [hi]) =
      execveArgvStrBase inputs + BitVec.ofNat 64 pre.length := by
    unfold execveArgvAddrs
    simp only [packCStringList_eq, Nat.zero_add] at haddr ⊢
    exact haddr
  rw [hget]
  intro hz
  have hnat := congrArg BitVec.toNat hz
  rw [BitVec.toNat_add, hinfo.2.2.2.1, bv_toNat_ofNat_lt (by omega),
    Nat.mod_eq_of_lt (by omega)] at hnat
  simp only [BitVec.toNat_ofNat] at hnat
  omega

theorem execveEnvpAddr_ne_zero {inputs : ProcessInputs} (hv : inputs.Valid)
    {j : Nat} (hj : j < inputs.envp.length) :
    (execveEnvpAddrs inputs)[j]'(by simp [hj]) ≠ 0#64 := by
  have hb := execve_nat_bounds hv
  have hinfo := execve_info_addrs_toNat hv
  have hsbm : STACK_BASE_MIN = 2 ^ 38 := rfl
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  obtain ⟨pre, post, _, haddr, hlen⟩ :=
    cstrFlatBytes_split_getElem (execveEnvpStrBase inputs) 0 inputs.envp hj
  have hget : (execveEnvpAddrs inputs)[j]'(by simp [hj]) =
      execveEnvpStrBase inputs + BitVec.ofNat 64 pre.length := by
    unfold execveEnvpAddrs
    simp only [packCStringList_eq, Nat.zero_add] at haddr ⊢
    exact haddr
  rw [hget]
  intro hz
  have hnat := congrArg BitVec.toNat hz
  rw [BitVec.toNat_add, hinfo.2.2.2.2.1, bv_toNat_ofNat_lt (by omega),
    Nat.mod_eq_of_lt (by omega)] at hnat
  simp only [BitVec.toNat_ofNat] at hnat
  omega

theorem argv_no_nul {inputs : ProcessInputs} (hv : inputs.Valid)
    {i : Nat} (hi : i < inputs.argv.length) :
    0#8 ∉ inputs.argv[i] :=
  hv.1.no_nul.1 inputs.argv[i] (List.getElem_mem hi)

theorem envp_no_nul {inputs : ProcessInputs} (hv : inputs.Valid)
    {j : Nat} (hj : j < inputs.envp.length) :
    0#8 ∉ inputs.envp[j] :=
  hv.1.no_nul.2.1 inputs.envp[j] (List.getElem_mem hj)

theorem execfn_no_nul {inputs : ProcessInputs} (hv : inputs.Valid) :
    0#8 ∉ inputs.execfn :=
  hv.1.no_nul.2.2

private theorem scanAuxv_foldl_not_mem (pairs : List (BitVec 64 × BitVec 64))
    (tag init : BitVec 64) (h : ∀ p ∈ pairs, p.1 ≠ tag) :
    pairs.foldl (fun acc p => if p.1 == tag then p.2 else acc) init = init := by
  induction pairs generalizing init with
  | nil => rfl
  | cons p ps ih =>
    have hne : (p.1 == tag) = false := beq_eq_false_iff_ne.mpr (h p (List.mem_cons_self ..))
    rw [List.foldl_cons, hne]
    exact ih init fun q hq => h q (List.mem_cons_of_mem p hq)

private theorem scanAuxv_foldl_mem_pairwise (pairs : List (BitVec 64 × BitVec 64))
    (tag val init : BitVec 64)
    (hpw : (pairs.map Prod.fst).Pairwise (· ≠ ·))
    (hmem : (tag, val) ∈ pairs) :
    pairs.foldl (fun acc p => if p.1 == tag then p.2 else acc) init = val := by
  induction pairs generalizing init with
  | nil => cases hmem
  | cons p ps ih =>
    rw [List.map_cons, List.pairwise_cons] at hpw
    rcases hpw with ⟨hhead, htail⟩
    rw [List.foldl_cons]
    rcases List.mem_cons.mp hmem with rfl | hmem_ps
    · simp only [beq_self_eq_true, ↓reduceIte]
      exact scanAuxv_foldl_not_mem ps tag val fun q hq heq =>
        hhead q.1 (List.mem_map_of_mem hq) heq.symm
    · exact ih _ htail hmem_ps

theorem scanAuxvPairs_of_not_mem {pairs : List (BitVec 64 × BitVec 64)} {tag : BitVec 64}
    (h : ∀ p ∈ pairs, p.1 ≠ tag) :
    scanAuxvPairs pairs tag = 0#64 :=
  scanAuxv_foldl_not_mem pairs tag 0#64 h

theorem scanAuxvPairs_of_mem_pairwise {pairs : List (BitVec 64 × BitVec 64)} {tag val : BitVec 64}
    (hpw : (pairs.map Prod.fst).Pairwise (· ≠ ·))
    (hmem : (tag, val) ∈ pairs) :
    scanAuxvPairs pairs tag = val :=
  scanAuxv_foldl_mem_pairwise pairs tag val 0#64 hpw hmem

private theorem fixedTags_pairwise : AuxvTag.fixedTags.Pairwise (· ≠ ·) := by decide

private theorem fixedTags_ne_zero : ∀ t ∈ AuxvTag.fixedTags, t ≠ 0#64 := by
  have h : AuxvTag.fixedTags.all (· != 0#64) = true := by decide
  intro t ht
  exact bne_iff_ne.mp (List.all_eq_true.mp h t ht)

private theorem fixedTags_ne_vdso : ∀ t ∈ AuxvTag.fixedTags, t ≠ 33#64 := by
  have h : AuxvTag.fixedTags.all (· != 33#64) = true := by decide
  intro t ht
  exact bne_iff_ne.mp (List.all_eq_true.mp h t ht)

theorem execveAuxvEntries_pairwise_tags {inputs : ProcessInputs}
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64)
    (hauxv : AuxvValid inputs.init.auxv) :
    ((execveAuxvEntries inputs phdrAddr phent phnum entryAddr).map Prod.fst).Pairwise (· ≠ ·) := by
  have hmap : (execveFixedAuxvEntries inputs phdrAddr phent phnum entryAddr).map Prod.fst =
      AuxvTag.fixedTags := rfl
  rw [execveAuxvEntries, List.map_append, hmap, List.pairwise_append]
  refine ⟨fixedTags_pairwise, hauxv.extra_fresh.1, ?_⟩
  intro x hx y hy hxy
  obtain ⟨e, he, rfl⟩ := List.mem_map.mp hy
  exact (hauxv.extra_fresh.2 e he).1 (hxy ▸ hx)

theorem execveAuxvEntries_tag_ne_zero {inputs : ProcessInputs}
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64)
    (hauxv : AuxvValid inputs.init.auxv) :
    ∀ p ∈ execveAuxvEntries inputs phdrAddr phent phnum entryAddr, p.1 ≠ 0#64 := by
  have hmap : (execveFixedAuxvEntries inputs phdrAddr phent phnum entryAddr).map Prod.fst =
      AuxvTag.fixedTags := rfl
  intro p hp
  rcases List.mem_append.mp hp with hfix | hext
  · have hmem : p.1 ∈ AuxvTag.fixedTags := hmap ▸ List.mem_map_of_mem hfix
    exact fixedTags_ne_zero p.1 hmem
  · exact (hauxv.extra_fresh.2 p hext).2

theorem execveAuxvEntries_no_vdso {inputs : ProcessInputs}
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64)
    (hauxv : AuxvValid inputs.init.auxv) :
    ∀ p ∈ execveAuxvEntries inputs phdrAddr phent phnum entryAddr, p.1 ≠ 33#64 := by
  have hmap : (execveFixedAuxvEntries inputs phdrAddr phent phnum entryAddr).map Prod.fst =
      AuxvTag.fixedTags := rfl
  intro p hp
  rcases List.mem_append.mp hp with hfix | hext
  · have hmem : p.1 ∈ AuxvTag.fixedTags := hmap ▸ List.mem_map_of_mem hfix
    exact fixedTags_ne_vdso p.1 hmem
  · exact hauxv.no_vdso p hext

/-- Exact auxiliary-vector tag lookups in `execveAuxvEntries` under `AuxvValid inputs.init.auxv`
    (covering musl's `__init_libc` and `static_init_tls` `aux[]` array slots). -/
theorem scanAuxvPairs_execveAuxvEntries {inputs : ProcessInputs}
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64)
    (hauxv : AuxvValid inputs.init.auxv) :
    let pairs := execveAuxvEntries inputs phdrAddr phent phnum entryAddr
    scanAuxvPairs pairs AuxvTag.null     = 0#64 ∧
    scanAuxvPairs pairs AuxvTag.phdr     = phdrAddr ∧
    scanAuxvPairs pairs AuxvTag.phent    = BitVec.ofNat 64 phent ∧
    scanAuxvPairs pairs AuxvTag.phnum    = BitVec.ofNat 64 phnum ∧
    scanAuxvPairs pairs AuxvTag.pagesz   = 4096#64 ∧
    scanAuxvPairs pairs AuxvTag.base     = 0#64 ∧
    scanAuxvPairs pairs AuxvTag.flags    = 0#64 ∧
    scanAuxvPairs pairs AuxvTag.entry    = entryAddr ∧
    scanAuxvPairs pairs AuxvTag.uid      = inputs.init.auxv.uid ∧
    scanAuxvPairs pairs AuxvTag.euid     = inputs.init.auxv.euid ∧
    scanAuxvPairs pairs AuxvTag.gid      = inputs.init.auxv.gid ∧
    scanAuxvPairs pairs AuxvTag.egid     = inputs.init.auxv.egid ∧
    scanAuxvPairs pairs AuxvTag.platform = execvePlatformAddr inputs ∧
    scanAuxvPairs pairs AuxvTag.hwcap    = inputs.init.auxv.hwcap ∧
    scanAuxvPairs pairs AuxvTag.clktck   = 100#64 ∧
    scanAuxvPairs pairs AuxvTag.secure   = 0#64 ∧
    scanAuxvPairs pairs AuxvTag.random   = execveRandomAddr inputs ∧
    scanAuxvPairs pairs AuxvTag.hwcap2   = inputs.init.auxv.hwcap2 ∧
    scanAuxvPairs pairs AuxvTag.execfn   = execveExecfnAddr inputs ∧
    scanAuxvPairs pairs 33#64            = 0#64 ∧
    inputs.init.auxv.uid = inputs.init.auxv.euid ∧
    inputs.init.auxv.gid = inputs.init.auxv.egid ∧
    inputs.init.auxv.hwcap &&& 0x3#64 = 0x3#64 := by
  have hpw := execveAuxvEntries_pairwise_tags phdrAddr phent phnum entryAddr hauxv
  have hnz := execveAuxvEntries_tag_ne_zero phdrAddr phent phnum entryAddr hauxv
  have hvd := execveAuxvEntries_no_vdso phdrAddr phent phnum entryAddr hauxv
  have hsec := hauxv.nonsecure
  dsimp only
  refine ⟨scanAuxvPairs_of_not_mem hnz,
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries, Obj.pageSize]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    hsec ▸ scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_mem_pairwise hpw (by simp [execveAuxvEntries, execveFixedAuxvEntries]),
    scanAuxvPairs_of_not_mem hvd,
    hauxv.no_setugid.1, hauxv.no_setugid.2, hauxv.hwcap_fp_asimd⟩

private theorem ptsTo_mid (base : BitVec 64) (dq : Dfrac)
    {bs pre mid post : List (BitVec 8)}
    (hbs : bs = pre ++ mid ++ post)
    (hlen : bs.length ≤ 2 ^ 64) :
    ptsTo base dq bs ⊢ ptsTo (base + BitVec.ofNat 64 pre.length) dq mid := by
  subst hbs
  simp only [List.length_append] at hlen
  rw [List.append_assoc, ptsTo_append (by simp only [List.length_append]; omega),
    ptsTo_append (by omega)]
  exact Entails.trans (sepConj_elim_right _ _) (sepConj_elim_left _ _)

private theorem ptsTo_flatMap_word {base : BitVec 64} {dq : Dfrac}
    {ws : List (BitVec 64)} {idx : Nat} (hidx : idx < ws.length)
    (hlen : 8 * ws.length ≤ 2 ^ 64) :
    ptsTo base dq (ws.flatMap (Obj.bytesLE 8)) ⊢
      ptsToU64 (base + BitVec.ofNat 64 (8 * idx)) dq ws[idx] := by
  have hsplit : ws.flatMap (Obj.bytesLE 8) =
      (ws.take idx).flatMap (Obj.bytesLE 8) ++ leBytes64 ws[idx] ++
        (ws.drop (idx + 1)).flatMap (Obj.bytesLE 8) := by
    conv => lhs; rw [← List.take_append_drop idx ws]
    rw [List.drop_eq_getElem_cons hidx, List.flatMap_append, List.flatMap_cons,
      Carbon.Pure.leBytes64_eq_bytesLE, List.append_assoc]
  have hpre_len : ((ws.take idx).flatMap (Obj.bytesLE 8)).length = 8 * idx := by
    rw [length_flatMap_bytesLE8, List.length_take_of_le (Nat.le_of_lt hidx)]
  have htot_len : (ws.flatMap (Obj.bytesLE 8)).length ≤ 2 ^ 64 := by
    rw [length_flatMap_bytesLE8]; exact hlen
  have hmid := ptsTo_mid base dq hsplit htot_len
  rwa [hpre_len] at hmid

private theorem flatMap_pair_getElem (ps : List (BitVec 64 × BitVec 64)) {m : Nat}
    (hm : m < ps.length) :
    (ps.flatMap fun (t, v) => [t, v])[2 * m]'(by rw [length_flatMap_pair_words]; omega) =
      ps[m].1 ∧
    (ps.flatMap fun (t, v) => [t, v])[2 * m + 1]'(by rw [length_flatMap_pair_words]; omega) =
      ps[m].2 := by
  induction ps generalizing m with
  | nil => cases hm
  | cons p rest ih =>
    cases m with
    | zero => simp
    | succ m' =>
      have hm' : m' < rest.length := Nat.lt_of_succ_lt_succ hm
      obtain ⟨h1, h2⟩ := ih hm'
      simp only [List.flatMap_cons, List.getElem_cons_succ]
      have hlen2 : ([p.1, p.2] : List (BitVec 64)).length = 2 := rfl
      refine ⟨?_, ?_⟩
      · rw [List.getElem_append_right (by omega)]
        simpa [hlen2, show 2 * (m' + 1) - 2 = 2 * m' by omega] using h1
      · rw [List.getElem_append_right (by omega)]
        simpa [hlen2, show 2 * (m' + 1) + 1 - 2 = 2 * m' + 1 by omega] using h2

private theorem execveTableWords_unpadded_prefix (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) :
    let hdr := [BitVec.ofNat 64 inputs.argv.length] ++ execveArgvAddrs inputs ++ [0#64] ++
      execveEnvpAddrs inputs ++ [0#64]
    let auxPairs := execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++ [(AuxvTag.null, 0#64)]
    let unpadded := hdr ++ auxPairs.flatMap (fun (t, v) => [t, v])
    ∃ padWs, execveTableWords inputs phdrAddr phent phnum entryAddr = unpadded ++ padWs := by
  dsimp only
  unfold execveTableWords
  dsimp only
  split
  · exact ⟨[], by simp⟩
  · exact ⟨[0#64], rfl⟩

/-- Binary-independent persistent separation-logic layout of the initial Linux AArch64 `execve(2)`
    user stack frame `[sp, stackTop)` populated by `ElfImage.loadState`. -/
def ExecveStackLayout (sp : BitVec 64) (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) : SepProp :=
  ⌜inputs.Valid ∧ sp = execveInitialSp inputs⌝ ∗
    ptsTo sp .discarded (execveFrameBytes inputs phdrAddr phent phnum entryAddr)

instance sepPersistent_execveStackLayout (sp : BitVec 64) (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) :
    SepPersistent (ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr) :=
  sepPersistent_sepConj _ _

/-- `SepNoStop` instance for `ExecveStackLayout`. -/
instance sepNoStop_execveStackLayout (sp : BitVec 64) (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) :
    SepNoStop (ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr) := by
  unfold ExecveStackLayout
  infer_instance

namespace ExecveStackLayout

/-- Extract `inputs.Valid`, `sp = execveInitialSp inputs`, and `sp.toNat % 16 = 0`. -/
theorem valid_and_sp {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ⌜inputs.Valid ∧ sp = execveInitialSp inputs ∧ sp.toNat % 16 = 0⌝ := by
  unfold ExecveStackLayout
  refine pure_sepConj_elim_left fun ⟨hv, hsp⟩ => ?_
  have hal : sp.toNat % 16 = 0 := hsp ▸ execveInitialSp_aligned16 hv
  exact Entails.trans (affine_elim _) (pure_intro ⟨hv, hsp, hal⟩)

/-- Extract the `[sp, infoBase)` descriptor-table `.discarded` byte slice. -/
theorem table_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsTo sp .discarded
        ((execveTableWords inputs phdrAddr phent phnum entryAddr).flatMap (Obj.bytesLE 8)) := by
  unfold ExecveStackLayout execveFrameBytes
  refine pure_sepConj_elim_left fun ⟨hv, _⟩ => ?_
  have hbud := execve_frame_budget hv
  have hstk_le : inputs.init.stackSize ≤ TASK_SIZE :=
    Nat.le_trans hv.2.1.2.size_aligned.2 hv.2.1.2.top_aligned.2
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  have hlen :
      ((execveTableWords inputs phdrAddr phent phnum entryAddr).flatMap (Obj.bytesLE 8)).length +
        (execveInfoBytes inputs).length ≤ 2 ^ 64 := by
    rw [length_flatMap_bytesLE8, length_execveTableWords, length_execveInfoBytes hv.2.1.1.random16]
    omega
  rw [ptsTo_append hlen]
  exact sepConj_elim_left _ _

/-- Extract the `[infoBase, stackTop)` upper info-block `.discarded` byte slice at `execveRandomAddr inputs`. -/
theorem info_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsTo (execveRandomAddr inputs) .discarded (execveInfoBytes inputs) := by
  unfold ExecveStackLayout execveFrameBytes
  refine pure_sepConj_elim_left fun ⟨hv, hsp⟩ => ?_
  subst hsp
  have hb := execve_nat_bounds hv
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  have htbl_len :
      ((execveTableWords inputs phdrAddr phent phnum entryAddr).flatMap (Obj.bytesLE 8)).length =
        8 * execveTableWordCount inputs := by
    rw [length_flatMap_bytesLE8, length_execveTableWords]
  have hlen :
      ((execveTableWords inputs phdrAddr phent phnum entryAddr).flatMap (Obj.bytesLE 8)).length +
        (execveInfoBytes inputs).length ≤ 2 ^ 64 := by
    rw [htbl_len, length_execveInfoBytes hv.2.1.1.random16]
    omega
  have haddr :
      execveInitialSp inputs + BitVec.ofNat 64 (8 * execveTableWordCount inputs) =
        execveRandomAddr inputs := by
    apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_add, hb.2.2.2.2.2.2.1, hb.2.2.2.2.2.2.2.2,
      bv_toNat_ofNat_lt (by omega), Nat.mod_eq_of_lt (by omega)]
    exact hb.2.2.2.2.1
  rw [ptsTo_append hlen, htbl_len, haddr]
  exact sepConj_elim_right _ _

private abbrev unpaddedWords (inputs : ProcessInputs)
    (phdrAddr : BitVec 64) (phent phnum : Nat) (entryAddr : BitVec 64) : List (BitVec 64) :=
  BitVec.ofNat 64 inputs.argv.length ::
    (execveArgvAddrs inputs ++
      (0#64 :: (execveEnvpAddrs inputs ++
        (0#64 :: (execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++
          [(AuxvTag.null, 0#64)]).flatMap (fun (t, v) => [t, v])))))

private theorem unpadded_word_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64}
    {idx : Nat} (hidx : idx < (unpaddedWords inputs phdrAddr phent phnum entryAddr).length) :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (sp + BitVec.ofNat 64 (8 * idx)) .discarded
        ((unpaddedWords inputs phdrAddr phent phnum entryAddr)[idx]'hidx) := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  refine Entails.trans table_ptsTo ?_
  have hbud := execve_frame_budget hv
  have hstk_le : inputs.init.stackSize ≤ TASK_SIZE :=
    Nat.le_trans hv.2.1.2.size_aligned.2 hv.2.1.2.top_aligned.2
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  obtain ⟨padWs, hws_raw⟩ := execveTableWords_unpadded_prefix inputs phdrAddr phent phnum entryAddr
  have hws : execveTableWords inputs phdrAddr phent phnum entryAddr =
      unpaddedWords inputs phdrAddr phent phnum entryAddr ++ padWs := by
    simpa [unpaddedWords, List.append_assoc] using hws_raw
  have hidx_ws : idx < (execveTableWords inputs phdrAddr phent phnum entryAddr).length := by
    rw [hws, List.length_append]; omega
  have h8len : 8 * (execveTableWords inputs phdrAddr phent phnum entryAddr).length ≤ 2 ^ 64 := by
    rw [length_execveTableWords]; omega
  have hget : (execveTableWords inputs phdrAddr phent phnum entryAddr)[idx]'hidx_ws =
      (unpaddedWords inputs phdrAddr phent phnum entryAddr)[idx]'hidx := by
    simp only [hws]
    exact List.getElem_append_left hidx
  rw [← hget]
  exact ptsTo_flatMap_word hidx_ws h8len

/-- `[sp]` holds the 64-bit `argc = BitVec.ofNat 64 inputs.argv.length` word. -/
theorem argc_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 sp .discarded (BitVec.ofNat 64 inputs.argv.length) := by
  have h := unpadded_word_ptsTo (sp := sp) (inputs := inputs)
    (phdrAddr := phdrAddr) (phent := phent) (phnum := phnum) (entryAddr := entryAddr)
    (idx := 0) (by simp [unpaddedWords])
  simpa [unpaddedWords] using h

/-- `[sp]` holds the low 32-bit `argc = BitVec.ofNat 32 inputs.argv.length` word (for `LDR W0, [SP]`). -/
theorem argc_ptsToU32 {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU32 sp .discarded (BitVec.ofNat 32 inputs.argv.length) := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  have hlt := (argv_envp_count_bounds hv).2.2.1
  have hextr : (BitVec.ofNat 64 inputs.argv.length).extractLsb' 0 32 =
      BitVec.ofNat 32 inputs.argv.length := by
    change BitVec.ofNat 32 ((BitVec.ofNat 64 inputs.argv.length).toNat >>> 0) =
      BitVec.ofNat 32 inputs.argv.length
    rw [Nat.shiftRight_zero, bv_toNat_ofNat_lt (by omega)]
  refine Entails.trans argc_ptsTo ?_
  rw [ptsToU64_split32, hextr]
  exact sepConj_elim_left _ _

/-- `argv[i]` pointer slot at `execveArgvPtr sp + 8 * i`. -/
theorem argv_ptr_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64}
    {i : Nat} (hi : i < inputs.argv.length) :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (execveArgvPtr sp + BitVec.ofNat 64 (8 * i)) .discarded
        ((execveArgvAddrs inputs)[i]'(by simp [hi])) := by
  have hidx : i + 1 < (unpaddedWords inputs phdrAddr phent phnum entryAddr).length := by
    simp [unpaddedWords]; omega
  have h := unpadded_word_ptsTo (sp := sp) hidx
  have haddr : sp + BitVec.ofNat 64 (8 * (i + 1)) =
      execveArgvPtr sp + BitVec.ofNat 64 (8 * i) := by
    unfold execveArgvPtr
    rw [BitVec.add_assoc]
    congr 1
    change _ = BitVec.ofNat 64 8 + _
    rw [← BitVec.ofNat_add]
    exact congrArg (BitVec.ofNat 64) (by omega)
  have hval : (unpaddedWords inputs phdrAddr phent phnum entryAddr)[i + 1]'hidx =
      (execveArgvAddrs inputs)[i]'(by simp [hi]) := by
    dsimp only [unpaddedWords]
    rw [List.getElem_cons_succ, List.getElem_append_left (by simp [hi])]
  rwa [haddr, hval] at h

private theorem cstrAddrsFrom_zero (base : BitVec 64) (strs : List (List (BitVec 8)))
    (h0 : 0 < strs.length) :
    (cstrAddrsFrom base 0 strs)[0]'(by simp [h0]) = base := by
  cases strs with
  | nil => simp at h0
  | cons _ _ => simp [cstrAddrsFrom]

private theorem execveArgvAddrs_zero {inputs : ProcessInputs} (h0 : 0 < inputs.argv.length) :
    (execveArgvAddrs inputs)[0]'(by simp [h0]) = execveArgvStrBase inputs := by
  have heq : execveArgvAddrs inputs = cstrAddrsFrom (execveArgvStrBase inputs) 0 inputs.argv := by
    unfold execveArgvAddrs
    rw [packCStringList_eq]
  simp only [heq]
  exact cstrAddrsFrom_zero (execveArgvStrBase inputs) inputs.argv h0

private theorem head?_eq_some_getElem_zero {α : Type} (xs : List α) (h0 : 0 < xs.length) :
    xs.head? = some (xs[0]'h0) := by
  cases xs with
  | nil => simp at h0
  | cons _ _ => rfl

/-- `argv[0]` pointer slot at `sp + 8` equals `execveArgvStrBase inputs`. -/
theorem argv0_ptr_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (execveArgvPtr sp) .discarded (execveArgvStrBase inputs) := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  have h0 : 0 < inputs.argv.length := (argv_envp_count_bounds hv).1
  have h := argv_ptr_ptsTo (sp := sp) (phdrAddr := phdrAddr) (phent := phent)
    (phnum := phnum) (entryAddr := entryAddr) h0
  have hbase := execveArgvAddrs_zero h0
  simpa [hbase] using h

/-- `0#64` `NULL` terminator immediately following `argv[0..argc-1]`. -/
theorem argv_null_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (execveArgvPtr sp + BitVec.ofNat 64 (8 * inputs.argv.length)) .discarded 0#64 := by
  let idx := inputs.argv.length + 1
  have hidx : idx < (unpaddedWords inputs phdrAddr phent phnum entryAddr).length := by
    simp [idx, unpaddedWords]
  have h := unpadded_word_ptsTo (sp := sp) hidx
  have haddr : sp + BitVec.ofNat 64 (8 * idx) =
      execveArgvPtr sp + BitVec.ofNat 64 (8 * inputs.argv.length) := by
    unfold execveArgvPtr
    rw [BitVec.add_assoc]
    congr 1
    change _ = BitVec.ofNat 64 8 + _
    rw [← BitVec.ofNat_add]
    exact congrArg (BitVec.ofNat 64) (by omega)
  have hval : (unpaddedWords inputs phdrAddr phent phnum entryAddr)[idx]'hidx = 0#64 := by
    dsimp only [idx, unpaddedWords]
    rw [List.getElem_cons_succ, List.getElem_append_right (by simp)]
    simp
  rwa [haddr, hval] at h

/-- `envp[j]` pointer slot at `execveEnvpPtr sp inputs + 8 * j`. -/
theorem envp_ptr_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64}
    {j : Nat} (hj : j < inputs.envp.length) :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (execveEnvpPtr sp inputs + BitVec.ofNat 64 (8 * j)) .discarded
        ((execveEnvpAddrs inputs)[j]'(by simp [hj])) := by
  let idx := (inputs.argv.length + 1 + j) + 1
  have hidx : idx < (unpaddedWords inputs phdrAddr phent phnum entryAddr).length := by
    simp [idx, unpaddedWords]; omega
  have h := unpadded_word_ptsTo (sp := sp) hidx
  have haddr : sp + BitVec.ofNat 64 (8 * idx) =
      execveEnvpPtr sp inputs + BitVec.ofNat 64 (8 * j) := by
    unfold execveEnvpPtr
    rw [BitVec.add_assoc, ← BitVec.ofNat_add]
    exact congrArg (sp + BitVec.ofNat 64 ·) (by omega)
  have hval : (unpaddedWords inputs phdrAddr phent phnum entryAddr)[idx]'hidx =
      (execveEnvpAddrs inputs)[j]'(by simp [hj]) := by
    dsimp only [idx, unpaddedWords]
    rw [List.getElem_cons_succ, List.getElem_append_right (by simp; omega)]
    have hsub : inputs.argv.length + 1 + j - (execveArgvAddrs inputs).length = j + 1 := by
      simp; omega
    simp only [hsub, List.getElem_cons_succ]
    exact List.getElem_append_left (by simp [hj])
  rwa [haddr, hval] at h

/-- `0#64` `NULL` terminator immediately following `envp[0..envc-1]`. -/
theorem envp_null_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (execveEnvpPtr sp inputs + BitVec.ofNat 64 (8 * inputs.envp.length))
        .discarded 0#64 := by
  let idx := (inputs.argv.length + 1 + inputs.envp.length) + 1
  have hidx : idx < (unpaddedWords inputs phdrAddr phent phnum entryAddr).length := by
    simp [idx, unpaddedWords]; omega
  have h := unpadded_word_ptsTo (sp := sp) hidx
  have haddr : sp + BitVec.ofNat 64 (8 * idx) =
      execveEnvpPtr sp inputs + BitVec.ofNat 64 (8 * inputs.envp.length) := by
    unfold execveEnvpPtr
    rw [BitVec.add_assoc, ← BitVec.ofNat_add]
    exact congrArg (sp + BitVec.ofNat 64 ·) (by omega)
  have hval : (unpaddedWords inputs phdrAddr phent phnum entryAddr)[idx]'hidx = 0#64 := by
    dsimp only [idx, unpaddedWords]
    rw [List.getElem_cons_succ, List.getElem_append_right (by simp; omega)]
    have hsub : inputs.argv.length + 1 + inputs.envp.length -
        (execveArgvAddrs inputs).length = inputs.envp.length + 1 := by
      simp; omega
    simp only [hsub, List.getElem_cons_succ,
      List.getElem_append_right (show (execveEnvpAddrs inputs).length ≤ inputs.envp.length by simp)]
    simp
  rwa [haddr, hval] at h

private theorem auxv_pair_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64}
    {m : Nat}
    (hm : m < (execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++
      [(AuxvTag.null, 0#64)]).length) :
    let auxPairs := execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++
      [(AuxvTag.null, 0#64)]
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (execveAuxvPtr sp inputs + BitVec.ofNat 64 (16 * m)) .discarded auxPairs[m].1 ∗
      ptsToU64 (execveAuxvPtr sp inputs + BitVec.ofNat 64 (16 * m + 8)) .discarded auxPairs[m].2 := by
  intro auxPairs
  have hm' : m < auxPairs.length := hm
  have hword : ∀ (w : Nat) (hw : w < (auxPairs.flatMap fun (t, v) => [t, v]).length),
      ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
        ptsToU64 (execveAuxvPtr sp inputs + BitVec.ofNat 64 (8 * w)) .discarded
          ((auxPairs.flatMap fun (t, v) => [t, v])[w]'hw) := by
    intro w hw
    have hw_len : w < 2 * auxPairs.length := by
      rwa [length_flatMap_pair_words] at hw
    let idx := (inputs.argv.length + 2 + inputs.envp.length + w) + 1
    have hidx : idx < (unpaddedWords inputs phdrAddr phent phnum entryAddr).length := by
      dsimp only [idx, unpaddedWords]
      simp only [List.length_cons, List.length_append, List.length_nil,
        length_execveArgvAddrs, length_execveEnvpAddrs, length_flatMap_pair_words]
      dsimp only [auxPairs] at hw_len
      simp only [List.length_append, List.length_cons, List.length_nil] at hw_len
      omega
    have h := unpadded_word_ptsTo (sp := sp) hidx
    have haddr : sp + BitVec.ofNat 64 (8 * idx) =
        execveAuxvPtr sp inputs + BitVec.ofNat 64 (8 * w) := by
      unfold execveAuxvPtr
      rw [BitVec.add_assoc, ← BitVec.ofNat_add]
      exact congrArg (sp + BitVec.ofNat 64 ·) (by omega)
    have hval : (unpaddedWords inputs phdrAddr phent phnum entryAddr)[idx]'hidx =
        (auxPairs.flatMap fun (t, v) => [t, v])[w]'hw := by
      dsimp only [idx, unpaddedWords]
      rw [List.getElem_cons_succ, List.getElem_append_right (by simp; omega)]
      have hs1 : inputs.argv.length + 2 + inputs.envp.length + w -
          (execveArgvAddrs inputs).length = (inputs.envp.length + 1 + w) + 1 := by
        simp; omega
      simp only [hs1, List.getElem_cons_succ]
      rw [List.getElem_append_right (by simp; omega)]
      have hs2 : inputs.envp.length + 1 + w - (execveEnvpAddrs inputs).length = w + 1 := by
        simp; omega
      simp only [hs2, List.getElem_cons_succ]
      rfl
    rwa [haddr, hval] at h
  obtain ⟨hfst, hsnd⟩ := flatMap_pair_getElem auxPairs hm'
  have hw0 : 2 * m < (auxPairs.flatMap fun (t, v) => [t, v]).length := by
    rw [length_flatMap_pair_words]; omega
  have hw1 : 2 * m + 1 < (auxPairs.flatMap fun (t, v) => [t, v]).length := by
    rw [length_flatMap_pair_words]; omega
  have h0 := hword (2 * m) hw0
  have h1 := hword (2 * m + 1) hw1
  rw [hfst, show 8 * (2 * m) = 16 * m by omega] at h0
  rw [hsnd, show 8 * (2 * m + 1) = 16 * m + 8 by omega] at h1
  exact Entails.trans (sepAnd_intro h0 h1) (Entails.of_eq (pers_and_eq_sepConj _ _))

/-- `k`-th non-null auxiliary-vector `(tag, val)` entry at `execveAuxvPtr sp inputs + 16 * k`. -/
theorem auxv_entry_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64}
    {k : Nat} (hk : k < (execveAuxvEntries inputs phdrAddr phent phnum entryAddr).length) :
    let e := (execveAuxvEntries inputs phdrAddr phent phnum entryAddr)[k]'hk
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (execveAuxvPtr sp inputs + BitVec.ofNat 64 (16 * k)) .discarded e.1 ∗
      ptsToU64 (execveAuxvPtr sp inputs + BitVec.ofNat 64 (16 * k + 8)) .discarded e.2 := by
  have hm : k < (execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++
      [(AuxvTag.null, 0#64)]).length := by
    rw [List.length_append]; omega
  have h := auxv_pair_ptsTo (sp := sp) hm
  dsimp only at h ⊢
  rwa [List.getElem_append_left hk] at h

/-- Terminal `(AT_NULL, 0) = (0#64, 0#64)` auxiliary-vector pair immediately following
    `execveAuxvEntries`. -/
theorem auxv_null_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    let n := (execveAuxvEntries inputs phdrAddr phent phnum entryAddr).length
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsToU64 (execveAuxvPtr sp inputs + BitVec.ofNat 64 (16 * n)) .discarded 0#64 ∗
      ptsToU64 (execveAuxvPtr sp inputs + BitVec.ofNat 64 (16 * n + 8)) .discarded 0#64 := by
  intro n
  have hm : n < (execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++
      [(AuxvTag.null, 0#64)]).length := by
    dsimp only [n]; rw [List.length_append]; simp
  have h := auxv_pair_ptsTo (sp := sp) hm
  dsimp only at h
  have hget : (execveAuxvEntries inputs phdrAddr phent phnum entryAddr ++
      [(AuxvTag.null, 0#64)])[n]'hm = (0#64, 0#64) := by
    rw [List.getElem_append_right (Nat.le_refl n)]
    simp [n, AuxvTag.null]
  rwa [hget] at h

private theorem execveInfoBytes_eq (inputs : ProcessInputs) :
    let raw := execveUpperRawLen inputs
    let pad := alignUp16 raw - raw
    execveInfoBytes inputs =
      inputs.init.auxv.randomBytes ++ List.replicate pad 0#8 ++
        platformCStringBytes ++ cstrFlatBytes inputs.argv ++ cstrFlatBytes inputs.envp ++
        (inputs.execfn ++ [0#8]) ++ List.replicate 8 0#8 := by
  dsimp only
  unfold execveInfoBytes
  rw [packCStringList_eq, packCStringList_eq]

private theorem execveInfoBytes_len_le {inputs : ProcessInputs} (hv : inputs.Valid) :
    (execveInfoBytes inputs).length ≤ 2 ^ 64 := by
  have hb := execve_nat_bounds hv
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  rw [length_execveInfoBytes hv.2.1.1.random16]
  omega

/-- `AT_RANDOM` points to the 16 `.discarded` random seed bytes `inputs.init.auxv.randomBytes`. -/
theorem random_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsTo (execveRandomAddr inputs) .discarded inputs.init.auxv.randomBytes := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  refine Entails.trans info_ptsTo ?_
  have hsplit : execveInfoBytes inputs =
      [] ++ inputs.init.auxv.randomBytes ++
        (List.replicate (alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs) 0#8 ++
          platformCStringBytes ++ cstrFlatBytes inputs.argv ++ cstrFlatBytes inputs.envp ++
          (inputs.execfn ++ [0#8]) ++ List.replicate 8 0#8) := by
    simp [execveInfoBytes_eq, List.append_assoc]
  simpa using ptsTo_mid (execveRandomAddr inputs) .discarded hsplit (execveInfoBytes_len_le hv)

/-- `AT_PLATFORM` points to the `.discarded` `"aarch64\0"` byte string `platformCStringBytes`. -/
theorem platform_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsTo (execvePlatformAddr inputs) .discarded platformCStringBytes := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  refine Entails.trans info_ptsTo ?_
  let pad := alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs
  have hsplit : execveInfoBytes inputs =
      (inputs.init.auxv.randomBytes ++ List.replicate pad 0#8) ++ platformCStringBytes ++
        (cstrFlatBytes inputs.argv ++ cstrFlatBytes inputs.envp ++
          (inputs.execfn ++ [0#8]) ++ List.replicate 8 0#8) := by
    simp [execveInfoBytes_eq, pad, List.append_assoc]
  have hpre : (inputs.init.auxv.randomBytes ++ List.replicate pad 0#8).length = 16 + pad := by
    simp [hv.2.1.1.random16]
  have hmid := ptsTo_mid (execveRandomAddr inputs) .discarded hsplit (execveInfoBytes_len_le hv)
  rwa [hpre] at hmid

/-- Each `argv[i]` pointer points to the NUL-terminated `.discarded` byte string `inputs.argv[i] ++ [0#8]`. -/
theorem argv_cstr_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64}
    {i : Nat} (hi : i < inputs.argv.length) :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsTo ((execveArgvAddrs inputs)[i]'(by simp [hi])) .discarded (inputs.argv[i] ++ [0#8]) := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  refine Entails.trans info_ptsTo ?_
  let pad := alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs
  have hsplit1 : execveInfoBytes inputs =
      (inputs.init.auxv.randomBytes ++ List.replicate pad 0#8 ++ platformCStringBytes) ++
        cstrFlatBytes inputs.argv ++
        (cstrFlatBytes inputs.envp ++ (inputs.execfn ++ [0#8]) ++ List.replicate 8 0#8) := by
    simp [execveInfoBytes_eq, pad, List.append_assoc]
  have hpre1 : (inputs.init.auxv.randomBytes ++ List.replicate pad 0#8 ++
      platformCStringBytes).length = (16 + pad) + 8 := by
    simp [hv.2.1.1.random16, platformCStringBytes]; omega
  have haddr1 : execveRandomAddr inputs + BitVec.ofNat 64 ((16 + pad) + 8) =
      execveArgvStrBase inputs := by
    unfold execveArgvStrBase execvePlatformAddr
    rw [BitVec.add_assoc]; congr 1
    change _ = _ + BitVec.ofNat 64 8
    rw [← BitVec.ofNat_add]
  have hblk := ptsTo_mid (execveRandomAddr inputs) .discarded hsplit1 (execveInfoBytes_len_le hv)
  rw [hpre1, haddr1] at hblk
  obtain ⟨pre, post, hflat, haddr2, hlen⟩ :=
    cstrFlatBytes_split_getElem (execveArgvStrBase inputs) 0 inputs.argv hi
  have hget : (execveArgvAddrs inputs)[i]'(by simp [hi]) =
      execveArgvStrBase inputs + BitVec.ofNat 64 pre.length := by
    unfold execveArgvAddrs
    simp only [packCStringList_eq, Nat.zero_add] at haddr2 ⊢
    exact haddr2
  have htot_le : (cstrFlatBytes inputs.argv).length ≤ 2 ^ 64 := by
    have h1 := execveInfoBytes_len_le hv
    rw [hsplit1, List.length_append, List.length_append] at h1
    omega
  rw [hget]
  exact Entails.trans hblk (ptsTo_mid (execveArgvStrBase inputs) .discarded hflat htot_le)

/-- `argv[0]` points to a non-null NUL-terminated `.discarded` byte string `s0 ++ [0#8]` at
    `execveArgvStrBase inputs`. -/
theorem argv0_cstr_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ∃ₛ s0, ⌜inputs.argv.head? = some s0 ∧ 0#8 ∉ s0 ∧ execveArgvStrBase inputs ≠ 0#64⌝ ∗
        ptsTo (execveArgvStrBase inputs) .discarded (s0 ++ [0#8]) := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  have h0 : 0 < inputs.argv.length := (argv_envp_count_bounds hv).1
  let s0 := inputs.argv[0]'h0
  have hc := argv_cstr_ptsTo (sp := sp) (phdrAddr := phdrAddr) (phent := phent)
    (phnum := phnum) (entryAddr := entryAddr) h0
  have hnn : 0#8 ∉ s0 := argv_no_nul hv h0
  have hnz := execveArgvAddr_ne_zero hv h0
  have hbase := execveArgvAddrs_zero h0
  rw [hbase] at hc hnz
  have hpure : inputs.argv.head? = some s0 ∧ 0#8 ∉ s0 ∧ execveArgvStrBase inputs ≠ 0#64 :=
    ⟨head?_eq_some_getElem_zero inputs.argv h0, hnn, hnz⟩
  refine Entails.trans hc ?_
  refine Entails.trans (pure_sepConj_intro_left hpure Entails.rfl) ?_
  exact sepExists_intro
    (fun s => ⌜inputs.argv.head? = some s ∧ 0#8 ∉ s ∧ execveArgvStrBase inputs ≠ 0#64⌝ ∗
      ptsTo (execveArgvStrBase inputs) .discarded (s ++ [0#8]))
    s0

/-- Each `envp[j]` pointer points to the NUL-terminated `.discarded` byte string `inputs.envp[j] ++ [0#8]`. -/
theorem envp_cstr_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64}
    {j : Nat} (hj : j < inputs.envp.length) :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsTo ((execveEnvpAddrs inputs)[j]'(by simp [hj])) .discarded (inputs.envp[j] ++ [0#8]) := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  refine Entails.trans info_ptsTo ?_
  let pad := alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs
  have hsplit1 : execveInfoBytes inputs =
      (inputs.init.auxv.randomBytes ++ List.replicate pad 0#8 ++
        platformCStringBytes ++ cstrFlatBytes inputs.argv) ++
        cstrFlatBytes inputs.envp ++
        ((inputs.execfn ++ [0#8]) ++ List.replicate 8 0#8) := by
    simp [execveInfoBytes_eq, pad, List.append_assoc]
  have hpre1 : (inputs.init.auxv.randomBytes ++ List.replicate pad 0#8 ++
      platformCStringBytes ++ cstrFlatBytes inputs.argv).length =
      ((16 + pad) + 8) + cstrTotalBytes inputs.argv := by
    simp [hv.2.1.1.random16, platformCStringBytes, length_cstrFlatBytes]; omega
  have haddr1 : execveRandomAddr inputs +
      BitVec.ofNat 64 (((16 + pad) + 8) + cstrTotalBytes inputs.argv) =
      execveEnvpStrBase inputs := by
    unfold execveEnvpStrBase execveArgvStrBase execvePlatformAddr
    rw [packCStringList_eq]
    dsimp only
    rw [BitVec.add_assoc, BitVec.add_assoc]; congr 1
    change _ = _ + (BitVec.ofNat 64 8 + _)
    rw [← BitVec.ofNat_add, ← BitVec.ofNat_add]
    exact congrArg (BitVec.ofNat 64) (by omega)
  have hblk := ptsTo_mid (execveRandomAddr inputs) .discarded hsplit1 (execveInfoBytes_len_le hv)
  rw [hpre1, haddr1] at hblk
  obtain ⟨pre, post, hflat, haddr2, _⟩ :=
    cstrFlatBytes_split_getElem (execveEnvpStrBase inputs) 0 inputs.envp hj
  have hget : (execveEnvpAddrs inputs)[j]'(by simp [hj]) =
      execveEnvpStrBase inputs + BitVec.ofNat 64 pre.length := by
    unfold execveEnvpAddrs
    simp only [packCStringList_eq, Nat.zero_add] at haddr2 ⊢
    exact haddr2
  have htot_le : (cstrFlatBytes inputs.envp).length ≤ 2 ^ 64 := by
    have h1 := execveInfoBytes_len_le hv
    rw [hsplit1, List.length_append, List.length_append] at h1
    omega
  rw [hget]
  exact Entails.trans hblk (ptsTo_mid (execveEnvpStrBase inputs) .discarded hflat htot_le)

/-- `AT_EXECFN` points to the NUL-terminated `.discarded` byte string `inputs.execfn ++ [0#8]`. -/
theorem execfn_ptsTo {sp : BitVec 64} {inputs : ProcessInputs}
    {phdrAddr : BitVec 64} {phent phnum : Nat} {entryAddr : BitVec 64} :
    ExecveStackLayout sp inputs phdrAddr phent phnum entryAddr ⊢
      ptsTo (execveExecfnAddr inputs) .discarded (inputs.execfn ++ [0#8]) := by
  refine Entails.trans (assert_pure_left valid_and_sp) ?_
  refine pure_sepConj_elim_left fun ⟨hv, _, _⟩ => ?_
  refine Entails.trans info_ptsTo ?_
  let pad := alignUp16 (execveUpperRawLen inputs) - execveUpperRawLen inputs
  have hsplit : execveInfoBytes inputs =
      (inputs.init.auxv.randomBytes ++ List.replicate pad 0#8 ++
        platformCStringBytes ++ cstrFlatBytes inputs.argv ++ cstrFlatBytes inputs.envp) ++
        (inputs.execfn ++ [0#8]) ++ List.replicate 8 0#8 := by
    simp [execveInfoBytes_eq, pad, List.append_assoc]
  have hpre : (inputs.init.auxv.randomBytes ++ List.replicate pad 0#8 ++
      platformCStringBytes ++ cstrFlatBytes inputs.argv ++ cstrFlatBytes inputs.envp).length =
      (((16 + pad) + 8) + cstrTotalBytes inputs.argv) + cstrTotalBytes inputs.envp := by
    simp [hv.2.1.1.random16, platformCStringBytes, length_cstrFlatBytes]; omega
  have haddr : execveRandomAddr inputs +
      BitVec.ofNat 64 ((((16 + pad) + 8) + cstrTotalBytes inputs.argv) +
        cstrTotalBytes inputs.envp) =
      execveExecfnAddr inputs := by
    unfold execveExecfnAddr execveEnvpStrBase execveArgvStrBase execvePlatformAddr
    rw [packCStringList_eq, packCStringList_eq]
    dsimp only
    rw [BitVec.add_assoc, BitVec.add_assoc, BitVec.add_assoc]; congr 1
    change _ = _ + (BitVec.ofNat 64 8 + (_ + _))
    rw [← BitVec.ofNat_add, ← BitVec.ofNat_add, ← BitVec.ofNat_add]
    exact congrArg (BitVec.ofNat 64) (by omega)
  have hmid := ptsTo_mid (execveRandomAddr inputs) .discarded hsplit (execveInfoBytes_len_le hv)
  rwa [hpre, haddr] at hmid

end ExecveStackLayout

/-! ## 6. Initial State Extraction (`loadState_stack_extract` & `loadState_world_init`) -/

private theorem bv_sub_toNat_of_le {a b : BitVec 64} (hle : b.toNat ≤ a.toNat) :
    (a - b).toNat = a.toNat - b.toNat := by
  have ha := a.isLt; have hb := b.isLt
  rw [BitVec.toNat_sub]
  have heq : 2 ^ 64 - b.toNat + a.toNat = (a.toNat - b.toNat) + 1 * 2 ^ 64 := by omega
  rw [heq, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt (by omega)]

private theorem bv_sub_toNat_of_lt {a b : BitVec 64} (hlt : a.toNat < b.toNat) :
    (a - b).toNat = 2 ^ 64 + a.toNat - b.toNat := by
  have ha := a.isLt; have hb := b.isLt
  rw [BitVec.toNat_sub]
  have heq : 2 ^ 64 - b.toNat + a.toNat = 2 ^ 64 + a.toNat - b.toNat := by omega
  rw [heq, Nat.mod_eq_of_lt (by omega)]

private theorem findSome_append_of_none {α β : Type} (xs ys : List α) (f : α → Option β)
    (hnone : ∀ x ∈ xs, f x = none) :
    (xs ++ ys).findSome? f = ys.findSome? f := by
  induction xs with
  | nil => rfl
  | cons x xs ih =>
    simp [hnone x (List.mem_cons_self ..), ih fun y hy => hnone y (List.mem_cons_of_mem x hy)]

private theorem loadState_unpack {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    let stackRegion : Snapshot.Region :=
      { start := execveInitialSp inputs
        perm  := Perm.rw
        bytes := execveFrameBytes inputs img.phdrVaddr img.phent img.phnum img.entry }
    img.WellFormed = true ∧
    s0.status = .Running ∧
    s0.pc = img.entry ∧
    s0.sp = execveInitialSp inputs ∧
    MachineRegs.ofState s0 = initMachineRegs s0.sp ∧
    s0.pstate = PState.zero ∧
    s0.tpidrEl0 = 0#64 ∧
    s0.brkStart = img.brkStart ∧
    s0.brk = img.brkStart ∧
    s0.physMemAvail = inputs.init.physMemAvail ∧
    s0.fs = initFsState inputs ∧
    s0.sigAltStack = {} ∧
    s0.trace = [] ∧
    s0.mem = (⟨Snapshot.loadCellAt (img.segments ++ [stackRegion])⟩ : Memory).mapZero
      (execveStackBase inputs) inputs.init.stackSize := by
  have hb := execve_nat_bounds hvalid
  have hbld_ok := buildInitialStack_eq_ok (img := img) hvalid (by omega)
  unfold ElfImage.loadState at hload
  dsimp only at hload
  obtain ⟨hnwf, hload⟩ := except_ite_err_ok hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨⟨sp, stackRegion⟩, hbld, hok⟩ := except_bind_ok hload
  rw [hbld_ok] at hbld
  injection hbld with hpair
  injection hpair with hsp hreg
  subst hsp hreg
  injection hok with hs0
  subst hs0
  simp only [Bool.not_eq_true', Bool.not_eq_false] at hnwf
  exact ⟨hnwf, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl, rfl⟩

/-- Complete initial register, status, heap, physical-memory, file-system, and stack-headroom
    projections from `img.loadState inputs = .ok s0` under `inputs.Valid` and
    `img.brkStart.toNat ≤ STACK_BASE_MIN`. -/
theorem loadState_state_props {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    img.WellFormed = true ∧
    s0.status = .Running ∧
    s0.pc = img.entry ∧
    s0.sp = execveInitialSp inputs ∧
    s0.sp.toNat % 16 = 0 ∧
    0x10000 ≤ s0.sp.toNat - execveStackBaseNat inputs ∧
    0x5ff000 ≤ s0.sp.toNat - execveStackBaseNat inputs ∧
    MachineRegs.ofState s0 = initMachineRegs s0.sp ∧
    s0.pstate = PState.zero ∧
    s0.tpidrEl0 = 0#64 ∧
    s0.brkStart = img.brkStart ∧
    s0.brk = img.brkStart ∧
    s0.physMemAvail = inputs.init.physMemAvail ∧
    s0.fs = initFsState inputs ∧
    s0.trace = [] := by
  obtain ⟨hwf, hst, hpc, hsp, hregs, hpst, htp, hbrks, hbrke, hpm, hfs, _, htr, _⟩ :=
    loadState_unpack hvalid hbrk hload
  have hal : s0.sp.toNat % 16 = 0 := hsp ▸ execveInitialSp_aligned16 hvalid
  have hc5 : 0x5ff000 ≤ s0.sp.toNat - execveStackBaseNat inputs := by
    rw [hsp]; exact execveStackCap_ge_0x5ff000 hvalid
  exact ⟨hwf, hst, hpc, hsp, hal, by omega, hc5, hregs, hpst, htp, hbrks, hbrke, hpm, hfs, htr⟩

private theorem loadCellAt_above_brk {img : ElfImage} (ys : List Snapshot.Region) {a : BitVec 64}
    (hwf : img.WellFormed = true)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (ha : STACK_BASE_MIN ≤ a.toNat) :
    Snapshot.loadCellAt (img.segments ++ ys) a = Snapshot.loadCellAt ys a := by
  have hwf_u := hwf
  unfold ElfImage.WellFormed at hwf_u
  simp only [Bool.and_eq_true, and_assoc] at hwf_u
  rcases hwf_u with ⟨_, _, _, _, _, hall_seg⟩
  unfold Snapshot.loadCellAt
  apply findSome_append_of_none
  intro r hr
  have hr_le : r.start.toNat + r.bytes.length ≤ img.brkStart.toNat :=
    of_decide_eq_true (List.all_eq_true.mp hall_seg r hr)
  have hsub : (a - r.start).toNat = a.toNat - r.start.toNat := bv_sub_toNat_of_le (by omega)
  have hnlt : ¬ ((a - r.start).toNat < r.bytes.length) := by omega
  simp only [hnlt, ↓reduceDIte]

/-- Extract uninitialized downward-growing `StackBelow` headroom and persistent `ExecveStackLayout`
    from the upper initial memory pool `memPool s0.mem (fun a => decide (STACK_BASE_MIN ≤ a.toNat))`. -/
theorem loadState_stack_extract {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    memPool s0.mem (fun a => decide (STACK_BASE_MIN ≤ a.toNat)) ⊢
      |==> (StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  obtain ⟨hwf, _, _, hsp, _, _, _, _, _, _, _, _, _, hmem⟩ := loadState_unpack hvalid hbrk hload
  have hb := execve_nat_bounds hvalid
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  let cap := execveStackCap inputs
  let frame := execveFrameBytes inputs img.phdrVaddr img.phent img.phnum img.entry
  let stackRegion : Snapshot.Region :=
    { start := execveInitialSp inputs, perm := Perm.rw, bytes := frame }
  let baseMem : Memory := ⟨Snapshot.loadCellAt (img.segments ++ [stackRegion])⟩
  have hmem' : s0.mem = baseMem.mapZero (execveStackBase inputs) inputs.init.stackSize := hmem
  have hframe_len : frame.length = 8 * execveTableWordCount inputs + execveInfoLen inputs :=
    length_execveFrameBytes _ _ _ _ hvalid.2.1.1.random16
  have hcap_def : cap = execveInitialSpNat inputs - execveStackBaseNat inputs := by
    unfold cap execveStackCap; rw [hb.2.2.2.2.2.2.1]
  have hcap_add : cap + frame.length = inputs.init.stackSize := by omega
  have hbase_add_cap : execveStackBase inputs + BitVec.ofNat 64 cap = execveInitialSp inputs := by
    apply BitVec.eq_of_toNat_eq
    rw [BitVec.toNat_add, hb.2.2.2.2.2.2.2.1, hb.2.2.2.2.2.2.1,
      bv_toNat_ofNat_lt (by omega), Nat.mod_eq_of_lt (by omega)]
    omega
  have hsp_sub_cap : execveInitialSp inputs - BitVec.ofNat 64 cap = execveStackBase inputs := by
    rw [← hbase_add_cap, BitVec.add_sub_cancel]
  have hlow_rw' :
      memPool s0.mem (addrRangeDom (execveStackBase inputs) (List.replicate cap (0#8)).length) =
        ptsTo (execveStackBase inputs) .full (List.replicate cap 0#8) := by
    apply memPool_range_rw s0.mem (execveStackBase inputs) (List.replicate cap 0#8)
      (by rw [List.length_replicate]; omega)
    intro i hi
    rw [List.length_replicate] at hi
    let a := execveStackBase inputs + BitVec.ofNat 64 i
    have ha_nat : a.toNat = execveStackBaseNat inputs + i := by
      dsimp only [a]
      rw [BitVec.toNat_add, hb.2.2.2.2.2.2.2.1, bv_toNat_ofNat_lt (by omega),
        Nat.mod_eq_of_lt (by omega)]
    have hbase_cell : baseMem.cells a = none := by
      show Snapshot.loadCellAt (img.segments ++ [stackRegion]) a = none
      rw [loadCellAt_above_brk [stackRegion] hwf hbrk (by omega)]
      unfold Snapshot.loadCellAt
      have hlt_sp : a.toNat < stackRegion.start.toNat := by
        show a.toNat < (execveInitialSp inputs).toNat; omega
      have hwrap : (a - stackRegion.start).toNat =
          2 ^ 64 + a.toNat - (execveInitialSp inputs).toNat := bv_sub_toNat_of_lt hlt_sp
      have hnlt : ¬ ((a - stackRegion.start).toNat < stackRegion.bytes.length) := by
        show ¬ ((a - stackRegion.start).toNat < frame.length); omega
      simp only [List.findSome?_cons, List.findSome?_nil, hnlt, ↓reduceDIte]
    have hbase_unmap : (baseMem.perm a).mapped = false := by
      simp [Mem.perm, hbase_cell, Option.mapped]
    have ha_off : decide ((a - execveStackBase inputs).toNat < inputs.init.stackSize) = true := by
      have hsub : a - execveStackBase inputs = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm, BitVec.add_sub_cancel]
      rw [hsub, bv_toNat_ofNat_lt (by omega)]
      exact decide_eq_true (by omega)
    have hs0_cell : s0.mem.cells a = some (some (Perm.rw, { lazyFree := false, anon := true }), 0#8) := by
      rw [hmem']
      dsimp only [Mem.mapZero]
      rw [ha_off, hbase_unmap]
      rfl
    show s0.mem.perm a = some Perm.rw ∧ s0.mem.isLazyFree a = false ∧
      s0.mem.read8 a = (List.replicate cap (0#8))[i]'(by rw [List.length_replicate]; exact hi)
    simp [Mem.perm, Mem.isLazyFree, Mem.read8, hs0_cell]
  have hlow_rw : memPool s0.mem (addrRangeDom (execveStackBase inputs) cap) =
      ptsTo (execveStackBase inputs) .full (List.replicate cap 0#8) := by
    simpa only [List.length_replicate] using hlow_rw'
  have hhigh_rw : memPool s0.mem (addrRangeDom (execveInitialSp inputs) frame.length) =
      ptsTo (execveInitialSp inputs) .full frame := by
    apply memPool_range_rw s0.mem (execveInitialSp inputs) frame (by omega)
    intro i hi
    let a := execveInitialSp inputs + BitVec.ofNat 64 i
    have ha_nat : a.toNat = execveInitialSpNat inputs + i := by
      dsimp only [a]
      rw [BitVec.toNat_add, hb.2.2.2.2.2.2.1, bv_toNat_ofNat_lt (by omega),
        Nat.mod_eq_of_lt (by omega)]
    have hbase_cell : baseMem.cells a = some (some (Perm.rw, { lazyFree := false, anon := true }), frame[i]'hi) := by
      show Snapshot.loadCellAt (img.segments ++ [stackRegion]) a = _
      rw [loadCellAt_above_brk [stackRegion] hwf hbrk (by omega)]
      unfold Snapshot.loadCellAt
      rw [List.findSome?_cons, List.findSome?_nil]
      dsimp only [stackRegion]
      have hsub : a - execveInitialSp inputs = BitVec.ofNat 64 i := by
        dsimp only [a]; rw [BitVec.add_comm, BitVec.add_sub_cancel]
      have hi_nat : (a - execveInitialSp inputs).toNat = i := by
        rw [hsub, bv_toNat_ofNat_lt (by omega)]
      simp only [hi_nat, hi, ↓reduceDIte, Nat.not_lt_zero, ↓reduceIte]
    have hbase_map : (baseMem.perm a).mapped = true := by
      simp [Mem.perm, hbase_cell, Option.mapped]
    have hs0_cell : s0.mem.cells a = some (some (Perm.rw, { lazyFree := false, anon := true }), frame[i]'hi) := by
      rw [hmem']
      dsimp only [Mem.mapZero]
      rw [hbase_map, Bool.not_true, Bool.and_false]
      exact hbase_cell
    show s0.mem.perm a = some Perm.rw ∧ s0.mem.isLazyFree a = false ∧ s0.mem.read8 a = frame[i]'hi
    simp [Mem.perm, Mem.isLazyFree, Mem.read8, hs0_cell]
  have hcarve := memPool_carve_above (m := s0.mem) (lo := STACK_BASE_MIN)
    (base := execveStackBase inputs) (len := inputs.init.stackSize)
    (by rw [hb.2.2.2.2.2.2.2.1]; exact hb.1)
    (by rw [hb.2.2.2.2.2.2.2.1]; omega)
  refine Entails.trans hcarve ?_
  rw [← hcap_add,
    memPool_range_split s0.mem (execveStackBase inputs) (n1 := cap) (n2 := frame.length)
      (by omega),
    hbase_add_cap, hlow_rw, hhigh_rw]
  have h1 : ptsTo (execveStackBase inputs) .full (List.replicate cap 0#8) ⊢
      |==> StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) := by
    refine Entails.trans (ptsTo_uninit_of_full _ _) (bupd_mono ?_)
    have hcap_eq : s0.sp.toNat - execveStackBaseNat inputs = cap := by
      rw [hsp]; rfl
    rw [List.length_replicate, hcap_eq, hsp, ← hsp_sub_cap]
    exact pure_sepConj_intro_left (by omega) Entails.rfl
  have h2 : ptsTo (execveInitialSp inputs) .full frame ⊢
      |==> ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry := by
    refine Entails.trans (ptsTo_persist _ _ _) (bupd_mono ?_)
    unfold ExecveStackLayout
    rw [hsp]
    exact pure_sepConj_intro_left ⟨hvalid, rfl⟩ Entails.rfl
  exact Entails.trans (sepConj_mono h1 h2) (bupd_sepConj _ _)

/-- Initial VA-slot budget (`≥ g.initSupply`) and post-`execve` `sigAltStack = {}` projection
    from `img.loadState inputs = .ok s0` under `inputs.Valid` and `img.brkStart.toNat ≤ STACK_BASE_MIN`. -/
theorem loadState_vaSlots_and_sigAltStack_at (g : VaGranularity)
    {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    g.initSupply ≤ countFreeVaSlotsAt g s0.mem ∧ s0.sigAltStack = {} := by
  obtain ⟨hwf, _, _, _, _, _, _, _, _, _, _, hsas, _, hmem⟩ := loadState_unpack hvalid hbrk hload
  refine ⟨?_, hsas⟩
  have hb := execve_nat_bounds hvalid
  have hmin : STACK_BASE_MIN = 2 ^ 38 := rfl
  have htask : TASK_SIZE = 2 ^ 48 := rfl
  have hceil : inputs.init.stackSize ≤ STACK_SIZE_MAX := hvalid.2.1.2.size_ceil
  have hmax : STACK_SIZE_MAX = 128 * 1024 * 1024 := rfl
  have hwLen : inputs.init.stackSize ≤ 2 * g.slotBytes := by
    cases g <;> (dsimp [VaGranularity.slotBytes]; omega)
  let frame := execveFrameBytes inputs img.phdrVaddr img.phent img.phnum img.entry
  let stackRegion : Snapshot.Region :=
    { start := execveInitialSp inputs, perm := Perm.rw, bytes := frame }
  let baseMem : Memory := ⟨Snapshot.loadCellAt (img.segments ++ [stackRegion])⟩
  have hmem' : s0.mem = baseMem.mapZero (execveStackBase inputs) inputs.init.stackSize := hmem
  have hframe_len : frame.length = 8 * execveTableWordCount inputs + execveInfoLen inputs :=
    length_execveFrameBytes _ _ _ _ hvalid.2.1.1.random16
  apply countFreeVaSlotsAt_ge_initSupply_of_window2 g (wLo := execveStackBaseNat inputs)
    (wLen := inputs.init.stackSize) hwLen
  intro a ha38 hout
  have hbase_cell : baseMem.cells a = none := by
    show Snapshot.loadCellAt (img.segments ++ [stackRegion]) a = none
    rw [loadCellAt_above_brk [stackRegion] hwf hbrk (by omega)]
    unfold Snapshot.loadCellAt
    have hnlt : ¬ ((a - stackRegion.start).toNat < stackRegion.bytes.length) := by
      show ¬ ((a - execveInitialSp inputs).toNat < frame.length)
      rcases hout with hlt | hge
      · have hlt_sp : a.toNat < (execveInitialSp inputs).toNat := by omega
        have hwrap := bv_sub_toNat_of_lt hlt_sp
        omega
      · have hle_sp : (execveInitialSp inputs).toNat ≤ a.toNat := by omega
        have hsub := bv_sub_toNat_of_le hle_sp
        omega
    simp only [List.findSome?_cons, List.findSome?_nil, hnlt, ↓reduceDIte]
  have ha_off : decide ((a - execveStackBase inputs).toNat < inputs.init.stackSize) = false := by
    apply decide_eq_false
    rcases hout with hlt | hge
    · have hlt_b : a.toNat < (execveStackBase inputs).toNat := by omega
      have hwrap := bv_sub_toNat_of_lt hlt_b
      omega
    · have hle_b : (execveStackBase inputs).toNat ≤ a.toNat := by omega
      have hsub := bv_sub_toNat_of_le hle_b
      omega
  have hs0_cell : s0.mem.cells a = none := by
    rw [hmem']
    dsimp only [Mem.mapZero]
    rw [ha_off, Bool.false_and]
    exact hbase_cell
  simp [Mem.perm, hs0_cell]

/-- Initial 64 GiB VA-slot budget (`≥ 3998`) and post-`execve` `sigAltStack = {}` projection
    from `img.loadState inputs = .ok s0` under `inputs.Valid` and `img.brkStart.toNat ≤ STACK_BASE_MIN`. -/
theorem loadState_vaSlots_and_sigAltStack {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    3998 ≤ countFreeVaSlots s0.mem ∧ s0.sigAltStack = {} := by
  simpa only [countFreeVaSlotsAt_gib64,
    show VaGranularity.gib64.initSupply = 3998 from rfl] using
    loadState_vaSlots_and_sigAltStack_at .gib64 hvalid hbrk hload

/-- Post-`execve` kernel signal-disposition table projection (`s0.sigActions = fun _ => {}`)
    from `img.loadState inputs = .ok s0`. -/
theorem loadState_sigActions {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hload : img.loadState inputs = .ok s0) :
    s0.sigActions = (fun _ => {}) := by
  unfold ElfImage.loadState at hload
  dsimp only at hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨⟨_, _⟩, _, hok⟩ := except_bind_ok hload
  injection hok with hs0
  subst hs0
  rfl

/-- Post-`execve` external syscall `Oracle` and initial query counter
    (`s0.oracle = inputs.init.oracle ∧ s0.oracleIdx = 0`) from `img.loadState inputs = .ok s0`. -/
theorem loadState_oracle_and_idx {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hload : img.loadState inputs = .ok s0) :
    s0.oracle = inputs.init.oracle ∧ s0.oracleIdx = 0 := by
  unfold ElfImage.loadState at hload
  dsimp only at hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨⟨_, _⟩, _, hok⟩ := except_bind_ok hload
  injection hok with hs0
  subst hs0
  exact ⟨rfl, rfl⟩

/-- `ElfImage.loadState` initializes `sigMask = 0#64` and `sigPending = 0#64`. -/
theorem loadState_sigMask_and_sigPending {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hload : img.loadState inputs = .ok s0) :
    s0.sigMask = 0#64 ∧ s0.sigPending = 0#64 := by
  unfold ElfImage.loadState at hload
  dsimp only at hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨_, hload⟩ := except_ite_err_ok hload
  obtain ⟨⟨_, _⟩, _, hok⟩ := except_bind_ok hload
  injection hok with hs0
  subst hs0
  exact ⟨rfl, rfl⟩

/-- One-shot initial separation-logic world extraction at VA slot granularity `g` from
    `fullStateWorldAt g s0`, retaining `sigActionsOwn (fun _ => {})`, `sigMaskOwn 0#64`,
    `sigPendingOwn 0#64`, and `oracleOwn .full inputs.init.oracle ∗ oracleIdxOwn 0`. -/
theorem loadState_world_init_with_oracle_and_sigs_at (g : VaGranularity)
    {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorldAt g s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            vaSlotsAt g g.initSupply ∗
            sigActionsOwn (fun _ => {}) ∗
            sigAltStackOwn {} ∗
            sigMaskOwn 0#64 ∗
            sigPendingOwn 0#64 ∗
            oracleOwn .full inputs.init.oracle ∗
            oracleIdxOwn 0 ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  obtain ⟨_, _, _, _, _, _, _, hregs, _, htp, hbrks, hbrke, hpm, hfs, htr⟩ :=
    loadState_state_props hvalid hbrk hload
  obtain ⟨hvas, hsas⟩ := loadState_vaSlots_and_sigAltStack_at g hvalid hbrk hload
  have hsa := loadState_sigActions hload
  obtain ⟨hsm, hsp⟩ := loadState_sigMask_and_sigPending hload
  obtain ⟨horc, hoidx⟩ := loadState_oracle_and_idx hload
  have hstdin : s0.fs.stdin = inputs.stdin := by rw [hfs]; rfl
  have hfdc : countFreeDynamicFds s0.fs = FsState.maxOpenFds - 3 := by
    rw [hfs]; exact countFreeDynamicFds_initFsState inputs
  have hout : ProcessOutcome.traceStreamBytes .stdout s0.trace = [] := by rw [htr]; rfl
  have herr : ProcessOutcome.traceStreamBytes .stderr s0.trace = [] := by rw [htr]; rfl
  have hent : s0.fs.entries = (initFsState inputs).entries := by rw [hfs]
  have hva_split : vaSlotsAt g (countFreeVaSlotsAt g s0.mem) =
      (vaSlotsAt g g.initSupply ∗ vaSlotsAt g (countFreeVaSlotsAt g s0.mem - g.initSupply)) := by
    conv => lhs; rw [show countFreeVaSlotsAt g s0.mem =
      g.initSupply + (countFreeVaSlotsAt g s0.mem - g.initSupply) by omega]
    exact vaSlotsAt_add g g.initSupply (countFreeVaSlotsAt g s0.mem - g.initSupply)
  let Wpre : SepProp :=
    stdinStream inputs.stdin ∗
    fdOwn 1#64 .full stdioOutFdEntry ∗
    fdOwn 2#64 .full stdioOutFdEntry ∗
    regsOwn (initMachineRegs s0.sp) ∗
    tpidrOwn .full 0#64 ∗
    brkOwn img.brkStart img.brkStart ∗
    physMem inputs.init.physMemAvail ∗
    fdCredit (FsState.maxOpenFds - 3) ∗
    vaSlotsAt g g.initSupply ∗
    sigActionsOwn (fun _ => {}) ∗
    sigAltStackOwn {} ∗
    sigMaskOwn 0#64 ∗
    sigPendingOwn 0#64 ∗
    oracleOwn .full inputs.init.oracle ∗
    oracleIdxOwn 0 ∗
    stdoutStream [] ∗
    stderrStream [] ∗
    fsEntries .full (initFsState inputs).entries ∗
    memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN))
  have hworld : fullStateWorldAt g s0 =
      (vaSlotsAt g (countFreeVaSlotsAt g s0.mem - g.initSupply) ∗
       (Wpre ∗ memPool s0.mem (fun a => decide (STACK_BASE_MIN ≤ a.toNat)))) := by
    rw [fullStateWorldAt_eq, stateBaseWorldAt_eq, hstdin, hregs, htp, hbrks, hbrke, hpm, hfdc,
      hva_split, hsa, hsas, hsm, hsp, horc, hoidx, hout, herr, hent,
      memPool_split_at_bound s0.mem STACK_BASE_MIN]
    dsimp only [Wpre]
    ac_rfl
  rw [hworld]
  refine Entails.trans (sepConj_elim_right _ _) ?_
  refine Entails.trans
    (Entails.trans
      (sepConj_mono_right Wpre (loadState_stack_extract hvalid hbrk hload))
      (bupd_frame_l Wpre _))
    (bupd_mono ?_)
  dsimp only [Wpre]
  exact Entails.of_eq (by ac_rfl)

/-- One-shot initial separation-logic world extraction at VA slot granularity `g` from
    `fullStateWorldAt g s0`, retaining `sigActionsOwn (fun _ => {})`, `sigMaskOwn 0#64`,
    and `sigPendingOwn 0#64`. -/
theorem loadState_world_init_with_sigs_at (g : VaGranularity)
    {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorldAt g s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            vaSlotsAt g g.initSupply ∗
            sigActionsOwn (fun _ => {}) ∗
            sigAltStackOwn {} ∗
            sigMaskOwn 0#64 ∗
            sigPendingOwn 0#64 ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  refine Entails.trans (loadState_world_init_with_oracle_and_sigs_at g hvalid hbrk hload) (bupd_mono ?_)
  refine Entails.trans (Entails.of_eq ?_)
    (sepConj_elim_right (oracleOwn .full inputs.init.oracle ∗ oracleIdxOwn 0) _)
  ac_rfl

/-- One-shot initial separation-logic world extraction at VA slot granularity `g` from
    `fullStateWorldAt g s0`, retaining `oracleOwn .full inputs.init.oracle ∗ oracleIdxOwn 0`. -/
theorem loadState_world_init_with_oracle_at (g : VaGranularity)
    {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorldAt g s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            vaSlotsAt g g.initSupply ∗
            sigAltStackOwn {} ∗
            oracleOwn .full inputs.init.oracle ∗
            oracleIdxOwn 0 ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  refine Entails.trans (loadState_world_init_with_oracle_and_sigs_at g hvalid hbrk hload) (bupd_mono ?_)
  refine Entails.trans (Entails.of_eq ?_)
    (sepConj_elim_right (sigActionsOwn (fun _ => {}) ∗ sigMaskOwn 0#64 ∗ sigPendingOwn 0#64) _)
  ac_rfl

/-- One-shot initial separation-logic world extraction from `fullStateWorld s0` retaining
    `oracleOwn .full inputs.init.oracle ∗ oracleIdxOwn 0`. -/
theorem loadState_world_init_with_oracle {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorld s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            vaSlots 3998 ∗
            sigAltStackOwn {} ∗
            oracleOwn .full inputs.init.oracle ∗
            oracleIdxOwn 0 ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  simpa only [fullStateWorldAt_gib64, vaSlotsAt_gib64,
    show VaGranularity.gib64.initSupply = 3998 from rfl] using
    loadState_world_init_with_oracle_at .gib64 hvalid hbrk hload

/-- One-shot initial separation-logic world extraction from `fullStateWorld s0` under `inputs.Valid`,
    `img.brkStart.toNat ≤ STACK_BASE_MIN`, and `img.loadState inputs = .ok s0`, retaining initial
    `sigActionsOwn (fun _ => {})`, `sigMaskOwn 0#64`, and `sigPendingOwn 0#64` alongside
    `sigAltStackOwn {}` and splitting static lower memory (`< STACK_BASE_MIN`) cleanly from
    `StackBelow` + persistent `ExecveStackLayout`. -/
theorem loadState_world_init_with_sigs {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorld s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            vaSlots 3998 ∗
            sigActionsOwn (fun _ => {}) ∗
            sigAltStackOwn {} ∗
            sigMaskOwn 0#64 ∗
            sigPendingOwn 0#64 ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  simpa only [fullStateWorldAt_gib64, vaSlotsAt_gib64,
    show VaGranularity.gib64.initSupply = 3998 from rfl] using
    loadState_world_init_with_sigs_at .gib64 hvalid hbrk hload

/-- One-shot initial separation-logic world extraction at VA slot granularity `g` from
    `fullStateWorldAt g s0`. -/
theorem loadState_world_init_at (g : VaGranularity)
    {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorldAt g s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            vaSlotsAt g g.initSupply ∗
            sigAltStackOwn {} ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  refine Entails.trans (loadState_world_init_with_sigs_at g hvalid hbrk hload) (bupd_mono ?_)
  refine Entails.trans (Entails.of_eq ?_)
    (sepConj_elim_right (sigActionsOwn (fun _ => {}) ∗ sigMaskOwn 0#64 ∗ sigPendingOwn 0#64) _)
  ac_rfl

/-- Whole-binary `ElfCorrect` bridge at VA slot granularity `g`. -/
theorem elfCorrect_of_loadState_reaches_at (g : VaGranularity)
    {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {minPhysMem : ProcessInputs → Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs → inputs.Valid)
    (hreaches : ∀ inputs s0,
      inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs →
      img.loadState inputs = .ok s0 →
      Reaches (fun out => out.exitCode = 0#64 ∧ out.signal = none ∧ post inputs out)
        img.entry (fullStateWorldAt g s0) (fun _ => ⌜False⌝)) :
    ElfCorrect elfBytes pre post Program.pureMem minPhysMem :=
  elfRunsTo_of_loadState_reaches_at g hparse hbrk hvalid hreaches

/-- One-shot initial separation-logic world extraction from `fullStateWorld s0` under `inputs.Valid`,
    `img.brkStart.toNat ≤ STACK_BASE_MIN`, and `img.loadState inputs = .ok s0`, splitting static
    lower memory (`< STACK_BASE_MIN`) cleanly from `StackBelow` + persistent `ExecveStackLayout`. -/
theorem loadState_world_init {img : ElfImage} {inputs : ProcessInputs} {s0 : State}
    (hvalid : inputs.Valid)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hload : img.loadState inputs = .ok s0) :
    fullStateWorld s0 ⊢
      |==> (stdinStream inputs.stdin ∗
            fdOwn 1#64 .full stdioOutFdEntry ∗
            fdOwn 2#64 .full stdioOutFdEntry ∗
            regsOwn (initMachineRegs s0.sp) ∗
            tpidrOwn .full 0#64 ∗
            brkOwn img.brkStart img.brkStart ∗
            physMem inputs.init.physMemAvail ∗
            fdCredit (FsState.maxOpenFds - 3) ∗
            vaSlots 3998 ∗
            sigAltStackOwn {} ∗
            stdoutStream [] ∗
            stderrStream [] ∗
            fsEntries .full (initFsState inputs).entries ∗
            memPool s0.mem (fun a => decide (a.toNat < STACK_BASE_MIN)) ∗
            StackBelow s0.sp (s0.sp.toNat - execveStackBaseNat inputs) ∗
            ExecveStackLayout s0.sp inputs img.phdrVaddr img.phent img.phnum img.entry) := by
  refine Entails.trans (loadState_world_init_with_sigs hvalid hbrk hload) (bupd_mono ?_)
  refine Entails.trans (Entails.of_eq ?_)
    (sepConj_elim_right (sigActionsOwn (fun _ => {}) ∗ sigMaskOwn 0#64 ∗ sigPendingOwn 0#64) _)
  ac_rfl

/-- Whole-binary `ElfCorrect` bridge via `Reaches` and `loadState_ok_of_valid`. -/
theorem elfCorrect_of_loadState_reaches {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {post : ProcessInputs → ProcessOutcome → Prop}
    {minPhysMem : ProcessInputs → Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs → inputs.Valid)
    (hreaches : ∀ inputs s0,
      inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs →
      img.loadState inputs = .ok s0 →
      Reaches (fun out => out.exitCode = 0#64 ∧ out.signal = none ∧ post inputs out)
        img.entry (fullStateWorld s0) (fun _ => ⌜False⌝)) :
    ElfCorrect elfBytes pre post Program.pureMem minPhysMem :=
  elfRunsTo_of_loadState_reaches hparse hbrk hvalid hreaches

/-- Whole-binary `ElfSafe` bridge via `Reaches` and `loadState_ok_of_valid`. -/
theorem elfSafe_of_loadState_reaches {elfBytes : List (BitVec 8)} {img : ElfImage}
    {pre : ProcessInputs → Prop} {minPhysMem : ProcessInputs → Nat}
    (hparse : ElfImage.parse elfBytes = .ok img)
    (hbrk : img.brkStart.toNat ≤ STACK_BASE_MIN)
    (hvalid : ∀ inputs, inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs → inputs.Valid)
    (hreaches : ∀ inputs s0,
      inputs.init.physMemAvail ≥ minPhysMem inputs ∧ pre inputs →
      img.loadState inputs = .ok s0 →
      Reaches (fun out => out.exitCode = 0#64 ∧ out.signal = none ∧ True)
        img.entry (fullStateWorld s0) (fun _ => ⌜False⌝)) :
    ElfSafe elfBytes pre Program.pureMem minPhysMem :=
  elfCorrect_of_loadState_reaches hparse hbrk hvalid hreaches

end Carbon.Process
end
