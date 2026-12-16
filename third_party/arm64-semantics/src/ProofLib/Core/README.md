# `ProofLib/Core`: Re-Exported Object/Syscall Helpers vs. Sealed Iris Internals

`ProofLib/Core/` splits sharply into **4 publicly re-exported user-facing modules** (zero `Iris` imports, re-exported automatically by `public import ProofLib`) and **14 sealed internal model modules** (private to `ProofLib/Logic/Core.lean`).

> [!IMPORTANT]
> **DO NOT search, import, or read `Core/World.lean`, `Core/GroundBridge.lean`, `Core/VaSlots.lean`, or `Core/Model*.lean` when writing proofs!**
> Those 14 files contain the sealed `Iris` camera, step-indexed `SafeRun` model, and adequacy proofs; they are privately imported inside [`../Logic/Core.lean`](../Logic/Core.lean) and inaccessible behind opaque `SepProp`.
> - For `SepProp`, world resources, `Reaches`, `AbiCallOk`, and Linux `SVC #0` Hoare rules, read **[`../Logic/README.md`](../Logic/README.md)**.
> - For relocatable atoms, placements, `.rodata`, and static ELF linking, read **[`../Object/README.md`](../Object/README.md)** and **[`../SymExec/README.md`](../SymExec/README.md)**.

---

## 1. The 4 User-Facing Re-Exported Modules

All four modules below have **zero `Iris` imports** and are re-exported by `public import ProofLib`:

### [`ObjUnit.lean`](ObjUnit.lean) (`namespace Carbon.ObjLink`)
Per-atom spatial assertions and relocation-native Hoare steppers backing `sym_*` tactics and [`../Object/README.md`](../Object/README.md):
- **Per-atom ownership assertions** (`[SepPersistent]` except writable data/BSS):
  - `CodeAtomLoaded (atom : CodeAtom) (pl : LinkPlacement) : SepProp`
  - `CodeAtomRangeLoaded (atom : CodeAtom) (pl : LinkPlacement) (startOff endOff : Nat) : SepProp`
  - `RODataAtomLoaded (atom : ObjDataAtom) (pl : LinkPlacement) : SepProp`
  - `GotSlotFrozen (pl : LinkPlacement) (tgt : TargetRef) : SepProp`
  - `VeneerLoaded (veneerAddr targetAddr : BitVec 64) : SepProp`
  - `RWDataAtomInit (atom : ObjDataAtom) (pl : LinkPlacement) : SepProp`
  - `BssDataAtomInit (atom : ObjDataAtom) (pl : LinkPlacement) : SepProp`
- **Single-instruction & $O(\log K)$ lookup helpers**: `CodeWordAt`, `CodeSingleRelocAt`, `CodeWordTree` (`CodeWordTree.Valid`, `CodeWordTree.codeWordAt_of_lookup`), `LinkPlacement.callTarget`, `LinkPlacement.callTargetAddend`.
- **`memPool` realization bridges**: `CodeAtomLoaded.of_phdrAndRealizes` / `.of_checkPhdrSlice`, `RODataAtomLoaded.of_checkPhdrSlice*` / `.of_phdrRw_freeze`, `RWDataAtomInit.of_phdrAndRealizes`, `BssDataAtomInit.of_checkPhdrBss`, `GotSlotFrozen.of_phdr_{ro,rw}`, `VeneerLoaded.of_phdr_rx`.
- **Relocation-native steppers** (invoked automatically by `sym_step`/`sym_call`/`sym_jump`):
  - Atom / range / single-reloc steppers: `step_atom_pure_noReloc`, `step_atom_adrpAdd`, `step_atom_gotPair`, `step_atom_tlsIePair`, `step_atom_single_{adrp,adrpNc,adrpGot,addLo12,gotLdr}`, `step_atom_call26*`, `step_atom_tail_jump26`, `step_atom_blr*`, `step_atom_bl_noReloc*`, `step_atom_tail_br`, `veneerLoaded_abiCallOk*`, and matching `step_range_*` / `step_singleReloc_*` / `step_word_*` variants.
- **Sub-atom slicing, placement rebinding, & dead-symbol masking**: `CodeAtomLoaded.sliceRange_noReloc`, `CodeAtomLoaded.sliceSubAtom_noReloc`, `codeAtomLoaded_rebindSym`, `*_maskDeadSyms`, `RODataAtomLoaded.of_subslice`, `CodeAtomLoaded.of_equiv`, `roDataAtomLoaded_{bounds,noRelocs,extract_slice,read_byte}`.

### [`SyscallDefs.lean`](SyscallDefs.lean) (`namespace Carbon`, plus `Arm64.SIGABRT_BIT`)
Pure syscall payload transformations, validity predicates, page-alignment helpers, and VA-slot granularity parameters shared with [`../Logic/Syscalls.lean`](../Logic/Syscalls.lean):
- **`SYS_ppoll` & signal payloads**: `ppollClearRevents`, `ValidPpollStdioBuf`, `length_sigAction_toBytes`, `length_sigAltStack_toBytes`, `ValidRtSigactionSet`, `updateSigActions`, `evalRtSigactionUpdate`, `evalRtSigactionPending`, `ValidRtSigprocmaskHow`, `evalRtSigprocmaskUpdate` (`_block`/`_unblock`/`_setmask`), `evalSigAltStackUpdate`, `ValidSigAltStackSet`.
- **Page alignment & canonical user VA**: `pageAlignUp_{mod,pos,mono,eq_self,zero}`, `le_pageAlignUp`, `untaggedAddr_of_{le,lt}_userVaLimit`.
- **`SYS_madvise` classification**: `isMadviseBehaviorValid`, `isMadviseNoopHint`, `isMadviseBehaviorValid_of_isMadviseNoopHint`.
- **Anonymous-`mmap` VA-slot granularity (`VaGranularity`)**: `.gib64` (default), `.gib2`, `.gib1`, `.mib512`, `.mib256`, `.mib64`, with `.slotBytes`, `.numSlots`, `.lowerSkip`, `.initSupply`, and `.maxVmaBytes`.

### [`SyscallFsDefs.lean`](SyscallFsDefs.lean) (`namespace Carbon`)
Pure oracle, VFS, and vectored I/O payload helpers shared with [`../Logic/SyscallsFs.lean`](../Logic/SyscallsFs.lean):
- **`timespec` / `stat` / `lseek`**: `length_encodeTimespec` (`= 16`), `length_encodeLinuxStat` (`= 128`), `SEEK_SET_W32`, `SEEK_CUR_W32`, `SEEK_END_W32`, `lseekBaseOffset`.
- **Pathnames, `openat`, & VFS updates**: `cStringOfBytes`, `OPEN_AUX_MASK`, `OPEN_WRONLY_CREAT_TRUNC_BASE`, `ValidRelFilePath`, `updateFsEntries` (`_self`, `_ne`, `_idem`), `spliceFileWrite` (`_nil`, `_of_ne_nil`, `_append`).
- **`struct iovec` serialization (`writev`)**: `encodeIovecs` (`length_encodeIovecs`), `concatIovecBytes` (`_append`).

### [`GroundDefs.lean`](GroundDefs.lean) (`namespace Carbon`)
Pure byte-granular ground partial-heap carrier publicly re-exported by [`../Logic/Core.lean`](../Logic/Core.lean) (zero `Iris` imports):
- **Carrier & relations**: `GroundCell` (`.rw`, `.ro`, `.protNone`, `.lazy`), `GroundHeap`, `Disjoint`, `union`, `GhostValid`, `PhysMatches`, `Matches`, and `Sub` for bridging ground separation-logic specifications to `SepProp` and `Reaches`.

---

## 2. The 14 Sealed Internal Model Modules (Engine Internals Only)

Never import or read these files in user proofs — every theorem they expose is already re-exported in sealed form via [`../Logic/README.md`](../Logic/README.md):

| Internal Module(s) | Sealed Engine Role |
|---|---|
| `World.lean`, `VaSlots.lean` | `Iris` `WorldUR` resource algebra (`OFEs`/CMRAs for memory, registers, FDs, signals, VA-slot pools, ghost state) and `StateInterp`. |
| `GroundBridge.lean` | Sealed `Iris` bridge connecting `GroundHeap` to `WorldUR` and `SepProp` (used internally by `Logic/Core.lean`). |
| `Model.lean`, `ModelAtomics.lean` | Step-indexed `ExecAt` / `SafeRun` adequacy model, instruction/memory step rules, and LSE/LL-SC atomic transitions. |
| `ModelSyscalls.lean`, `ModelSyscallsPpoll.lean`, `ModelOracleSyscalls.lean`, `ModelFsHelpers.lean`, `ModelFileSyscalls.lean` | Internal `Iris`-level proofs for exit, signals, `ppoll`, `getrandom`/`clock_gettime`, stdio, `writev`, and VFS file syscalls. |
| `ModelVmSyscalls.lean`, `ModelVmProtect.lean`, `ModelVmRemap.lean`, `ModelVmBrkMadvise.lean` | Internal `Iris`-level proofs for `mmap`, `munmap`, `mprotect`, `mremap`, `brk`, and `madvise`. |
