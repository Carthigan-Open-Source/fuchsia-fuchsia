# `ProofLib/SymExec`: Symbolic Execution, Chunking, Invariant Framing, & `@[fn_spec]`

`ProofLib/SymExec/` implements relocation-native symbolic execution over `Reaches onExit pc P post` and `AbiCallOk` (`namespace Carbon`), normalizing `regsOwn` to a flat 36-field `MachineRegs.mk` record so every GPR/SIMD read and write executes in $O(1)$ without linear register-update chains:
- [`Stepper.lean`](Stepper.lean): single-step, block-step, branch, call/jump, stack frame, `RET`, and `∨ₛ` tactics.
- [`BlockChunk.lean`](BlockChunk.lean): isolated `Reaches.cut_at` chunked execution for 200–2,000 instruction straight-line/SIMD blocks.
- [`InvFrame.lean`](InvFrame.lean): invariant opening/packing, spatial frame hiding, and loop-register latching/generalization.
- [`FnRegistry.lean`](FnRegistry.lean): `@[fn_spec]` symbol-contract registry, `#fn_specs`, and `#check_fn_specs`.

---

## 1. Core Stepper Tactics ([`Stepper.lean`](Stepper.lean))

| Exact Tactic Syntax | Defaults & Behavior | Side Obligations & Stopping Rules |
|---|---|---|
| `sym_step` | Steps **one** logical instruction (or fused 2-word `ADRP+ADD` / `ADRP+LDR` relocation pair) at `pc`, normalizing `regsOwn` to `MachineRegs.mk ...`. | Handles pure GPR, symbolic-flag `CCMP`/`CCMN` (`evalCondComparePure`), scalar FP & Int↔FP ([`../BV/EvalPureFp.lean`](../BV/EvalPureFp.lean)), SIMD/Crypto ops, constant- and symbolic-offset `ptsTo` / `ptsToUninit` / `RODataAtomLoaded` (`.abs64` & `readSlice`) loads & stores, paired `LDP`/`STP` auto-split/merge, LSE atomics (`CAS*`, `SWP*`, `LD<op>*`), `MRS`/`MSR TPIDR_EL0`, and unconditional intra-atom `B`. On `STXR*` with `exclFuel k`, automatically delegates to `sym_stxr`. Fails on symbolic conditional branches (`use sym_branch`), `BL`/`BLR` (`use sym_call`), `SVC`, or `RET` (`use sym_ret`). |
| `sym_steps` / `sym_steps <n>`<br>`sym_steps!` / `sym_steps! <n>` | Steps up to `<n>` (**default `100`**) straight-line instructions. `sym_steps!` additionally enables `carbon.stepper.autoStepSymCcmp` and `carbon.stepper.symReadSlice`. | Stops cleanly (0 errors) right before unresolved conditional branches, `.call26`/`BL`/`BLR`, `SVC`, `STXR`, or `RET`. |
| `sym_steps to <off> [<maxN>]`<br>`sym_steps! to <off> [<maxN>]` | Steps until `pc` reaches `pl.atomAddr atom.id + BitVec.ofNat 64 <off>` (**default `maxN := 200`**). | `<off>` is an atom-relative byte literal (e.g. `0x48`), matching `./tools/dev/lean-sig/lean-sig disasm` offsets. |
| `sym_block [<n>]`<br>`sym_block! [<n>]` | Basic-block stepper (**default `n := 200`**): normalizes `regsOwn` upfront and steps straight-line instructions (including scalar FP/Int↔FP), memory loads/stores (including `.rodata` `.abs64` pointer loads), and deterministic jumps. `sym_block!` additionally enables symbolic-flag `CCMP`/`CCMN` and symbolic-offset `readSlice` fallbacks. | Stops cleanly at calls, `RET`, `SVC`, or symbolic branches; reports exact `+0xXX` hex offset diagnostics if a memory slice or SP 16-byte alignment obligation cannot be discharged. |
| `sym_block to <off> [<maxN>]`<br>`sym_block! to <off> [<maxN>]` | Runs `sym_block` / `sym_block!` stopping as soon as byte offset `<off>` from the current atom base is reached (**default `maxN := 200`**). | Ideal for stepping right up to a call site, loop header, or complex memory access. |
| `sym_stxr [<hId>]` | Steps an exclusive store `STXR*` / `STLXR*` at `pc` using `exclFuel k` in the precondition. | Produces **2 subgoals**: `[ok]` (`Ws = 0`, memory updated, `exclFuel k` preserved) and `[fail]` (`Ws = 1`, memory unchanged, `exclFuel (k - 1)`, binding `<hId> : 0 < k`, **default `hk`**). Introduce fuel at function/loop entry via `apply Reaches.intro_exclFuel; intro k`. |
| `norm_regs` | Eta-expands `regsOwn rb` in-place into flat `regsOwn (MachineRegs.mk ... (SimdRegs.mk ...))`, simplifying `{ rb with ... }`, `writeReg*`, and `abbrev`s. | Essential before `sym_br_table` or when matching a symbolic `rb : MachineRegs` against constructor fields. |
| `atom_decide` | Closes concrete boolean `CodeAtom` / `ObjDataAtom` lookup & decode side obligations with raised `maxRecDepth` + `decide`. | Only for closed ground obligations (never open symbolic variables). |

**Symbolic-offset sub-slice reads & opt-in writes (`MemEval.lean`):**
- **Reads (`sym_step` automatic; `sym_steps!` / `sym_block!` or `carbon.stepper.symReadSlice` in auto-loops)**: When constant-offset slice lookup misses on a load from `ptsTo base dq bs` or `RODataAtomLoaded`, `sym_step` (and `sym_steps!` / `sym_block!`, or `set_option carbon.stepper.symReadSlice true`) falls back to `Carbon.Pure.readSlice bs off.toNat width` (via `Reaches.step_evalMemRead_bvSlice_in_ctx` and `step_evalMemRead_exact_in_ctx`) whenever `off.toNat + width ≤ bs.length` discharges. Similarly, `sym_step` always steps symbolic-flag `CCMP`/`CCMN`, while `sym_steps!` / `sym_block!` (or `set_option carbon.stepper.autoStepSymCcmp true`) enables them inside multi-step auto-loops.
- **Writes (`opt-in`)**: Set **`set_option carbon.stepper.symWriteSlice true`** (default `false`) to allow `sym_step` / `sym_block` to fall back to symbolic-offset `Carbon.Pure.writeSlice` updates on `ptsTo` / `ptsToUninit` stores (via `Reaches.step_evalMemWrite_bvSlice_in_ctx`, `step_evalMemWrite_uninit_bvSlice_in_ctx`, and `step_evalMemWrite_ptsTo_exact_in_ctx`).

---

## 2. Branching, Calls, Stack Frames, & Postconditions ([`Stepper.lean`](Stepper.lean))

### `sym_branch [<hId>]` — Conditional Branches (`CBZ`, `CBNZ`, `TBZ`, `TBNZ`, `B.cond`)

- **Default binder name**: `hbr` when `<hId>` is omitted.
- **Subgoal order (when symbolic)**: Produces **2 subgoals** — **taken (`= true`) first**, **not-taken / fallthrough (`= false`) second** — with `pc` already advanced to each target offset.
- **TWO CRITICAL SHARP EDGES:**
  1. **Boolean `==` / `!=` hypotheses**: On `CBZ` / `CBNZ` / `CMP + B.EQ` / `B.NE`, `hbr` is bound as a boolean equation such as `(rb.x0 == 0#64) = true` or `(rb.x0 == 0#64) = false` (or `b.getLsbD 7 = true`, `ptr.sle 0#64 = true`), **NOT** propositional `rb.x0 = 0#64`. Convert with `beq_iff_eq` / `bne_iff_ne` / `BitVec.ult_iff` / `decide_eq_true_eq`.
  2. **Silent ground-branch pruning (1 goal instead of 2!)**: If the branch condition reduces to closed `true` or `false` (for example, when calling a helper on concrete flags/tags like `0#64`), `sym_branch` **silently prunes the dead arm and leaves ONLY 1 goal**! Writing two `·` bullets will then fail on the second `·` with `No goals to be solved`.

### `sym_call [<calleeThm>]` & `sym_jump` — Direct, Veneer, Tail, & Indirect Calls

- **Target & lookup modes**:
  - **Bare `sym_call`**: Inspects the `.call26` (`BL`) or `.jump26` (`B` tail-call) relocation at `pc` (with zero or non-zero `r.addend` via `LinkPlacement.callTargetAddend` / `step_*_call26_addend` / `tail_*_jump26_addend`), an un-relocated intra-atom `BL imm` (including self-recursion via `step_*_bl_noReloc`), or a resolved `.sym name _` in `rn` for `BLR rn` after an `.rodata` `.abs64` vtable load, and looks up the registered `@[fn_spec]` theorem in `FnRegistry` (or local `AbiCallOk` hypotheses).
  - **Explicit `sym_call (my_callee_ok arg1 arg2 ...)`** (supports `_` natural holes): Uses the supplied `AbiCallOk` proof term directly — handles zero- and non-zero-addend `.call26` (`BL`) and `.jump26` (`B` tail call), un-relocated intra-atom `BL` (e.g. recursive IH; stop `sym_steps`/`sym_block` at intra-atom `BL` via `to 0xXX` or `set_option carbon.stepper.stopOnIntraBl true`), indirect `BLR rn` (both vtable symbol pointers and existential `fnPtr` callback contracts), and tail `BR rn`.
  - **`sym_jump`**: Steps an unconditional relocated `.jump26` (`B target`) jump when treating it as an intra-/inter-atom jump rather than an `AbiCallOk` tail call.
- **What `sym_call` automates**:
  1. Verifies `ctx ⊢ calleeCtx` (duplicating `[SepPersistent]` atoms automatically).
  2. Carves `StackBelow rb.sp calleeSpec.stackNeed` out of the caller's `StackBelow`.
  3. Matches and carves `calleeSpec.pre rb` from the caller's spatial state (including `ptsToUninit rb.x8 outSize` for AAPCS64 `sret` callees!).
  4. Attempts to discharge pure conjuncts of `calleeSpec.pre` via `simp`/`omega` (returning any unproved pure obligations as clean subgoals before the continuation goal).
  5. For `BL`/`BLR`, advances `pc` to `pc + 4#64`, introduces post-call registers preserving `x19..x29`, `sp`, and low-64 `d8..d15`, and deposits `calleeSpec.post rb rbPost`. For `.jump26`/`BR` tail calls, checks stack restoration and unifies postconditions directly.
- **Veneer & Weak-Symbol Rules (Must Know)**:
  - **`.call26` / `.jump26` veneer side condition**: Relocation-native calls check `pl.veneerAt callerAtom.id 0xXX`. Unless testing a veneer explicitly (`VeneerLoaded`), keep `(hven : pl.veneerAt callerAtom.id 0xXX = none)` in scope (best bundled into a per-module `WidgetPlacement pl` `Prop` structure!).
  - **Zero `undefWeak` hypothesis needed for normal symbols**: Relocations to normal non-weak symbols have target `.sym "foo" false`. For `.sym _ false`, `pl.isUndefWeakTarget r.target` reduces **definitionally** to `false` for **every** abstract `pl : LinkPlacement`, so the `(hndef : pl.isUndefWeakTarget ... = false := by decide)` auto-param closes automatically with **zero** hypothesis in `Placement`! Only weak symbols (`.sym "foo" true`) require `pl.undefWeak "foo" = false`.

### Stack Allocation, `RET`, & Disjunctive Postconditions

| Tactic | Behavior & Pre-Conditions |
|---|---|
| `sym_stack_alloc <bytes>` | Carves `<bytes> : Nat` (`bytes ≤ cap`) from `StackBelow sp cap`, producing `ptsToUninit (sp - bytes) bytes ∗ StackBelow (sp - bytes) (cap - bytes)` and `hsp_bound : bytes ≤ sp.toNat`. Call right before stepping prologue `stp x29, x30, [sp, #-N]!` or `sub sp, sp, #N` (and use `stack_frame split` if passing stack slots as `x8` `sret` or out-pointers!). |
| `sym_stack_free` | Rejoins `ptsToUninit (sp0 - N) N` or any **contiguous, gap-free** sequence of `ptsTo .full` (including `writeSlice` / `readSlice` / `List.take`), `ptsToU8`..`ptsToU64`, `CalleeSavedAt`, `ptsToUninit` (auto-dropping `0`-byte fragments), recursively unfolded `@[expose]` stack bundles (up to depth 8), local `let`-bound addresses and symbolic lengths, and abstract scratch invariants accompanied by a local `(h : Scratch ⊢ \|==> ptsToUninit addr len)` hypothesis with `StackBelow (sp0 - N) rem` back into `StackBelow sp0 (rem + N)`. Automatically falls back to **`stack_frame join`** if initial direct assembly fails. |
| `sym_ret` / `sym_ret!` | Steps `RET` (`pc' = rb.x30`), instantiates `∃ₛ rb', ⌜CalleeSavedPreserved rb0 rb'⌝ ∗ regsOwn rb' ∗ StackBelow ... ∗ post`, proves `CalleeSavedPreserved` by `rfl`, and frames spatial resources via `sep_frame` (leaving any unproved pure postconditions as subgoals). `sym_ret!` runs with `carbon.sep.autoCloseResiduals := true` (same-head congruence + bounded `BitVec`/byte-slice closing). |
| `sym_or_left` / `sym_or_right` | Selects the left (`A`) or right (`B`) disjunct of an `A ∨ₛ B` postcondition inside `Reaches`. |
| `sym_split_or` | Case-splits the first `A ∨ₛ B` spatial atom in the `Reaches` precondition (e.g. a `malloc` NULL-or-allocated postcondition!) into two `Reaches` subgoals. |

> **Reducibility rule before `sym_ret`, `sym_pack_post`, `sym_or_left`, `sym_or_right`:** These tactics inspect the `Reaches` postcondition lambda at reducible transparency. If your goal's postcondition is wrapped in a `semireducible` helper `def myPost : BitVec 64 → SepProp`, run `dsimp only [myPost]` first (or mark `myPost` `@[expose, reducible]`).

---

## 3. Chunking Large / SIMD Straight-Line Blocks ([`BlockChunk.lean`](BlockChunk.lean))

Stepping 300–2,000 unrolled instructions (crypto rounds, NTTs, compression, SIMD kernels) in a single `sym_steps` builds deep proof terms and large register expression DAGs. `BlockChunk.lean` isolates each segment inside its own kernel-checked `Reaches.cut_at` sub-derivation and automatically `let`-latches growing non-pointer register expressions across chunk boundaries:

| Exact Tactic Syntax | Options & When to Use |
|---|---|
| `sym_chunk_steps [(chunk := 64, maxChunks := 256, latch := auto)] [to <off>]` | Steps straight-line/SIMD blocks in isolated chunks (`default chunk := 64`, `maxChunks := 256`, `latch := auto \| true \| false` / `always` / `never`), optionally stopping at atom byte offset `<off>`. Supports full [`EvalPureSimdExt`](../BV/EvalPureSimdExt.lean) (`UZP`/`TRN`/`ZIP`, `TBL`/`TBX`, `PMULL`, `AES*`, `SHA*`, `EOR3`/`BCAX`/`XAR`). |
| `sym_chunk_steps <n> [to <off>]` | Shorthand for `sym_chunk_steps (chunk := <n>) [to <off>]` (use `chunk := 8` or `16` on heavy 128-bit XOR/permute rounds). |
| `sym_cuts [<off1>, <off2>, ...] [(latch := ...)]` | Cuts an **`AbiCallOk` or `Reaches`** goal at an explicit list of **strictly-increasing, 4-byte-aligned** atom byte offsets `[0x40, 0x80, 0xc0]`. |
| `sym_block_chunks [<off1>, <off2>, ...] [(latch := ...)]` | Alias for `sym_cuts` on interior `Reaches` goals. |

---

## 4. Invariant Framing & Loop Register Tactics ([`InvFrame.lean`](InvFrame.lean))

| Exact Tactic Syntax | Behavior |
|---|---|
| `sym_open_inv [<Inv> \| [<Inv1>, ...]] [as ⟨x1, ...⟩ \| as [x1, ...]]` | On `AbiCallOk`, first applies `AbiCallOk.of_exact_stack` + `intro rb hsp` and simplifies `AbiSpec` projections; then unfolds the listed invariants **only in the precondition** (leaving the postcondition folded!), hoists all `∃ₛ` binders, and extracts/splits all `⌜φ⌝` pure conjunctions using `as ⟨...⟩` (`_` wildcards supported). |
| `sym_pack_post`<br>`sym_pack_post [w1, ...]`<br>`sym_pack_post <Inv> [[w1, ...]]`<br>`sym_pack_post unfold [<Inv1>, ...] [[w1, ...]]` | Steps `RET` if at `RET`, unfolds listed `<Inv>`s on the RHS postcondition, instantiates RHS `∃ₛ` binders with `[w1, ...]`, cancels spatial atoms via `sep_frame`, and splits/discharges remaining pure postconditions. |
| `sym_frame_keep [[pat1, ...]] [as <frameId>]` | Partitions spatial precondition atoms in $O(n \log n)$, keeping `regsOwn`, persistent context, `StackBelow`, and atoms matching `pat_i` (head constant, local fvar, or subterm), while hiding everything else in `let <frameId> : SepProp := ...` via `Reaches.frame`. |
| `sym_latch_regs [x8, v0, ...] [as [v8, vec0, ...]]` | Replaces the current expressions in the listed GPR/SIMD slots (`x0..x30`, `sp`, `v0..v31`) with fresh variables + `hv : v = <expr>` hypotheses to halt DAG blowup. |
| `sym_generalize_regs <rbId> keeping [sp, x19, x30, ...] [as [hsp, ...]]` | Compresses `regsOwn (MachineRegs.mk ...)` into `regsOwn <rbId>` for a fresh `<rbId> : MachineRegs`, retaining equality hypotheses `<rbId>.reg = <val>` **only** for the `keeping` list (ideal right before applying a loop IH!). |
| `sym_bind_regs [<rbId>]` | Normalizes `regsOwn` and binds `let <rbId> : MachineRegs := MachineRegs.mk ...` (`O(1)`) so assertions can project `<rbId>.x0`, etc. |
| `sym_bupd [as <rcasesPat> \| as [...]]`<br>`sym_bupd <h> [as ...]`<br>`sym_bupd [h1, h2, ...] [as ...]` | Eliminates all top-level `\|==> X` atoms in the precondition (bare form) or applies one or more frame-preserving view-shift lemmas `h : ∀ ..., A ⊢ \|==> B` sequentially inside `Reaches`, `P ⊢ ExecAt`, or `P ⊢ \|==> Q` goals, unpacking exposed `∃ₛ` / `⌜φ⌝` atoms (with optional `as [...]` or `as <rcasesPat>` naming) and leaving unresolved pure premises as subgoals. |

> **`x30` guard (`carbon.symexec.lintX30`, default `true`):** `sym_generalize_regs` and `sym_latch_regs` emit a warning when they generalize away an unspilled `x30` that is still referenced in the `Reaches` postcondition (e.g., `pc' = rb0.x30`). Keep `x30` in `keeping [...]` and carry **`AbiLoopPreserved c.rb0 rb`** (or disable locally with `set_option carbon.symexec.lintX30 false` when `x30` is intentionally dropped, e.g. on diverging/aborting paths).

---

## 5. `@[fn_spec]` Callee Registry ([`FnRegistry.lean`](FnRegistry.lean))

- **`@[fn_spec]` / `@[fn_spec "sym_name"]`**: Registers a theorem concluding `AbiCallOk onExit (pl.symAddr "sym_name") ctx spec` in the persistent `FnRegistry` extension so `sym_call` resolves calls to `"sym_name"` automatically. Prefer generating `@[fn_spec]` wrappers from `<fn>_atom_ok` via `#derive_fn_specs` (see [`../ABI/README.md`](../ABI/README.md)).
- **`#fn_specs` / `#fn_specs "sym_name"`**: Diagnostic command printing registered symbol contracts.
- **`#check_fn_specs [atom1, atom2, ...] [ignoring ["_Unwind_Resume", ...]]`**: Compile-time completeness gate for `Link.lean` — scans all external `.call26`/`.jump26` relocations across the atom list and fails elaboration if any unignored external symbol lacks a registered `@[fn_spec]`.

---

## 6. Copy-Pasteable Proof Templates

### A. Straight-Line Function (with Invariant Unpack & Pack)

```lean
@[expose] def widgetReadHeadSpec (n : Nat) : AbiSpec where
  stackNeed := 0
  pre  := fun rb => WidgetInv rb.x0 n
  post := fun rb rb' => WidgetInv rb.x0 n ∗ ⌜rb'.x0.toNat ≤ n⌝

@[simp] theorem widgetReadHeadSpec_frameX16 (n : Nat) : (widgetReadHeadSpec n).FrameX16 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩
@[simp] theorem widgetReadHeadSpec_frameX30 (n : Nat) : (widgetReadHeadSpec n).FrameX30 :=
  ⟨fun _ _ => rfl, fun _ _ _ => rfl⟩

theorem widget_read_head_atom_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement) (n : Nat) :
    AbiCallOk onExit (pl.atomAddr widgetReadHeadAtom.id)
      (CodeAtomLoaded widgetReadHeadAtom pl) (widgetReadHeadSpec n) := by
  sym_open_inv WidgetInv as ⟨dataPtr, cap, headWord, hpos, hle⟩
  sym_block
  sym_pack_post WidgetInv [dataPtr, cap, headWord]

#derive_fn_specs sym "widget_read_head" from widget_read_head_atom_ok as widget_read_head_sym_ok
```

### B. Caller Function Allocating Stack Slots & Calling `@[fn_spec]` Callee

```lean
theorem widget_caller_atom_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement)
    (hsym : pl.symAddr "widget_make_pair" = pl.atomAddr widgetMakePairAtom.id)
    (hven : pl.veneerAt widgetCallerAtom.id 0x10 = none) :
    AbiCallOk onExit (pl.atomAddr widgetCallerAtom.id)
      (CodeAtomLoaded widgetCallerAtom pl ∗ CodeAtomLoaded widgetMakePairAtom pl)
      widgetCallerSpec := by
  apply AbiCallOk.of_exact_stack
  intro rb0 hsp
  dsimp only [widgetCallerSpec]
  sym_stack_alloc 48
  stack_frame split (rb0.sp - 48#64) [16, 24, 8]   -- [x29/x30 spill, 24B x8 sret slot, 8B local]
  sym_block to 0x10
  sym_call                                          -- Resolves @[fn_spec "widget_make_pair"]!
  sym_block
  stack_frame join (rb0.sp - 48#64)
  sym_stack_free
  sym_ret
```

### C. Branching / Looping Function (`RunCtx` + Explicit `x30` Preservation)

```lean
structure WidgetLoopCtx (onExit : ProcessOutcome → Prop) (pl : LinkPlacement) where
  rb0    : MachineRegs
  endPtr : BitVec 64

private theorem widget_scan_loop {onExit : ProcessOutcome → Prop} {pl : LinkPlacement}
    (c : WidgetLoopCtx onExit pl) (rem : List (BitVec 8)) :
    ∀ (rb : MachineRegs) (curPtr : BitVec 64) (R : SepProp),
      rb.spAligned = true →
      AbiLoopPreserved c.rb0 rb →                   -- Bundles CalleeSavedPreserved + rb.x30 = c.rb0.x30!
      rb.x0 = curPtr →
      rb.x1 = c.endPtr →
      curPtr.toNat + rem.length = c.endPtr.toNat →
      c.endPtr.toNat ≤ 2 ^ 64 →
      Reaches onExit (pl.atomAddr widgetScanAtom.id + 0x0c#64)
        (CodeAtomLoaded widgetScanAtom pl ∗ regsOwn rb ∗ ptsTo curPtr .discarded rem ∗ R)
        (fun pc' => ⌜pc' = c.rb0.x30⌝ ∗
          ∃ₛ rb', ⌜CalleeSavedPreserved c.rb0 rb'⌝ ∗ regsOwn rb' ∗ R) := by
  induction rem with
  | nil =>
    intro rb curPtr R hsp hloop hx0 hx1 hlen _hend
    have heq : curPtr = c.endPtr := BitVec.eq_of_toNat_eq (by omega)
    norm_regs
    sym_branch hbr
    -- Or if concrete/resolved, step exit arm and close with `sym_ret` using `hloop.x30_eq` & `hloop.toCalleeSaved`
    ...
  | cons b rest ih =>
    intro rb curPtr R hsp hloop hx0 hx1 hlen hend
    sep_rw [show ptsTo curPtr .discarded (b :: rest) =
      (ptsTo curPtr .discarded [b] ∗ ptsTo (curPtr + 1#64) .discarded rest) from
      ptsTo_append (by simp; omega)]
    norm_regs
    sym_steps to 0x1c
    sym_branch hdone
    · -- Early-exit branch (`(b == 0#8) = true` -> `beq_iff_eq.mp hdone`):
      ...
    · -- Loop back-edge to `+ 0x0c#64`: generalize registers & apply `ih`!
      sym_generalize_regs rbNext keeping [sp, x19, x20, x21, x22, x23, x24, x25, x26, x27, x28, x29,
        v8, v9, v10, v11, v12, v13, v14, v15, x30, x0, x1]
      refine Reaches.mono_pre (by sep_perm) (ih rbNext (curPtr + 1#64) R ?_ ?_ ?_ ?_ ?_ hend)
      ...
```

### D. Panicking / `abort()` Paths (`SIGABRT` Delivery via `sigMaskOwn`)

Standard C/Rust `abort()` blocks signals (`rt_sigprocmask`), sends `tkill(tid=1, SIGABRT)`, and unblocks `SIGABRT` if needed, terminating the process immediately with `.Signaled 6#7` (`exitCode = 134#64`, `signal = some 6`) without returning to `rb.x30`. Any contract that can invoke `abort()` / `rust_panic` requires:
1. `onExit` permitting `{ exitCode := 134#64, signal := some 6, stdout := ..., stderr := ..., fs := ... }`, and
2. `sigActionsOwn acts ∗ sigMaskOwn mask ∗ sigPendingOwn 0#64` in `pre` with `(acts LINUX_SIGABRT).handler = SIG_DFL` and `(mask &&& SIGABRT_BIT) = 0#64` (seeded at process start by `world_init_with_sigs_of_carve_static` in [`../Process/StaticCarve.lean`](../Process/StaticCarve.lean)).
