# `ProofLib/VDec/Lift`: Verified Machine-to-`LowIR` Lifters, `FnCert`, & `AbiBridge`

`ProofLib/VDec/Lift/` (`namespace VDec.Lift`) certifies AArch64 `CodeAtom` bytes and relocations directly against `Arm64.decode` via `decide +kernel`, lifts decoded CFGs into `LowIR`, and bridges `IRFnOk` into `Carbon.AbiCallOk` over abstract `LinkPlacement`. Users primarily import [`AbiBridge.lean`](AbiBridge.lean) and [`FnCert.lean`](FnCert.lean) (generated `*Decomp.lean` files import them automatically). See [`../COOKBOOK.md`](../COOKBOOK.md) and [`../README.md`](../README.md).

## 1. Module Map

| File(s) | Key Exports | Responsibility |
|---|---|---|
| [`FnCFG.lean`](FnCFG.lean), [`FnLiftState.lean`](FnLiftState.lean), [`FnLift.lean`](FnLift.lean) | `FnMachCFG`, `FnHints`, `FrameLayout`, `checkFnDecompiled`, `liftFnBlock` | Full-function machine CFG (`.call26`, `.jump26`, `.adrpAdd`, split `.adrpPage`/`.addLo12`/`.ldst*Lo12`, `.blr`, `.tailBr`, `.jumpTable`), total-partition stack frame layout (`allocas ∪ slots ∪ pads`), and computable `LowIR` lifter. |
| [`FnCert.lean`](FnCert.lean) | `checkFnDecompiled_of_perBlock`, `ListForall2`, `eqBytesGapped`, `RelocCursorInv` | Linear `O(N + \|relocs\|)` single-pass byte-chunk and per-block `decide +kernel` certificate composer keeping peak RSS under `1.2 GiB`. |
| [`FnSound.lean`](FnSound.lean) *(supported by `FnCore`, `FnRun`, `FnInstDelta`, `FnAlu*Sound`, `FnSimd*Sound`, `FnAtomicSound`, `FnGenMemSound`, `FnFrameMemSound`, `FnInstSound`, `FnBlockInitSound`, `FnEdgeSound`, `FnTermSound`)* | `FnAbiBridge`, `liftFnAtom_sound`, `checkFnDecompiled_withMaxCalleeStack`, `allBlockIn64_withMaxCalleeStack` | Once-and-for-all soundness proof transferring `checkFnDecompiled = true` + `IRFnOk` into `Carbon.AbiCallOk` (covering scalar ALU, NEON/SIMD memory, LSE/LL-SC atomics, frames, calls, and jump tables). |
| [`AbiBridge.lean`](AbiBridge.lean) | `abiCallSpec`, `abiCallSpecAddr`, `abiCallSpecSret`, `abiCallSpecLocs`, `OnlyArgsRets`, `calleeEnvOfList*`, `calleeAbiEnv_ofList*`, `calleeAbiEnv_1..4`, `calleeEntryOk_abi*`, `calleeEntryOk_data`, `calleeAddrOk_abi`, `irFnOk_abi0..6`, `liftFnAtom_abi_sound*`, `liftFnAtom_abi_sret_sound`, `liftFnAtom_abi_locs_sound` | Ergonomic `AbiSpec ↔ IRCallSpec` and `CalleeAbiEnv` / `CalleeAddrOk` combinators for standard GPR (`x0..x6`), `x8` `sret`, and mixed GPR/SIMD (`v0..v7`) entry ABIs. |
| [`MachCFG.lean`](MachCFG.lean), [`LeafLift.lean`](LeafLift.lean), [`LeafSound.lean`](LeafSound.lean) *(plus `LeafCore`, `LeafAluSound`, `LeafInstSound`)* | `MachCFG`, `LeafHints`, `checkLeafDecompiled`, `liftLeafAtom_sound` | Lightweight frameless zero-relocation leaf lifter (`--mode leaf`). |

## 2. Core Bridging APIs (`AbiBridge.lean`)

| Scenario | Key Declarations | Usage Notes |
|---|---|---|
| Standard GPR entry (`x0..x6`, `retCount ≤ 2`) | `liftFnAtom_abi_sound`, `liftFnAtom_abi_sound_withMaxCalleeStack` | Pass `mcs : Nat` with `_withMaxCalleeStack` so one `myFn_decompiled` cert works for any callee stack budget. |
| Direct `.call26` / `.jump26` callees | `calleeEnvOfList`, `calleeAbiEnv_ofList` / `calleeAbiEnv_1..4`, `calleeEntryOk_abi`, `calleeEntryOk_abi_atom`, `calleeEntryOk_data` | Align the spec list 1-to-1 with `cfg.symSigs`; use `calleeEntryOk_data` for `.rodata`/table symbols. |
| Indirect `blr` / tail `br` callees | `calleeEnvOfListWithAddr`, `abiCallSpecAddr`, `calleeAbiEnv_ofListWithAddr`, `calleeAddrOk_abi` | Indirect entries **must** use `abiCallSpecAddr` (never bare `abiCallSpec`); pass `(hcallAddr := ...)`. |
| `x8` `sret` or SIMD `v0..v7` entry | `liftFnAtom_abi_sret_sound` (`OnlyArgsRetsSret`), `liftFnAtom_abi_locs_sound` (`abiCallSpecLocs`) | Use when entry locations include `x8` or vector registers `v0..v7`. |

## 3. Parameterized Callee Lift Snippet

```lean
import ProofLib.VDec.Lift.AbiBridge

theorem myFn_atom_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement)
    (ctx : SepProp) [SepPersistent ctx] (mcs : Nat)
    (hctx : ctx ⊢ CodeAtomLoaded myFnAtom pl) (hnoVen : pl.veneerAt myFnAtom.id 12 = none)
    (hhelper : AbiCallOk onExit (pl.symAddr "helper_fn") ctx (helperSpec mcs)) :
    AbiCallOk onExit (pl.atomAddr myFnAtom.id) ctx (myFnSpec (16 + mcs)) :=
  liftFnAtom_abi_sound_withMaxCalleeStack
    myFnAtom myFnMachCFG myFnHints myFnIR (myFnCallees pl mcs) (myFnSpec (16 + mcs)) 1 1 mcs
    hctx myFn_decompiled myFn_all64 rfl rfl rfl rfl {}
    (calleeAbiEnv_1 (calleeEntryOk_abi rfl
      (fun r hr _ _ => by simp [myFnAtom] at hr; rw [hr]; exact hnoVen)
      (fun _ hs => ⟨helperSpec mcs, hs, {}, Nat.le_refl mcs, hhelper⟩)))
    (myFn_ir_ok pl mcs)
```
