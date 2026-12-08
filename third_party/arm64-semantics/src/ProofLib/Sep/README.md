# `ProofLib/Sep`: Spatial Permutations, Sub-Slice Zippers, Arrays, & Stack Frames

`ProofLib/Sep/` provides reflected, $O(n \log n)$ separation-logic automation over `Carbon.SepProp` (`namespace Carbon`), completely replacing manual associativity/commutativity chains and byte-slice arithmetic:
- [`Tree.lean`](Tree.lean): balanced binary `SepTree` reflection, $O(\log n)$ leaf pull/insertion, and two-tier `AtomIndex` pre-filtering.
- [`Tactics.lean`](Tactics.lean): `sep_perm`, `sep_cancel`, `sep_frame`, `sep_frame!`, `sep_rw`, and `sep_apply`.
- [`SpatialPlanner.lean`](SpatialPlanner.lean): automatic Rust-backed spatial-carving and multi-chunk coalescing planner (`bv-smt --plan-spatial`) invoked transparently by `sep_frame`, `sep_frame!`, `ptsTo_focus`, `sym_step`, and `sym_call`.
- [`Focus.lean`](Focus.lean): `ptsTo_focus`, `ptsTo_unfocus`, and `reframe_wand_ac`.
- [`Array.lean`](Array.lean): upward/downward strided arrays (`PtsToArray`, `PtsToArrayBelow`) and `ptsTo_array_focus` / `ptsTo_array_unfocus`.
- [`StackFrame.lean`](StackFrame.lean): `CalleeSavedAt`, `stack_frame split`, and `stack_frame join`.

---

## 1. Core Spatial Tactics ([`Tactics.lean`](Tactics.lean))

All five tactics reflect `∗`-trees into balanced binary `Carbon.SepTree` spines using two-tier `(family, rigidKey)` indexing and safe open-term comparison (`isDefEqOpenSafe`, linear `BitVec 64` offset fast-rejection and normalization, automatic `ptsToU8`..`ptsToU128` ↔ `ptsTo` canonicalization, sub-slice carving, and `[SepPersistent]` duplication).

| Exact Tactic Syntax | Supported Goals | Behavior & Key Rules |
|---|---|---|
| `sep_perm` | `P = Q`, `P ⊢ Q`, `P = target ∗ ?R` | Closes associative/commutative permutations in `~0.05s` (dropping affine extras and duplicating `[SepPersistent]` atoms in `⊢` mode, or synthesizing a trailing `?R` frame MVar). **NEVER use `by ac_rfl` on `SepProp`!** (`ac_rfl` is `40x` slower and unfolds symbolic `Nat.succ` offsets at default transparency.) |
| `sep_cancel` | `P ⊢ Q`, `P ⊢ \|==> Q` | Cancels matching spatial atoms (including sub-slice carving on `ptsTo` / `ptsToUninit`), leaving only unmatched residuals (or closing the goal when empty). |
| `sep_frame` / `sep_frame!` | `P ⊢ Q`, `P ⊢ \|==> Q` | Cancels matching spatial atoms (automatically invoking [`SpatialPlanner.lean`](SpatialPlanner.lean) when syntactic offset matching misses), instantiates any `?frame` metavariables on the RHS with the remaining LHS spatial residual, extracts pure `⌜φ⌝` facts, and discharges linear arithmetic (`omega`) side obligations. `sep_frame!` (or `set_option carbon.sep.autoCloseResiduals true`) additionally enables bounded `BitVec` / `readSlice` / `writeSlice` side-obligation closing (with `slice_smt` fallback on hard byte-slice equalities) and same-head congruence matching on remaining equal-head spatial atoms. |
| `sep_rw [h1, ← h2, ...]` | `Reaches`, `ReachesAt`, `P ⊢ Q`, `P = Q` | Rewrites **only** inside the spatial precondition (or `⊢`/`=` target) using **`SepProp` equalities (`A = B`), entailments (`A ⊢ B`), or basic updates (`A ⊢ \|==> B`)**. Automatically pulls scattered multi-atom patterns `A` together via `pullAtomsToFront` and duplicates `[SepPersistent]` hypotheses. |
| `sep_apply <lem>` | `Reaches`, `P ⊢ Q`, `P ⊢ \|==> Q` | Applies a `SepProp` lemma `<lem>` (concluding `A ⊢ B` or `A ⊢ \|==> B`) directly against matching atoms in the current spatial precondition, returning any unproved pure premises of `<lem>` as clean subgoals. |

### Automatic Spatial-Carving & Coalescing Planner ([`SpatialPlanner.lean`](SpatialPlanner.lean))

**Zero new tactic to memorize.** Whenever syntactic linear-offset matching misses, `sep_frame`, `sep_frame!`, `ptsTo_focus`, `sym_step`, and `sym_call` automatically fall back to `bv-smt --plan-spatial` and replay the returned plan into a kernel-checked Lean proof term (`[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`):

- **Non-syntactic offsets & aliases**: reassociated or subtracted offsets (`sp - 64 + 16`), shifted indices (`base + (i <<< 3)`), local pointer aliases (`h : p = base + k`), and symbolic offsets.
- **Multi-chunk coalescing & carving**: automatically merges contiguous `ptsTo` or `ptsToUninit` fragments before carving out the requested sub-slice.
- **Byte-slice residuals (`sep_frame!`)**: `sep_frame!` additionally falls back to [`slice_smt`](../BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt) on hard `readSlice`/`writeSlice` side equalities.
- **Full zero-TCB solver decision table**: See [**Which Solver When?**](../README.md#which-solver-when) (and [`../BV/README.md`](../BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt) / [`../Solvers/README.md`](../Solvers/README.md)) for choosing between this automatic spatial planner, `bv_solve` / `bv_smt`, `list_solve` vs. `slice_smt`, and `nat_ring` / `nat_divmod` vs. `limb_smt`.
- **Options**:
  - `set_option proofLib.sep.useSpatialPlanner true` *(default `true` — toggle automatic planner fallback)*
  - `set_option proofLib.sep.spatialTimeoutMs 1000` *(default `1000` ms wall-clock cap)*
  - `set_option proofLib.sep.spatialTrace false` *(default `false` — log requests, plans, and proof replay traces)*

### Three High-Frequency `sep_*` Pitfalls & Fixes

1. **`sep_perm` rejects unassigned metavariables inside atom arguments (`regsOwn ?m`):**
   - `sep_perm` supports a trailing frame MVar (`LHS = A ∗ ?R`), **not** inner argument MVars (`allowMVar := false`). Unify `?m` first or use `sep_frame` on entailments.
2. **`sep_rw` accepts `SepProp` lemmas ONLY — never pure `BitVec` / `Nat` equalities:**
   - Passing `h : ptr + 24#64 = slotAddr` to `sep_rw [h]` fails because `h` is a pure `BitVec 64` equality, not `SepProp` `=` / `⊢` / `|==>`. Notice `sep_perm`, `sep_cancel`, and `ptsTo_focus` already normalize linear pointer offsets `(base + c1) + c2`; when you genuinely need a pure rewrite in `Reaches` without touching `post`, use `conv` on the precondition or rewrite the pure subterm before assembling `Reaches`.
3. **Never run plain `rw [ptsTo_append]` on a `Reaches` goal:**
   - Standard Lean `rw` rewrites **both** `pre` and `post` in `Reaches onExit pc pre post`, corrupting folded postconditions. Always use `sep_rw [ptsTo_append ...]`!
4. **Inline `|==>` view-shifts inside `Reaches`:**
   - Use **`sym_bupd`** (e.g., `sym_bupd (ptsTo_uninit_of_full addr bs)`, `sym_bupd [h1, h2] as ⟨...⟩`, or bare `sym_bupd` to eliminate existing `|==> X` atoms; see [`../SymExec/README.md`](../SymExec/README.md)) or `sep_apply (ptsTo_persist addr dq bs)` — both absorb `|==>` into `Reaches` automatically.

---

## 2. Struct Field Zippers & Magic-Wand Framing ([`Focus.lean`](Focus.lean))

Instead of manually splitting `ptsTo base dq fullBs` with `List.take`/`List.drop` and `ptsTo_append`, carve out an active field window with `ptsTo_focus` and write it back with `ptsTo_unfocus`:

| Exact Tactic Syntax | Behavior |
|---|---|
| `ptsTo_focus <base> <off> <len>` | Carves `<len> : Nat` bytes at byte offset `<off> : Nat` out of `ptsTo <base> dq fullBs`, producing `ptsTo (<base> + BitVec.ofNat 64 <off>) dq <slice> ∗ PtsToFocusedRest <base> dq fullBs <off> <len>` and simplifying `Carbon.Pure.readSlice` on `++` spines (`leBytes16/32/64/128`, `List.replicate`) in place. |
| `ptsTo_focus <addr> <len>` | 2-argument form: automatically finds the enclosing `ptsTo base dq fullBs` atom at a linear offset from `<addr>` and focuses `[addr, addr + len)`. |
| `ptsTo_unfocus [<base>]` | Recombines `ptsTo (base + off) dq patchBs ∗ PtsToFocusedRest base dq fullBs off len` back into `ptsTo base dq <updatedBs>`, simplifying `Carbon.Pure.writeSlice` across `++` field spines in place. Pass `<base>` when multiple zippers are open simultaneously. |
| `reframe_wand_ac [<wandTerm>]` | Eliminates a magic wand `(A -∗ B)` (either already present in the spatial context or supplied as `<wandTerm>`) by AC-cancelling `A` from the spatial precondition and inserting `B`. |

### Multi-Field Struct Byte Packers: Always Mark `@[irreducible]`

For structs with `8+` fields (`packWidgetState : WidgetState → List (BitVec 8)` defined as a `15`-way `leBytes64 ... ++ ...` chain), attach **`@[abi_struct_pack]`** (or run `#abi_struct_pack packWidgetState` from [`../ABI/StructPack.lean`](../ABI/StructPack.lean); see [`../ABI/README.md`](../ABI/README.md)). It automatically proves and registers `@[simp]` lemmas for:
1. `(packWidgetState s).length = <constSize>` (`<name>_length`),
2. `Carbon.Pure.readSlice (packWidgetState s) <off> <len> = leBytes64 s.<field>` (`<name>_readSlice_<off>`), and
3. `Carbon.Pure.writeSlice (packWidgetState s) <off> (leBytes64 v) = packWidgetState { s with <field> := v }` (`<name>_writeSlice_<off>`),

and marks `packWidgetState` **`@[irreducible]`**. Leaving wide byte packers transparent causes `simp`'s discrimination tree to WHNF-expand the entire `++` spine whenever matching `List.length`, triggering `maxHeartbeats` timeouts.

---

## 3. Upward & Downward Strided Arrays ([`Array.lean`](Array.lean))

`Array.lean` supports both standard upward arrays (`base + stride * i`) and downward-growing bucket tables (`topPtr - stride * (i + 1)`):

### Array Predicates (`namespace Carbon`)

| Predicate | Element Address for `0 ≤ i < xs.length` | Element Encoding |
|---|---|---|
| `PtsToArray base dq stride encode xs` | `base + BitVec.ofNat 64 (stride * i)` | `encode (xs[i])` (`stride` bytes) |
| `PtsToArrayBelow topPtr dq stride encode xs` | `topPtr - BitVec.ofNat 64 (stride * (i + 1))` | `encode (xs[i])` (`stride` bytes) |
| `PtsToArrayAt addrOf dq encode xs` | `addrOf i` | `encode (xs[i])` |
| `PtsToU64Array` / `PtsToU64ArrayBelow` | `stride = 8` | `Arm64.leBytes64` (`BitVec 64`) |
| `PtsToQ128Array` / `PtsToQ128ArrayBelow` | `stride = 16` | `Arm64.leBytes128` (`BitVec 128`) |
| `PtsToU64PairArray` / `PtsToU64PairArrayBelow` | `stride = 16` | `encodeU64Pair` (`BitVec 64 × BitVec 64`) |

*(Convert raw `ptsTo` `List.flatMap` slices into `PtsToArray` / `PtsToArrayBelow` via `ptsTo_flatMap_eq_PtsToArray` and `ptsTo_flatMap_reverse_eq_PtsToArrayBelow`; reclaim exclusive arrays via `PtsToArray_to_ptsToUninit` and `PtsToArrayBelow_to_ptsToUninit`.)*

### Array Focus Tactics

```lean
ptsTo_array_focus <i> [<baseOrTop>]   -- Extracts `ptsTo slotAddr dq (encode xs[i]) ∗ PtsToArrayHole ... xs i`
                                      -- (auto-proves `i < xs.length` via `omega` or opens a bound subgoal)
sym_steps                             -- Read or mutate `slotAddr`!
ptsTo_array_unfocus [<baseOrTop>]     -- Recombines into `PtsToArray ... xs` (if read-only/unchanged)
                                      -- or `PtsToArray ... (xs.set i v')` (auto-inverting `leBytes64`, `leBytes128`, `encodeU64Pair`!)
```

> **Note:** `ptsTo_array_focus` operates on `PtsToArray*` predicates, **not** raw `ptsTo addr dq bs` byte lists (use `ptsTo_focus` for raw `ptsTo` slices, or rewrite `ptsTo` into `PtsToArray` with `ptsTo_flatMap_eq_PtsToArray` first).

---

## 4. Stack-Slot Splitting, `CalleeSavedAt`, & Epilogue Joining ([`StackFrame.lean`](StackFrame.lean))

When a function allocates a stack frame (`sym_stack_alloc N`) containing spilled callee-saved registers alongside stack-allocated buffers (such as AAPCS64 `x8` `sret` buffers or C/Rust out-pointers `&mut out`), split the frame on entry and rejoin all slots before `sym_stack_free`:

| Declaration / Tactic | Behavior |
|---|---|
| `CalleeSavedAt base [x29, x30, x19, x20]` | Contiguous 8-byte spilled register slots starting at `base` (`CalleeSavedAt_nil`, `_singleton`, `_pair`, `_cons`, `_append`, `CalleeSavedAt_to_ptsToUninit`). Steps directly under prologue `STP` and epilogue `LDP`! |
| `stack_frame split <base> [<sz1>, <sz2>, ...]` | Splits `ptsToUninit <base> total` into `ptsToUninit <base> sz1 ∗ ptsToUninit (<base> + sz1) sz2 ∗ ...` (plus any remaining tail `total - sum` when `sum < total`). Works in `Reaches`, `⊢`, and `=` goals. |
| `stack_frame join [<base>]` | Finds all contiguous initialized (`ptsTo _ .full _`, `ptsToU8`..`ptsToU128`, `CalleeSavedAt`, `CalleeSavedSlots`) and uninitialized (`ptsToUninit`) slots starting at `<base>` (or auto-detected `sp - N`), converts initialized `.full` slots to `ptsToUninit` via `\|==>`, and merges everything into a single `ptsToUninit <base> totalBytes` ready for `sym_stack_free`! *(Note: `sym_stack_free` also recursively unfolds `@[expose]` stack bundles up to depth 8, consumes `CalleeSavedAt`, resolves local `let` addresses and symbolic lengths, and automatically falls back to `stack_frame join`.)* |

```lean
-- Canonical prologue -> sret/out-ptr call -> epilogue stack pattern:
sym_stack_alloc 64
stack_frame split (rb0.sp - 64#64) [32, 24, 8]   -- 32B spills, 24B sret at sp-32, 8B out-ptr at sp-8
sym_block to 0x18
sym_call
sym_block
stack_frame join (rb0.sp - 64#64)                -- Absorbs partial/full writes back into ptsToUninit (sp-64) 64!
sym_stack_free
sym_ret
```
