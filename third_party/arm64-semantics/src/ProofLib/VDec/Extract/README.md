# `ProofLib/VDec/Extract`: Pure, State-Passing, & Monadic (`MProg`) Functional Extraction

`ProofLib/VDec/Extract/` (`namespace VDec.Extract`) extracts `LowIR` functions into executable pure, state-passing, or effect-polymorphic monadic (`MProg`) Lean definitions and proves once-and-for-all soundness into `IRFnOk` and `Carbon.AbiCallOk`. Use this layer whenever you want to prove functional correctness in plain Lean instead of stepping separation-logic heap ops block by block. See [`../COOKBOOK.md`](../COOKBOOK.md) ([Recipes 1–3](../COOKBOOK.md#recipe-1-pure-and-read-only-function-extraction)) and [`../README.md`](../README.md).

## 1. Module Map

| File | Key Exports | Responsibility |
|---|---|---|
| [`Pure.lean`](Pure.lean) | `ReadRegion`, `SepRegion`, `evalPureOps`, `evalPureFuel`, `extractPure`, `evalPure`, `sepRegionsToMem` | Pure & multi-region read-only evaluator over `LowIR` plus computable acyclic DAG checker (`extractPure`). |
| [`Sound.lean`](Sound.lean) | `evalPureOps_sound`, `evalPureFuel_sound`, `extractPure_sound` | Once-and-for-all soundness of pure/RO evaluation into `wpOps` and `IRReaches`. |
| [`Bridge.lean`](Bridge.lean) | `pureAbiSpec`, `pureRegAbiSpec`, `purePairRelAbiSpec`, `liftFnAtom_pure*_sound`, `liftFnAtom_extractPure*_sound`, `abiCallOk_of_pure*_spec_conseq` | `CodeAtom → AbiCallOk` bridges for 1-ret and 2-ret pure/RO functions (zero manual IR proof lines). |
| [`State.lean`](State.lean) | `RWRegion` (`.init`, `.uninit`), `evalStateOps`, `evalStateFuel`, `extractState`, `evalState`, `readStateMem`, `writeRWRegions` | Disjoint read-write region evaluator supporting initialized buffers, `ptsToUninit` slots, and partial initialization. |
| [`StateSound.lean`](StateSound.lean) | `rwRegionsOwn`, `rwBytesOwn`, `evalStateFuel_sound`, `extractState_sound` | Once-and-for-all soundness of `evalStateFuel` / `extractState` into `IRReaches` over `rwRegionsOwn ∗ regionsOwn`. |
| [`StateBridge.lean`](StateBridge.lean) | `stateAbiSpec`, `stateVoidAbiSpec`, `statePairRelAbiSpec`, `liftFnAtom_state*_sound`, `liftFnAtom_extractState*_sound`, `abiCallOk_of_state*_spec_conseq*` | `CodeAtom → AbiCallOk` bridges for RW value, void, pair-return, and `sret` functions, with `_ctx` wrappers for `.rodata`. |
| [`Oracle.lean`](Oracle.lean) | `evalPureFuelOracle`, `evalStateFuelOracle`, `liftFnAtom_pureOracle*_sound`, `liftFnAtom_stateOracle*_sound` | Explicit `oracle : Nat → BitVec 64` evaluators for `Op.undef64` (e.g., dead `x1` on a 2-register `None` return), quantified over all oracles. |
| [`Monadic.lean`](Monadic.lean) | `MProg`, `MProg.bind`, `evalMProgPure`, `evalMonadicOps`, `evalMonadicFuel` | Effect tree covering memory, atomics (`readAtomic`, `writeAtomic`, `atomicRmwOp`, `casOp`, `stxrOp`), direct/indirect/tail calls, jump tables, and `allocas`. |
| [`MonadicSound.lean`](MonadicSound.lean) | `MProgOk`, `MProgOk.bind`, `MProgOk.conseq`, `MProgOk.frame`, `MProgOk.of_evalMProgPure`, `MProgOk.ret_reclaim`, `allocasToRWRegions` | Weakest-precondition judgment over `MProg` with scoped stack-`alloca` reclamation and soundness into `IRReaches`. |
| [`MonadicBridge.lean`](MonadicBridge.lean) | `liftFnAtom_monadic_sound*`, `liftFnAtom_mprogPure*_sound`, `liftFnAtom_monadic_abi7`, `liftFnAtom_monadic_abi8`, `irFnOk_abi7`, `irFnOk_abi8` | `CodeAtom → AbiCallOk` bridges for monadic functions (`argCount ≤ 8`, `sret`, callees, atomics, and escaped stack `allocas`). |

## 2. Picking the Right Extractor & Bridge

| Function Profile | Extractor & Core Bridge | Custom `AbiSpec` Adapter |
|---|---|---|
| Pure / RO acyclic DAG (no stores, calls, or `allocas`) | `extractPure` + `liftFnAtom_extractPure_reg_sound` / `liftFnAtom_extractPure_sound` | `abiCallOk_of_pure_spec_conseq` / `abiCallOk_of_pureReg_spec_conseq` |
| Pure / RO cyclic loop (fuel-bounded) | `evalPureFuel` + `liftFnAtom_pure_sound` / `liftFnAtom_pure_pairRel_sound` | `abiCallOk_of_pure_spec_conseq` / `abiCallOk_of_purePairRel_spec_conseq_ctx` |
| Disjoint RW buffers/structs (no calls or `allocas`) | `extractState` / `evalStateFuel` + `liftFnAtom_extractState*_sound` / `liftFnAtom_state*_sound` | `abiCallOk_of_state_spec_conseq*` / `abiCallOk_of_stateVoid_spec_conseq_ctx` |
| Callees, escaped stack `allocas`, atomics, `argCount = 7..8` | `evalMonadicFuel` + `MProgOk` + `liftFnAtom_monadic_sound_withMaxCalleeStack` / `liftFnAtom_monadic_abi7..8` | Takes arbitrary `abiSpec : AbiSpec` directly |
| Uninitialized payload register (`Op.undef64`) | `evalPureFuelOracle` / `evalStateFuelOracle` + `liftFnAtom_*Oracle*_sound` | Same `pure*` / `state*` consequence wrappers |

## 3. Minimal Pure-to-`AbiCallOk` Snippet

```lean
import ProofLib.VDec.Extract.Bridge

theorem myFn_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement)
    (ctx : SepProp) [SepPersistent ctx] (dq : Dfrac) (bs : List (BitVec 8))
    (hctx : ctx ⊢ CodeAtomLoaded myFnAtom pl) :
    AbiCallOk onExit (pl.atomAddr myFnAtom.id) ctx (myCustomSpec dq bs) :=
  abiCallOk_of_pure_spec_conseq (Nat.zero_le _)
    (fun _ => by dsimp only [myCustomSpec, regionsOwn]; sep_perm)
    (fun _ _ => by dsimp only [myCustomSpec, regionsOwn]; sep_perm)
    (liftFnAtom_extractPure_sound myFnAtom myFnMachCFG myFnHints myFnIR myFnProg 2
      (fun _ => bs.length = 16) (fun rb => [(rb.x0, dq, bs)]) (fun rb => myModel bs rb.x1)
      hctx myFn_decompiled myFn_all64 rfl rfl rfl myFn_extracted {}
      (fun rb hlen => myFn_eval_eq (symAddrOfSigs pl myFnMachCFG.symSigs) rb.x0 rb.x1 bs hlen))
```
