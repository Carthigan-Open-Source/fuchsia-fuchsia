# `ProofLib.VDec` Proof Cookbook

Copy-pasteable recipes for proving compiled AArch64 `CodeAtom`s with `ProofLib.VDec`. Every recipe uses exact `ProofLib.VDec` APIs and ends in standard `Carbon.AbiCallOk` with zero TCB edits and strict `[propext, Classical.choice, Quot.sound]` axioms.

**Subdirectory references**: [`IR/`](IR/README.md) · [`Extract/`](Extract/README.md) · [`Lift/`](Lift/README.md) · [`Transfer/`](Transfer/README.md) · [Overview & Architecture](README.md)

| If your function has... | Start with |
|---|---|
| Pure arithmetic / read-only buffers / `.rodata` tables (no stores, calls, or `allocas`) | [Recipe 1](#recipe-1-pure-and-read-only-function-extraction) |
| Mutable buffers or C/Rust structs (no calls or escaped `allocas`) | [Recipe 2](#recipe-2-stateful-read-write-functions-and-struct-lenses) |
| Direct/indirect calls, escaped stack `allocas`, atomics, `argCount = 7..8`, or jump tables | [Recipe 3](#recipe-3-monadic-functions-with-callees-allocas-or-jump-tables) |
| Custom separation-logic invariants, SIMD byte-scans, or hand-tuned CFG loops | [Recipe 4](#recipe-4-direct-lowir-proofs-with-ir_-tactics-focus-and-loop) |
| An already-verified `-O1`/reference atom to transfer to `-O3` or a monomorphized clone | [Recipe 5](#recipe-5-cross-optimization-and-clone-equivalence-transfer-autoequiv) |
| A large switch or multi-arm dispatcher (`≥ 25` blocks / `≥ 150` insns) | [Recipe 6](#recipe-6-splitting-large-dispatchers-across-parallel-arm-modules---split-arms) |

> **Preflight (`< 100 ms`):** Run `./tools/dev/lean-sig/lean-sig doctor --build` before starting a proof. Never abandon VDec over a missing binary; `arm64-decompile` lives at `tools/target/release/arm64-decompile` (`tools/Cargo.toml`) and builds in ~20 s. Pair VDec proofs with `bv_solve`/`bv_smt`, `slice_smt`, and `limb_smt` ([`ProofLib/BV/README.md`](../BV/README.md)), plus the deterministic solvers in `ProofLib/Solvers/` (`list_solve`, `nat_ring`, `nat_divmod`, `cond_solve`, `enc_cursor_solve`).

---

## Recipe 1: Pure and Read-Only Function Extraction

Use `VDec.Extract.Bridge` when a function only performs pure ALU/SIMD ops and read-only loads (`extractPure` for acyclic DAGs, `evalPureFuel` for cyclic loops).

```toml
# MyPkg/Proofs/Build/decompile.toml (or CLI: arm64-decompile --atoms ... --atom read_widget --emit-high --out ...)
base_dir = "../.."
atoms = "Generated/WidgetAtoms.lean"
out_dir = "Generated"

[[fn]]
atom = "read_widget"
fn_name = "readWidget"
out = "ReadWidgetDecomp.lean"
emit_high = true
```

```lean
import ProofLib.VDec.Extract.Bridge
import ProofLib.VDec.High.Fuse
import MyPkg.Generated.ReadWidgetDecomp

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift VDec.Extract

-- 1. Certify acyclic extraction once (for cyclic loops, skip this and use `liftFnAtom_pure_sound` with fuel).
theorem readWidget_extracted :
    extractPure readWidgetIR = some { fn := readWidgetIR, maxFuel := 8 } := by
  decide +kernel

-- 2. Prove the extracted pure view equals your mathematical model (plain Lean, no SepProp).
theorem readWidget_model_eq (symAddr : SymId → BitVec 64) (p thresh : BitVec 64)
    (bs : List (BitVec 8)) (hlen : bs.length = 16) :
    evalPure { fn := readWidgetIR, maxFuel := 8 } symAddr [(p, bs)] [.i64 p, .i64 thresh] =
      some [.i64 (readWidgetModel bs thresh)] := by
  rw [← readWidgetPure_eq symAddr [(p, bs)] p thresh]
  dsimp only [readWidgetPure, readWidgetModel]
  vdec_fuse; bv_solve

-- 3. Lift directly to `pureAbiSpec` and adapt to any custom `AbiSpec` via consequence.
theorem readWidget_abi_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement)
    (ctx : SepProp) [SepPersistent ctx] (dq : Dfrac) (bs : List (BitVec 8))
    (hctx : ctx ⊢ CodeAtomLoaded read_widgetAtom pl) :
    AbiCallOk onExit (pl.atomAddr read_widgetAtom.id) ctx (readWidgetSpec dq bs) :=
  abiCallOk_of_pure_spec_conseq (Nat.zero_le _)
    (fun _ => by dsimp only [readWidgetSpec, regionsOwn]; sep_perm)
    (fun _ _ => by dsimp only [readWidgetSpec, regionsOwn]; sep_perm)
    (liftFnAtom_extractPure_sound
      read_widgetAtom readWidgetMachCFG readWidgetHints readWidgetIR
      { fn := readWidgetIR, maxFuel := 8 } 2
      (fun _ => bs.length = 16) (fun rb => [(rb.x0, dq, bs)])
      (fun rb => readWidgetModel bs rb.x1)
      hctx readWidget_decompiled readWidget_all64 rfl rfl rfl
      readWidget_extracted {}
      (fun rb hlen => readWidget_model_eq (symAddrOfSigs pl readWidgetMachCFG.symSigs)
        rb.x0 rb.x1 bs hlen))
```

*(Variants: `liftFnAtom_extractPure_reg_sound` / `pureRegAbiSpec` when `regsOf = []`; `liftFnAtom_pure_sound` for fuel-bounded cyclic loops; `liftFnAtom_extractPure_pairRel_sound` for 2-register `(x0, x1)` returns; `VDec.Extract.Oracle` `liftFnAtom_pureOracle*_sound` when `Op.undef64` appears.)*

---

## Recipe 2: Stateful Read-Write Functions and Struct Lenses

For functions mutating disjoint buffers or structs without external calls or escaped stack `allocas`, combine `VDec.High.Lens` (`StructSchema`, `FieldLens`, `StructCodec`, `structOwn`) with `VDec.Extract.StateBridge`.

```lean
import ProofLib.VDec.Extract.StateBridge
import ProofLib.VDec.High.Lens
import MyPkg.Generated.WidgetLenses      -- generated via `shared_lenses` or `--emit-lenses`
import MyPkg.Generated.CursorStepDecomp

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift VDec.Extract VDec.High

-- Generated in WidgetLenses.lean (O(F) sorted schema + `writeOptPatches` codec):
--   WidgetCursor.countLens : FieldLens (BitVec 64) := FieldLens.u64 0
--   WidgetCursor.flagsLens : FieldLens (BitVec 16) := FieldLens.u16 12
--   WidgetCursor.schema    : StructSchema
--   WidgetCursor.schema_ok : WidgetCursor.schema.isSortedNonOverlapping = true := by decide +kernel
--   WidgetCursor.codec     : StructCodec WidgetCursor

@[expose] def cursorStepSpec (s : WidgetCursor) : AbiSpec where
  stackNeed := 0
  pre := fun rb => structOwn WidgetCursor.codec rb.x0 s
  post := fun rb rb' =>
    let res := cursorStepModel s (rb.x1.truncate 32)
    ⌜rb'.x0 = res.1⌝ ∗ structOwn WidgetCursor.codec rb.x0 res.2

theorem cursorStep_abi_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement)
    (ctx : SepProp) [SepPersistent ctx] (s : WidgetCursor)
    (hctx : ctx ⊢ CodeAtomLoaded cursor_stepAtom pl) :
    AbiCallOk onExit (pl.atomAddr cursor_stepAtom.id) ctx (cursorStepSpec s) := by
  refine abiCallOk_of_state_spec_conseq
    (preP := fun _ => True) (roOf := fun _ => [])
    (rwIn := fun rb => [(rb.x0, WidgetCursor.codec.encode s)])
    (retFn := fun rb => (cursorStepModel s (rb.x1.truncate 32)).1)
    (rwOut := fun rb => [(rb.x0, WidgetCursor.codec.encode (cursorStepModel s (rb.x1.truncate 32)).2)])
    (Nat.le_refl 0)
    (fun rb => by
      dsimp only [cursorStepSpec, regionsOwn]
      sep_rw [structOwn_to_rwRegionsOwn_singleton WidgetCursor.codec rb.x0 s]; sep_frame)
    (fun rb rb' => by
      dsimp only [cursorStepSpec, regionsOwn]
      sep_rw [rwRegionsOwn_singleton_to_structOwn WidgetCursor.codec rb.x0
        (cursorStepModel s (rb.x1.truncate 32)).2]; sep_frame)
    ?_
  refine liftFnAtom_extractState_sound
    cursor_stepAtom cursorStepMachCFG cursorStepHints cursorStepIR cursorStepStateProg 2
    (fun _ => True) (fun _ => [])
    (fun rb => [(rb.x0, WidgetCursor.codec.encode s)])
    (fun rb => (cursorStepModel s (rb.x1.truncate 32)).1)
    (fun rb => [(rb.x0, WidgetCursor.codec.encode (cursorStepModel s (rb.x1.truncate 32)).2)])
    hctx cursorStep_decompiled cursorStep_all64 rfl rfl rfl cursorStep_extractState {} ?_
  intro rb _
  have hspec := cursorStep_high_spec (sepRegionsToMem []) rb.x0 rb.x1 s
  rw [cursorStepHigh_eq_pure] at hspec
  exact cursorStepPure_eq_some _ _ _ _ _ hspec
```

*(For void mutators use `liftFnAtom_extractState_void_sound` / `liftFnAtom_state_void_sound`; for `x8` `sret` void functions with relational post-states use `liftFnAtom_state_sret_void_rel_sound` / `liftFnAtom_extractState_sret_void_rel_sound`; when `.rodata` tables live in `ctx`, use `abiCallOk_of_state_spec_conseq_ctx` / `abiCallOk_of_stateVoid_spec_conseq_ctx` to pull them into `roOf`. For multi-buffer `Option (BitVec 8)` RW arrays with pairwise non-overlapping regions, import `ProofLib.VDec.Extract.RWArray` for typed `readOptU{8,16,32,64}` / `writeOptU{8,16,32,64}` and `NoOvl` dispatch lemmas.)*

---

## Recipe 3: Monadic Functions with Callees, `allocas`, or Jump Tables

When a function calls external callees, passes an escaped stack buffer (`fn.allocas ≠ []`), executes atomics, takes `7..8` arguments, or dispatches through a `.rodata` jump table, lift through `VDec.Extract.MonadicBridge` and `VDec.Lift.AbiBridge`.

```lean
import ProofLib.VDec.Extract.MonadicBridge
import ProofLib.VDec.Lift.AbiBridge
import MyPkg.Generated.CallWithBufDecomp

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift VDec.Extract

-- 1. Bind `symSigs` entries (SymId 0 = `ext_combine`) in a `CalleeEnv`.
@[expose] def callWithBufCallees (pl : LinkPlacement) (mcs : Nat) : CalleeEnv :=
  calleeEnvOfList pl callWithBufMachCFG.symSigs [
    fun s => ∃ a0 a1 : BitVec 64, s = abiCallSpec 2 1 (extCombineSpec mcs a0 a1)
  ]

-- 2. Prove `MProgOk`: step pure RW ops with `MProgOk.writeMem`/`readMem`,
--    hand off stack buffers at `MProgOk.call`, and reclaim `allocas` via `MProgOk.ret_reclaim`.
private theorem callWithBuf_mprog_ok (pl : LinkPlacement) (mcs : Nat)
    (rb : MachineRegs) (ab : AllocaId → BitVec 64) :
    MProgOk (callWithBufCallees pl mcs) []
      (fun rv => abiCallPost (callWithBufSpec mcs) (readCallArgVals rb 2) 1 rv ∗
        allocasUninit ab callWithBufIR.allocas 0)
      (callWithBufMonadic ab rb.x0 rb.x1)
      (allocasToRWRegions ab callWithBufIR.allocas 0 ++ []) emp
      (fun rv _ => abiCallPost (callWithBufSpec mcs) (readCallArgVals rb 2) 1 rv ∗
        allocasUninit ab callWithBufIR.allocas 0) := by
  simp only [callWithBufMonadic, MProg.store, MProg.doCall, MProg.load,
    bind, Bind.bind, Pure.pure, MProg.writeMem_bind, MProg.call_bind, MProg.readMem_bind,
    MProg.ret_bind]
  refine MProgOk.writeMem (writeRWRegions_uninit16_words2 (ab 0) rb.x0 rb.x1 []) ?_
  refine MProgOk.call (spec := abiCallSpec 2 1 (extCombineSpec mcs rb.x0 rb.x1)) (R := emp)
    (rwOf := fun _ => [RWRegion.init (ab 0) (words2Bytes (f0 rb.x0 rb.x1) (f1 rb.x0 rb.x1))])
    (pOf := fun rv => ⌜rv = [.i64 (fRet rb.x0 rb.x1)]⌝ ∗ emp)
    ⟨rb.x0, rb.x1, rfl⟩ ?_ ?_ ?_
  · -- Precondition handoff: convert `rwBytesOwn` -> `ptsTo` via `rwBytesOwn_to_ptsTo`
    exact handoff_pre_proof
  · -- Postcondition return: convert `ptsTo` -> `rwBytesOwn` via `ptsTo_to_rwBytesOwn`
    exact handoff_post_proof
  · intro rv _ _
    apply MProgOk.pure_left; rintro rfl
    refine MProgOk.readMem (readStateMem_init16_w0 [] (ab 0) _ _ []) ?_
    refine MProgOk.ret_reclaim (ab := ab) (allocas := callWithBufIR.allocas) ?_ ?_
    · exact ⟨rfl, by simp [words2Bytes, Carbon.Pure.leBytes64_length], trivial⟩
    · simp [callWithBufIR, rwRegionsOwn, regionsOwn, abiCallPost, callWithBufSpec]; exact bupd_intro _

-- 3. Discharge `CalleeAbiEnv` and lift with `liftFnAtom_monadic_sound_withMaxCalleeStack`.
theorem callWithBuf_abi_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement)
    (ctx : SepProp) [SepPersistent ctx] (mcs : Nat)
    (hctx : ctx ⊢ CodeAtomLoaded call_with_bufAtom pl)
    (hnoVen : pl.veneerAt call_with_bufAtom.id 24 = none)
    (hExt : ∀ a0 a1, AbiCallOk onExit (pl.symAddr "ext_combine") ctx (extCombineSpec mcs a0 a1)) :
    AbiCallOk onExit (pl.atomAddr call_with_bufAtom.id) ctx (callWithBufSpec mcs) := by
  have hcallees : CalleeAbiEnv onExit call_with_bufAtom pl ctx mcs
      callWithBufMachCFG.symSigs (callWithBufCallees pl mcs) :=
    calleeAbiEnv_1 (calleeEntryOk_abi rfl
      (fun r hr _ _ => by simp [call_with_bufAtom] at hr; subst hr; exact hnoVen)
      (fun _ ⟨a0, a1, hs⟩ => ⟨extCombineSpec mcs a0 a1, hs, {}, Nat.le_refl mcs, hExt a0 a1⟩))
  refine liftFnAtom_monadic_sound_withMaxCalleeStack
    call_with_bufAtom callWithBufMachCFG callWithBufHints callWithBufIR
    (callWithBufCallees pl mcs) (callWithBufSpec mcs) 2 1 mcs
    (fun _ => []) (fun _ => []) (fun _ => emp) (fun _ => callWithBufMonadicMaxFuel)
    hctx callWithBuf_decompiled callWithBuf_all64 rfl rfl rfl rfl {} hcallees
    (fun _ => by simp [callWithBufSpec, rwRegionsOwn, regionsOwn]; exact bupd_intro _) ?_
  intro rb ab
  rw [callWithBufMonadic_eq (callWithBufCallees pl mcs).symAddr ab 0 rb.x0 rb.x1]
  exact callWithBuf_mprog_ok pl mcs rb ab
```

- **One-line call stepping (`mprog_call`) & sep-logic combinators**: For call-heavy glue functions, step `MProg.doCall` / `MProg.call` / `MProg.tailCall` directly with `mprog_call`:
  ```lean
  mprog_call (helperSpec v0)                   -- void (rc = 0) or x8 sret: resolves hasCall, auto-frames P, reduces abiCallPost*
  mprog_call (computeSpec n) with r0           -- 1-return (rc = 1): names BitVec 64 return r0
  refine mprog_pure_left_sep fun hr0 => ?_     -- unpack leading ⌜φ⌝ from framed callee postcondition
  mprog_call (pairSpec r0) with lo hi          -- 2-return (rc = 2): names (lo, hi)
  refine mprog_exists_left_sep fun w => ?_     -- unpack framed ∃ₛ w from callee postcondition
  refine mprog_or_left_sep ?_ ?_               -- split framed (P1 ∨ₛ P2) ∗ R
  exact mprog_ret_noalloca (by sep_perm)       -- or mprog_ret_alloca / mprog_ret_frame
  ```
  Pass a bare `AbiSpec`, an `IRCallSpec`, a local `hasCall` proof, or omit the argument to auto-discover from local hypotheses. For borrowed fractional-ownership reads (`ptsTo addr dq bs`) directly out of `P` without an `ro` entry, use `mprog_load_ptsTo_dq` / `mprog_load16_ptsTo_dq` / `mprog_load_u{8,16,32,64}_dq` together with `mprog_bupd_sub`, `mprog_exists_sub`, and `mprog_pull_pure`. `MProgOk.tailCall` (and `tailCall_reclaim`) accept a `|==>` update in `hret`, matching `MProgOk.ret`.
- **Declarative lifting (`vdec_lift`)**: For concise `CodeAtom → AbiCallOk` setup without writing explicit `liftFnAtom_*` + `CalleeAbiEnv` + `readCallArgVals` boilerplate, import `ProofLib.VDec.Extract.LiftMacro` and invoke:
  ```lean
  vdec_lift monadic myAtom myCFG myHints myIR (2, 1)
    (mcs := mcs, callees := myCallees pl mcs, callee_entries := [h0],
     fuel := fun _ => 16, decompiled := my_decompiled, eq := myMonadic_eq)
  ```
  (Supports flags `sret`, `alloca`, `alloca_bounds`, `alloca_mod16` and options `mcs`, `callees`, `hcallees`, `callee_entries`, `decompiled`, `all64`, `hctx`, `ro`, `rw`, `frame`, `fuel`, `eq`.)
- **5+ callees & dead panic call sites**: Use `calleeAbiEnv_5`..`calleeAbiEnv_8` or the arbitrary-arity `callee_abi_env [h0, h1, ...]` / `callee_abi_env_with_addr [...]` macros instead of manual `match i` on `calleeAbiEnv_ofList`. Bind dead-only panic symbols with `calleeEntryOk_data` (`fun _ => False`, requiring zero `veneerAt` hypotheses); for symbols called at multiple offsets (including dead panic sites), use `calleeEntryOk_abi_atOffsets [0x84, ...]` / `calleeEntryOk_abi_sret_atOffsets`.
- **Symbolic `maxCalleeStack`, `sp+0` `allocas`, & exact mod-16 per-alloca alignment**: `liftFnAtom_monadic_*_withMaxCalleeStack_alloca*` discharge `allAllocasNonNull` automatically for symbolic `base + calleeStack` bounds via `FrameLayout.allAllocasNonNull_withMaxCalleeStack*`. When a frame has 2- or 4-byte-aligned allocas (where `allAllocasAligned8 = false`) or mixed alignments (e.g. `sp + 8` alongside `sp + 108`), use `liftFnAtom_*_alloca_bounds_mod16` (or `vdec_lift ... (alloca_mod16, ...)`) to obtain `AllocaBaseBoundsMod16Ok`, providing exact `(ab i).toNat % 16 = off % 16` plus `.align{2,4,8}`, `.or_mask_eq_add`, and `.or_one_eq_add_one` (`ab i ||| 1#64 = ab i + 1#64`).
- **SIMD / `.rodata` kernels**: Pair `evalMProgPure_{load,load16,store}_do_rw_singleton` / `evalMProgPure_load16_do_ro*` with `MProgOk.extract_ro_readStateMem16` (or `rwRegionsOwn_regionsOwn_readStateMem16`, handling multiple `.discarded` `.rodata` tables against mutable `rw` regions via `ptsTo_agree`) and `@[simp] VDec.IR.evalSimdTblVal_eq_carbon`.
- **Jump tables (`Term.switch`)**: `arm64-decompile` recovers `.rodata` jump tables into `Term.switch`. Both `evalPureFuel` / `extractPure` (Recipe 1) and `evalMonadicFuel` (Recipe 3) step `Term.switch` via `lookupSwitch`; bind any `.rodata` symbol in `symSigs` with `calleeEntryOk_data` (or pull `.rodata` from `ctx` into `roOf`).
- **7–8 args / `sret` / indirect `blr`**: Use `liftFnAtom_monadic_abi7` / `liftFnAtom_monadic_abi8`, `liftFnAtom_monadic_sret_sound*`, or `calleeEnvOfListWithAddr` + `abiCallSpecAddr` + `calleeAddrOk_abi` for `blr`/`br`.

---

## Recipe 4: Direct `LowIR` Proofs with `ir_*` Tactics, `Focus`, and `Loop`

When a function needs custom separation-logic invariants, SIMD byte-scans, or complex mid-block ghost updates, prove `IRFnOk` directly using `VDec.IR.Tactics`, `VDec.IR.Focus`, and `VDec.IR.Loop`, then lift via `liftFnAtom_abi_sound` (or `liftFnAtom_abi_sound_withMaxCalleeStack`).

> **When direct `LowIR` (`IRFnOk`) is cleaner than `MProgOk`**: Prefer direct `IRFnOk` over `MProgOk` for glue functions combining multiple out-pointers with stateful allocator/interface contracts or frequent mid-block ghost updates. In `IRFnOk`, `ir_steps` steps scalar loads and initialized/uninitialized stores (`.X64`/`.W32`/`.H16`/`.B8` directly into `ptsToUninit`), `ir_open_inv h as [x, y, hxy]` opens a `⊢` or `⊢ |==>` struct invariant inline, `ir_sep_rw [h]` / `ir_sep_apply h` rewrite sub-atoms of `P` directly inside `wpOps`/`IRReaches`, `ir_pure_left ⟨a, b⟩` / `ir_exists ⟨x, y⟩` (universe-polymorphic over `Sort _`) destructure hypotheses inline, and `ir_call (calleeSpec ...) with r0 [r1]` steps `Op.call`, `Op.callIndirect`, and `Term.tailCall` in one line without maintaining an `rw : List RWRegion` shadow list. Lift directly via `vdec_lift ir myAtom myCFG myHints myIR (argCount, retCount) (...)` (or `liftFnAtom_abi*_sound*` + `irFnOk_abi0..8` / `irFnOk_abiSret0..8`).

```lean
import ProofLib.VDec.IR.Tactics
import ProofLib.VDec.IR.Loop
import ProofLib.VDec.Extract.LiftMacro

open Arm64 Arm64.Process Carbon Carbon.ObjLink VDec.IR VDec.Lift

private theorem scanLoop_ir_ok (pl : LinkPlacement) (n : Nat) :
    IRFnOk scanLoopIR (scanLoopCallees pl) (abiCallSpec 2 1 (scanLoopSpec n)) := by
  apply irFnOk_abi2; intro ab ptr len
  apply irReaches_noAllocas rfl              -- drop empty `allocasUninit`
  ir_enter; ir_steps
  refine IRReaches.nat_loop (α := Nat × BitVec 64) (measure := fun st => n - st.1)
    (argsOf := fun st => [.i64 (ptr + BitVec.ofNat 64 (8 * st.1)), .i64 st.2])
    (invOf := fun st => scanInv ptr n st.1 st.2) ?_ (0, 0#64)
  intro ⟨i, acc⟩ ih
  ir_enter; ir_branch_bv hdone               -- split condBr + reduce NZCV flags
  · ir_enter; ir_steps; ir_abi_simp; ir_ret  -- exit arm
  · ir_enter; ir_bv at hdone
    ir_open_inv (scanInv_open ptr n i acc) as [elem, hElem]
    ir_steps
    ir_call stepSpec with r0
    ir_exists w; ir_pure_left hw; ir_bupd    -- mid-block unpack inside `wpOps`
    ir_sep_apply (scanInv_close ptr n (i + 1) (acc + r0))
    ir_steps; exact ih (i + 1, acc + r0) (by omega)
```

*(Lift `scanLoop_ir_ok` to `AbiCallOk` with `vdec_lift ir ...` or `liftFnAtom_abi_sound` as in [`Lift/README.md`](Lift/README.md#2-core-bridging-apis-abibridgelean). In `VDec.IR.Focus`, all slice-focus lemmas—`wpOps_load{8_u32_byte,16_u32_slice,32_u32_slice,64_slice,Pair64_slice}` and `wpOps_store{8_byte,16_slice,32_slice,64_slice}`—take `hent` first so `?fullBs` unifies automatically.)*

---

## Recipe 5: Cross-Optimization and Clone Equivalence Transfer (`AutoEquiv`)

Verify a reference atom (`-O1` or canonical clone) once, then transfer `Carbon.AbiCallOk` to an optimized target (`-O3`, LICM, `k`-way unroll, inlined callee, or monomorphized clone) via `arm64-decompile --prove-equiv --z3-check` (or `[[equiv]]` in `decompile.toml`) and `VDec.Transfer.AutoEquiv`.

```lean
import ProofLib.VDec.Transfer.AutoEquiv

-- 1. Pure / RO transfer (`vdec_tv_pure` + `liftFnAtom_autoEquiv_pure_reg`):
theorem myFn_o1_o3_eq (a b c : BitVec 64) :
    myFnO1Pure a b c = myFnO3Pure a b c := by
  dsimp only [myFnO1Pure, myFnO1PureBlk0, myFnO3Pure, myFnO3PureBlk0]
  vdec_tv_pure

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
    (fun rb hpre => (hsrc rb hpre).symm.trans (myFn_o1_o3_eq rb.x0 rb.x1 rb.x2))

-- 2. Stateful / loop / inlined transfer (`vdec_tv_mprog` + `liftFnAtom_autoEquiv_monadic`):
theorem myLoop_licm_refines (callees : CalleeEnv) (cfg c : BitVec 64) (dq : Dfrac)
    (fuel : Nat) (acc n : BitVec 64) :
    MProgRefines callees [(cfg, dq, Arm64.leBytes64 c)]
      (whileStepM (myLoopSrc cfg) fuel (acc, n))
      ((MProg.load cfg .X64).bind fun bs => whileStepM (myLoopBin bs) fuel (acc, n)) := by
  refine sim_licm_hoist_whileStepM_ro callees [(cfg, dq, Arm64.leBytes64 c)]
    cfg .X64 (Arm64.leBytes64 c) _ _ (by simp [sepRegionsToMem, readMemRegions]) ?_ fuel (acc, n)
  intro s; vdec_tv_mprog
-- Pair similarly with `sim_whileStepM_lockstep`, `sim_forRangeM_unroll_k_auto`, or
-- `sim_inline_callee_bind`, then lift via `VDec.Transfer.liftFnAtom_autoEquiv_monadic`.
```

---

## Recipe 6: Splitting Large Dispatchers Across Parallel Arm Modules (`--split-arms`)

Never pack a large switch or cascaded-branch dispatcher (`≥ 25` basic blocks or `≥ 150` instructions) into a single multi-thousand-line proof file. First inspect its CFG with `lean-sig disasm --split-plan`, then generate independent per-arm `module` scaffolds with `arm64-decompile --split-arms`:

```bash
# 1. Inspect basic blocks and monolith risk:
./tools/dev/lean-sig/lean-sig disasm MyPkg/Generated/WidgetAtoms.lean dispatch_tag --split-plan

# 2. Emit sharded *Decomp.lean plus parallel arm proof modules (Common + Arm0..ArmK + Dispatch):
./tools/target/release/arm64-decompile \
  --atoms MyPkg/Generated/WidgetAtoms.lean \
  --atom dispatch_tag \
  --emit-high \
  --shards 4 \
  --out MyPkg/Generated/DispatchTagDecomp.lean \
  --split-arms MyPkg/Proofs/DispatchTag \
  --max-arms 8
```

This writes `Common.lean` (shared state & postcondition types), `Arm0.lean`..`Arm{K-1}.lean` (disjoint `module` leaves, each privately importing `DispatchTagDecomp` and proving one balanced arm group in `~300–600` LOC), and `Dispatch.lean` (thin glue composing all arms). Assign each `Arm<k>.lean` to an independent worker using `lean-sig check <ArmK.lean> --decl <fn>_arm<k>_ok --no-build-stale-deps`, then clean up any linter warnings in one pass with `lean-sig autofix-lints`.

---

## Quick Troubleshooting

| Symptom / Error | Likely Cause | Fix |
|---|---|---|
| `decide +kernel` fails on `checkFnDecompiled` / `FnCert` | Stale `*Decomp.lean` after binary rebuild, or edited `maxCalleeStack` | Re-run `arm64-decompile --config ...`; keep `maxCalleeStack := 0` in `FnHints` and use `liftFnAtom_*_withMaxCalleeStack`. |
| High RSS / slow `decide +kernel` on large functions (`≥ 40` blocks) | Single-module certificate checking all blocks at once | Pass `--shards N` (or `shards = N` in `decompile.toml`) so `FnCert` splits blocks across parallel shard modules. |
| `CalleeAbiEnv` fails on `hnoVen` or `symSigs` index mismatch | Missing veneer-absence hypothesis or `calleeEnvOfList` order differs from `cfg.symSigs` | Thread `hnoVen : pl.veneerAt atom.id <off> = none` per `.call26`/`.jump26`; align `calleeEnvOfList` 1-to-1 with `cfg.symSigs` (use `calleeEntryOk_data` for data/table entries). |
| Indirect `blr` / tail `br` rejected by `CalleeAddrOk` | Callee entry wrapped in `abiCallSpec` instead of `abiCallSpecAddr` | Use `calleeEnvOfListWithAddr` + `abiCallSpecAddr`, discharge via `calleeAddrOk_abi`, and pass `(hcallAddr := ...)`. |
| Residual `allocasUninit ab fn.allocas 0` stuck at return | `fn.allocas ≠ []` in `LowIR` or `MProgOk` proof | In `LowIR`, keep `allocasUninit` framed or convert `.full` stack bytes via `ptsTo_to_ptsToUninit`; in `MProgOk`, finish with `MProgOk.ret_reclaim` (or `tailCall_reclaim`). |
| `extractPure` / `extractState` returns `none` | Function has a cycle, `.call`, `.allocaAddr`, or `.store` (for `extractPure`) | Use `evalPureFuel` / `liftFnAtom_pure_sound` (or `evalStateFuel` / `liftFnAtom_state_sound`) for cycles, and `MonadicBridge` (`MProgOk`) for calls or `allocas`. |
| `OnlyArgsRets` fails to synthesize `{}` | `AbiSpec` mentions registers outside `x0..(argCount-1)` / `x0..(retCount-1)` (or `v0..v7` / `x8`) | Use `liftFnAtom_abi_sret_sound` for `x8` `sret`, `liftFnAtom_abi_locs_sound` for `v0..v7`, or `liftFnAtom_monadic_abi7` / `abi8` for `7..8` GPR args. |
