# `ProofLib/VDec/Transfer`: Imperative Combinators, Simulation, & `AutoEquiv` Transfer

`ProofLib/VDec/Transfer/` (`namespace VDec.Transfer`) builds structured mutable imperative combinators, relational simulation rules, hybrid functionalization, and automated cross-optimization / clone equivalence transfer (`AutoEquiv`) on top of `VDec.Extract.MProg`. Verify a reference atom once, then transfer `Carbon.AbiCallOk` onto `-O3` builds or monomorphized clones in a few lines. See [`../COOKBOOK.md`](../COOKBOOK.md) ([Recipe 5](../COOKBOOK.md#recipe-5-cross-optimization-and-clone-equivalence-transfer-autoequiv)) and [`../README.md`](../README.md).

## 1. Module Map

| File | Key Exports | Responsibility |
|---|---|---|
| [`Imperative.lean`](Imperative.lean) | `readFieldM`, `writeFieldM`, `readElem{8,32,64}M`, `writeElem{8,32,64}M`, `whileM`, `whilePureCondM`, `whileStepM`, `forRangeM`, `repeatM`, `whileStepM_ok`, `MProgOk.forRangeM_inv`, `MProgOk.call_framed` | Typed struct-field and slice-element operations inside `MProg`, structured imperative loop combinators, and their Hoare rules over `MProgOk`. |
| [`Sim.lean`](Sim.lean) | `MProgRefines`, `MProgSim`, `sim_loop_lockstep`, `forRangeM_unroll_k`, `sim_loop_unroll_k`, `sim_licm_hoist`, `sim_inline_callee`, `liftFnAtom_transfer_monadic*_sound`, `liftFnAtom_transfer_mprogPure*_sound` | General mutable refinement (`MProgRefines`) and relational region simulation (`MProgSim`), proved-once optimization transfer rules, and manual `CodeAtom → AbiCallOk` transfer bridges. |
| [`Functionalize.lean`](Functionalize.lean) | `funcPure`, `FunctionalizesState`, `FunctionalizesStruct`, `funcStructUpdate`, `funcByteLoop`, `hybrid_block_transfer`, `hybrid_struct_block_transfer`, `hybrid_slice_block_transfer` | Embeds purely functional value, struct-codec, and byte-loop specs inside effectful `MProg` programs containing outer calls or mutations. |
| [`AutoEquiv.lean`](AutoEquiv.lean) | `vdec_tv_pure`, `vdec_tv_pure_with`, `vdec_tv_mprog`, `sim_whileStepM_lockstep*`, `sim_forRangeM_unroll_k_auto*`, `sim_licm_hoist_whileStepM_ro`, `sim_licm_hoist_forRangeM_ro`, `sim_inline_callee_auto`, `sim_inline_callee_bind`, `liftFnAtom_autoEquiv_*` | Automated translation-validation tactics and one-line `CodeAtom → AbiCallOk` transfer combinators backing `arm64-decompile --prove-equiv`. |

## 2. Automated Transfer Tactics & Combinators (`AutoEquiv.lean`)

| Optimization / Clone Pattern | Proof Tooling | End-to-End Bridge |
|---|---|---|
| Pure / RO acyclic DAG (`-O1` vs `-O3`, strength reduction) | `dsimp only [...]; vdec_tv_pure` (or `vdec_tv_pure_with [...]`) | `liftFnAtom_autoEquiv_pure_reg` / `liftFnAtom_autoEquiv_pure` / `liftFnAtom_autoEquiv_pure_opt` |
| Straight-line / atomic / call-bearing `MProg` | `vdec_tv_mprog` | `liftFnAtom_autoEquiv_monadic` / `liftFnAtom_autoEquiv_monadic_sim` |
| Lockstep loops (`whileStepM`) | `sim_whileStepM_lockstep` / `sim_whileStepM_lockstep_fuel` + `vdec_tv_mprog` | `liftFnAtom_autoEquiv_monadic` |
| Read-only LICM hoisting out of a loop | `sim_licm_hoist_whileStepM_ro` / `sim_licm_hoist_forRangeM_ro` + `vdec_tv_mprog` | `liftFnAtom_autoEquiv_monadic` |
| Arbitrary-trip-count `k`-way unrolling (`k ∈ {2,4,8}` + epilogue) | `sim_forRangeM_unroll_k_auto` + `vdec_tv_mprog` | `liftFnAtom_autoEquiv_monadic` |
| Callee inlining / monomorphization | `sim_inline_callee_auto` / `sim_inline_callee_bind` + `vdec_tv_mprog` | `liftFnAtom_autoEquiv_monadic` |

## 3. Minimal Cross-Opt Transfer Snippet

```lean
import ProofLib.VDec.Transfer.AutoEquiv

-- 1. Prove pure equivalence once between -O1 and -O3 extracted views:
theorem myFn_o1_eq_o3 (x0 x1 x2 : BitVec 64) :
    myFnO1Pure x0 x1 x2 = myFnO3Pure x0 x1 x2 := by
  dsimp only [myFnO1Pure, myFnO3Pure]  -- unfold emitted block helpers
  vdec_tv_pure

-- 2. Transfer AbiCallOk onto the -O3 atom in one call:
theorem myFn_o3_abi_ok {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    {ctx : SepProp} [SepPersistent ctx]
    (hctx : ctx ⊢ CodeAtomLoaded myFnO3Atom pl)
    (hsrc : ∀ rb : MachineRegs, myPre rb → myFnO1Pure rb.x0 rb.x1 rb.x2 = myRet rb) :
    AbiCallOk onExit (pl.atomAddr myFnO3Atom.id) ctx (pureRegAbiSpec 0 myPre myRet) :=
  VDec.Transfer.liftFnAtom_autoEquiv_pure_reg
    myFnO3Atom myFnO3MachCFG myFnO3Hints myFnO3IR 3
    myPre myRet (fun rb => myFnO3Pure rb.x0 rb.x1 rb.x2) (fun _ => 12)
    hctx myFnO3_decompiled myFnO3_all64 rfl rfl rfl {}
    (fun rb _ => myFnO3Pure_eq (symAddrOfSigs pl myFnO3MachCFG.symSigs) [] rb.x0 rb.x1 rb.x2)
    (fun rb hpre => (hsrc rb hpre).symm.trans (myFn_o1_eq_o3 rb.x0 rb.x1 rb.x2))
```

*(For stateful/loop functions, prove `MProgRefines` via `sim_*` + `vdec_tv_mprog` and lift with `liftFnAtom_autoEquiv_monadic`; see [Recipe 5](../COOKBOOK.md#recipe-5-cross-optimization-and-clone-equivalence-transfer-autoequiv).)*
