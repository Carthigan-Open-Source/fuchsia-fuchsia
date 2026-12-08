# `ProofLib/VDec/IR`: Typed Block-Argument SSA `LowIR`, Weakest Preconditions, & `ir_*` Tactics

`ProofLib/VDec/IR/` (`namespace VDec.IR`) defines the typed block-argument De Bruijn SSA intermediate representation (`LowIR`) shared across all `ProofLib.VDec` lifters and extractors, interprets `LowIR` directly into sealed `Carbon.SepProp` via inductive `wpOps` and `IRReaches`, and provides focused proof combinators and `ir_*` tactics. For end-to-end recipes, see [`../COOKBOOK.md`](../COOKBOOK.md) (especially [Recipe 4](../COOKBOOK.md#recipe-4-direct-lowir-proofs-with-ir_-tactics-focus-and-loop)) and [`../README.md`](../README.md).

## 1. Module Map

| File | Key Exports | Responsibility |
|---|---|---|
| [`Syntax.lean`](Syntax.lean) | `Ty`, `Val`, `PureOp`, `Op`, `Cond`, `Term`, `BasicBlock`, `IRFn`, `evalPureOp`, `evalCond` | De Bruijn block-argument SSA AST (`i32`/`i64`/`v128`/`flags`, `Op.undef64`, direct/indirect calls, atomics, `Term.switch` jump tables) using the exact trusted `Arm64` evaluators. |
| [`WP.lean`](WP.lean) | `IRCallSpec`, `CalleeEnv`, `wpOpStep`, `wpOps`, `wpTerm`, `IRReaches`, `IRFnOk`, `allocasUninit`, `wpOps_call0..2`, `wpOps_callIndirect0..2` | Shallow-over-deep inductive `wpOps` & `IRReaches` into `Carbon.SepProp`, with mid-block `conseq`, `bupd`, `pure_left`, and `exists_left` constructors. |
| [`BV.lean`](BV.lean) | `ir_bv`, `ir_bv at h`, `truncate32_zeroExtend64`, `zeroExtend64_truncate32_of_lt`, `and_mask_of_lt`, `conditionHolds_*_subPState_toNat` | Narrow closed `simp only` normalizer for `LowIR` width casts, low-bit masks, and `subPState`/`logicalPState` flags without unfolding `AddWithCarry`. |
| [`Focus.lean`](Focus.lean) | `wpOps_load{8,16,32,64}_at`, `wpOps_store{8,16,32,64}_at`, `wpOps_load64_focus`, `wpOps_store64_focus`, `wpOps_storePair64_focus`, `ptsToUninit_16_split` | Address-equality-friendly load/store combinators, byte/halfword slice helpers, and one-step focus/unfocus wrappers around abstract container predicates. |
| [`Loop.lean`](Loop.lean) | `IRReaches.nat_loop`, `IRReaches.wf_loop`, `IRReaches.frame_const`, `IRReaches.unpack_exists`, `IRReaches.unpack_pure` | Well-founded and `Nat`-measure cutpoint loop combinators, constant framing, and spatial existential/pure unpacking over `IRReaches`. |
| [`SimdLib.lean`](SimdLib.lean) | `expandByteMask`, `packMask8`, `rbit_clz_lsr3_expandByteMask_spec`, `evalCmeq8b_dup8b_eq`, `evalCmltZero8b_eq` | 8-lane NEON byte-mask and `RBIT`/`CLZ` lowest-set-lane scan algebra for vectorized `LowIR` loops. |
| [`Tactics.lean`](Tactics.lean) | `ir_enter`, `ir_steps`, `ir_step_mem`, `ir_pure`, `ir_branch`, `ir_branch_bv`, `ir_exists`, `ir_pure_left`, `ir_bupd`, `ir_conseq`, `ir_undef`, `ir_load*_slice`, `ir_store*_slice`, `ir_pull_frame`, `ir_frame`, `ir_ret` | Main `LowIR` tactic suite: auto-steps pure bursts and scalar/pair memory ops via `sep_perm`, splits branches with flag normalization, and handles mid-block ghost/existential elimination. |

## 2. Core Signatures & Tactics

| API / Tactic | Exact Signature / Syntax | Purpose |
|---|---|---|
| `IRFnOk` | `IRFnOk (fn : IRFn) (callees : CalleeEnv) (spec : IRCallSpec) : Prop` | Whole-function `LowIR` Hoare triple; enter via `irFnOk_abi0..6` ([`../Lift/AbiBridge.lean`](../Lift/AbiBridge.lean)) or `irFnOk_abi7..8` ([`../Extract/MonadicBridge.lean`](../Extract/MonadicBridge.lean)). |
| `irReaches_noAllocas` | `apply irReaches_noAllocas rfl` | Drops empty `allocasUninit ab fn.allocas 0` when `fn.allocas = []`. |
| `ir_enter` / `ir_steps` | `ir_enter; ir_steps` | Steps into the current `BasicBlock`, reduces pure ops, and auto-steps scalar/pair loads & stores via `sep_perm`. |
| `ir_branch_bv` / `ir_bv` | `ir_branch_bv hcond` / `ir_bv at hcond` | Splits `condBr` and normalizes `ConditionHolds` on `subPState` / `logicalPState` without unfolding `AddWithCarry`. |
| Mid-block unpackers | `ir_exists x`, `ir_pure_left h`, `ir_bupd`, `ir_conseq Q`, `ir_undef v` | Unpack callee postcondition existentials/pure facts/updates or `Op.undef64` without leaving `wpOps`. |
| `IRReaches.nat_loop` | `IRReaches.nat_loop (measure : α → Nat) argsOf invOf hstep s0` | Strong-induction loop cutpoint over `IRReaches` (or general `IRReaches.wf_loop` + `IRReaches.frame_const`). |
| `wpOps_load64_focus` | `wpOps_load64_focus haddr hsplit hmerge hnext` | Focuses a container predicate `P ⊢ ptsToU64 addr dq v ∗ R` for a single load and restores `P` immediately. |

## 3. Minimal Direct `LowIR` Proof Pattern

```lean
import ProofLib.VDec.IR.Tactics
import ProofLib.VDec.IR.Loop
import ProofLib.VDec.Lift.AbiBridge

theorem myFn_ir_ok (pl : LinkPlacement) :
    IRFnOk myFnIR (myFnCallees pl) (abiCallSpec 1 1 myFnSpec) := by
  apply irFnOk_abi1; intro ab a0; apply irReaches_noAllocas rfl
  ir_enter; ir_steps; ir_branch_bv hcond
  · ir_enter; ir_steps; ir_abi_simp; ir_ret
  · ir_enter
    apply wpOps_call1 (spec := abiCallSpec 1 1 helperSpec) (R := emp)
      (by simp [myFnCallees, calleeEnvOfList, calleePredAt])
      (by ir_abi_simp; ir_frame)
    intro r0; ir_steps; ir_abi_simp; ir_pure_left hr; ir_ret
```
