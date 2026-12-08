# `ProofLib` (`AtomSep`): Program Logic, Symbolic Execution, & Static ELF Linking

`ProofLib` (**`AtomSep`**, the `ProofLib` that shipped in `v0.70`, organized under Lean namespaces `Carbon.*`) is the untrusted verification library layered over `Arm64.Trusted.ISA` and `Arm64.Trusted.Process`. It provides a sealed Iris-backed separation logic (`SepProp`), relocation-native AArch64 symbolic execution (`Reaches`, `AbiCallOk`, `sym_*`), reflected spatial frame tactics (`sep_*`, `ptsTo_focus`, `stack_frame`), ABI/wire-format representations, and $O(N)$ whole-ELF static carving (`elab_static_carve`).

Trusted `Role::Spec` files (`CaseStudies/<Campaign>/Spec/Top.lean`) never import `ProofLib`; they state whole-process `Arm64.Process.ElfRunsTo` contracts, which untrusted `Proofs/` modules discharge using `ProofLib`.

---

## 1. 5-Minute Agent Quickstart

### Standard Proof Module Header, Imports, & `open` Block

```lean
/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib
-- Optional: add `public import ProofLib.Process` when using `Brk.lean` or `MmapFixed.lean`
-- Optional: add `public meta import ProofLib` when defining custom macros/tactics/elaborators

public section

set_option autoImplicit false

namespace CaseStudies.Widget.Proofs

open Arm64 Arm64.Process Carbon Carbon.ObjLink
-- Optional subsystem opens:
-- open Carbon.ABI.Rust      -- Rust slices, Vec, String, niche Option/Result, sym_br_table
-- open Carbon.Codec.Prost   -- Protobuf/varint slice cursors and decode loop invariants
-- open Carbon.Specs         -- AllocIface, mallocAbiSpec, freeAbiSpec, callocAbiSpec
```

### Which Top-Level `ProofLib` Module to Import

| Import | What It Provides | Included in `ProofLib`? |
|---|---|---:|
| `public import ProofLib` ([`ProofLib.lean`](../ProofLib.lean)) | Umbrella export of `Logic`, `Sep` (including `Sep.SpatialPlanner`), `SymExec`, `ABI`, `BV` (including `BV.Solve`, `BV.SliceSmt`, `BV.LimbSmt`, and dev-only `BV.SmtOracle`), [`Solvers`](Solvers/README.md) (`list_solve`, `list_norm`, `nat_ring`, `nat_divmod`, `cond_norm`, `cond_solve`, `list_sum_solve`, `enc_cursor_solve`), `Object` / [`Core/ObjUnit`](Core/README.md), [`Pure`](Pure/README.md), `Codec`, [`Specs/Allocator`](Specs/README.md), `Process/ElfInit`, `Process/StaticCarve` (and transitive `Process/FastElf`), [`Meta/Compat`](Meta/README.md) | — |
| `public import ProofLib.Pure` ([`Pure.lean`](Pure.lean)) | Lightweight ISA-free pure byte/slice/alignment/ASCII/SIMD/Protobuf library ([`Pure/README.md`](Pure/README.md)) for `Proofs/Pure/` modules without separation logic | **Yes** |
| `public import ProofLib.Solvers` ([`Solvers.lean`](Solvers.lean)) | Standalone ISA-free, Mathlib-free deterministic pure solvers (`list_solve`, `list_norm`, `nat_ring`, `nat_divmod`, `cond_norm`, `cond_solve`, `list_sum_solve`, `enc_cursor_solve`) without pulling in `Logic`/`Sep`/`SymExec`/`BV` ([`Solvers/README.md`](Solvers/README.md)) | **Yes** |
| `public import ProofLib.Process` ([`Process.lean`](Process.lean)) | Adds `SYS_brk` growth/adequacy ([`Process/Brk.lean`](Process/Brk.lean)) and `SYS_madvise` / `MAP_FIXED` anonymous `SYS_mmap` ([`Process/MmapFixed.lean`](Process/MmapFixed.lean)) | **No** |
| `public meta import ProofLib` | Exposes `ProofLib` tactic/command elaborators at meta phase when authoring new `macro`/`elab` helpers under `module` | Meta phase |
| `import ProofLib.TrustedClosure` ([`TrustedClosure.lean`](TrustedClosure.lean)) | Kernel-environment transitive declaration & axiom cone auditor (`#trusted_closure_modules!`) | **No** |
| `import ProofLib.VDec.IR.Tactics` / `ProofLib.VDec.Lift.AbiBridge` ([`VDec/README.md`](VDec/README.md), [`VDec/COOKBOOK.md`](VDec/COOKBOOK.md)) | Opt-in verified decompilation layer (`LowIR`, `FnCert` `decide +kernel` lifter, `ir_*` tactics, and `liftFnAtom_abi_sound`) | **No** |

### Mandatory `module` & `@[expose]` Hygiene Rules

1. **Always use plain `public section` + `set_option autoImplicit false` on `Proofs/*.lean` files.**
   - **NEVER** write file-wide `@[expose] public section` in proof modules: doing so exports every `theorem` proof term into public `.olean` headers instead of `.olean.private`, causing **`15–20 GiB` RSS** in downstream imports.
2. **Attach `@[expose]` ONLY to non-`private` `def` declarations whose bodies callers unfold** (such as `AbiSpec` definitions, spatial context bundles, and small pure helpers; write `@[expose, reducible] def` when typeclass/whnf reducibility is also desired).
   - Omitting `@[expose]` on `def mySpec : AbiSpec` inside `public section` leaves `mySpec.pre`, `mySpec.post`, and `mySpec.stackNeed` opaque in downstream modules (`#derive_fn_specs` emits a warning if an `AbiSpec` head lacks `@[expose]`).
3. **NEVER attach `@[expose]` to `abbrev`, `structure`, `inductive`, or `private def`** — under `-DwarningAsError=true`, Lean rejects redundant or invalid `@[expose]` attributes as hard errors.
4. **NEVER write an inline `match` expression inside an `@[expose] def`** — Lean compiles inline `match` into a `_private` auxiliary `myDef._match_1` that downstream modules cannot unfold. Use `if ... then ... else ...`, `Option.casesOn`, `Bool.casesOn`, or a separate `@[expose]` helper function.

---

## 2. Master Lookup Table: Which Module & Tactic for Which Goal Shape

| Goal Shape or Verification Task | Primary Tactics / Combinators | Subdirectory Guide & Source Modules |
|---|---|---|
| Subroutine contract `AbiCallOk onExit (pl.atomAddr fnAtom.id) ctx spec` | `apply AbiCallOk.of_exact_stack; intro rb0 hsp; dsimp only [mySpec]` or `sym_open_inv` | [`Logic/README.md`](Logic/README.md), [`SymExec/README.md`](SymExec/README.md) |
| Straight-line AArch64 instructions, `ADRP+ADD`, `LDP`/`STP`, LSE atomics | `sym_steps`, `sym_steps!`, `sym_steps to 0x40`, `sym_block`, `sym_block!`, `sym_block to 0x40`, `sym_step`, `sym_stxr`, `norm_regs` | [`SymExec/README.md`](SymExec/README.md) ([`Stepper.lean`](SymExec/Stepper.lean)) |
| Long unrolled straight-line / SIMD / crypto blocks (`200–2,000` insns) | `sym_chunk_steps (chunk := 32)`, `sym_cuts [0x40, 0x80, ...]`, `sym_block_chunks`, `sym_latch_regs` | [`SymExec/README.md`](SymExec/README.md) ([`BlockChunk.lean`](SymExec/BlockChunk.lean)) |
| Conditional branch (`CBZ`, `CBNZ`, `TBZ`, `TBNZ`, `B.cond`) | `sym_branch hbr` (+ `beq_iff_eq` / `bne_iff_ne`) | [`SymExec/README.md`](SymExec/README.md), [`BV/README.md`](BV/README.md) |
| Direct call (`BL`), tail call (`B`), indirect vtable/callback (`BLR`/`BR`) | `sym_call`, `sym_call (callee_sym_ok ...)`, `sym_jump`, `@[fn_spec]`, `#derive_fn_specs`, `#check_fn_specs` | [`SymExec/README.md`](SymExec/README.md), [`ABI/README.md`](ABI/README.md) |
| Subroutine `RET`, `∨ₛ` postcondition selection, or invariant packing | `sym_ret`, `sym_pack_post`, `sym_or_left`, `sym_or_right`, `sym_split_or` | [`SymExec/README.md`](SymExec/README.md) ([`InvFrame.lean`](SymExec/InvFrame.lean)) |
| Loop headers & large spatial frames in `Reaches` | `sym_frame_keep [...] as R`, `sym_generalize_regs rb keeping [...]`, `sym_bind_regs`, `AbiLoopPreserved`, `induction` | [`SymExec/README.md`](SymExec/README.md) ([`InvFrame.lean`](SymExec/InvFrame.lean)), [`Logic/README.md`](Logic/README.md) |
| Spatial permutation `P = Q`, entailment `P ⊢ Q`, framing `?R`, non-syntactic offsets / multi-chunk coalescing, or `\|==>` view-shift | `sep_perm`, `sep_cancel`, `sep_frame`, `sep_frame!`, `sep_rw [...]`, `sep_apply lem`, `sym_bupd`, `reframe_wand_ac` *(automatic `bv-smt --plan-spatial` fallback in `sep_frame`, `sep_frame!`, `ptsTo_focus`, `sym_step`, `sym_call`)* | [`Sep/README.md`](Sep/README.md) ([`Tactics.lean`](Sep/Tactics.lean), [`Focus.lean`](Sep/Focus.lean), [`SpatialPlanner.lean`](Sep/SpatialPlanner.lean)), [`SymExec/README.md`](SymExec/README.md) |
| Struct byte-field windows & `@[irreducible]` byte packers | `ptsTo_focus base off len`, `ptsTo_focus addr len`, `ptsTo_unfocus`, `@[abi_struct_pack]`, `#abi_struct_pack` | [`Sep/README.md`](Sep/README.md) ([`Focus.lean`](Sep/Focus.lean)), [`ABI/README.md`](ABI/README.md) ([`StructPack.lean`](ABI/StructPack.lean)) |
| Element `i` of strided upward/downward array (`PtsToArray`, `PtsToArrayBelow`) | `ptsTo_array_focus i base`, `ptsTo_array_unfocus` | [`Sep/README.md`](Sep/README.md) ([`Array.lean`](Sep/Array.lean)) |
| Prologue/epilogue stack frame, `CalleeSavedAt`, or AAPCS64 `x8` `sret` slots | `sym_stack_alloc N`, `stack_frame split base [s1, s2, ...]`, `stack_frame join`, `sym_stack_free` | [`Sep/README.md`](Sep/README.md) ([`StackFrame.lean`](Sep/StackFrame.lean)), [`ABI/README.md`](ABI/README.md) |
| Rust `&[u8]`, `Vec<u8>`, `String`, niche `Option`/`Result`, `drop_in_place`, jump tables | `RustSliceOwn`, `RustVecOwn`, `NicheOptionOwn`, `NicheResultAt`, `sym_br_table`, `case_br_table` | [`ABI/README.md`](ABI/README.md) ([`RustRepr.lean`](ABI/RustRepr.lean)) |
| General `BitVec` / overflow / mask / shift / SWAR / flag goals | `bv_solve` (default #1, Tiers 0–6 including `bv_smt` by default), `bv_solve_fast` (Tiers 0–4), `bv_kernel`, `bv_bits`, `bv_arith`, `bv_norm`, `bv_disjoint_or`; dev-only `bv_smt_check` / `bv_oracle` | [`BV/README.md`](BV/README.md) ([`Solve.lean`](BV/Solve.lean), [`BvSmt.lean`](BV/BvSmt.lean), [`KernelSat.lean`](BV/KernelSat.lean), [`SmtOracle.lean`](BV/SmtOracle.lean)) |
| Mixed `BitVec`/`UInt*` + `Int`/`Nat` (`List.length`, `Fin.val`, `Min.min`, `Int.natAbs`) + `ite`/`AddWithCarry`/`PState` + EUF congruence, or fast non-Z3 SAT counterexample | Call `bv_smt` directly (skips Tiers 1–5; `proofLib.bv.smtTimeoutMs`, `proofLib.bv.smtMaxConflicts`) | [`BV/README.md`](BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt) ([`BvSmt.lean`](BV/BvSmt.lean)) |
| Pure `List` / `take`/`drop`/`extract`/`++`/`replicate`/`map`/`set`/indexing goals (fast pure-Lean normalizer) | `list_solve`, `list_solve [def1, ...]`, `list_norm`, `@[list_solve_len]` | [`Solvers/README.md`](Solvers/README.md) ([`ListSlice.lean`](Solvers/ListSlice.lean), [`ListSliceLemmas.lean`](Solvers/ListSliceLemmas.lean)) |
| Deep `List (BitVec 8)` read-over-write equalities (`readSlice`/`writeSlice` nesting/stitching/commutation, `leBytes*`/`word*OfBytesLE`, symbolic `[base, base+len)` bounds & mixed `BitVec 64` offsets) | `slice_smt` (`proofLib.slice.timeoutMs`, `proofLib.slice.trace`; also auto-invoked by `sep_frame!` on hard slice residuals) | [`BV/README.md`](BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt) ([`SliceSmt.lean`](BV/SliceSmt.lean)) |
| Mathlib-free `Nat`/`Int` polynomial ring, modular `lhs % m = rhs % m`, radix-`2^k` `div`/`mod`/shift/mask, `Nat.mod_eq_of_lt`, & alignment `e % d = 0` goals | `nat_ring`, `nat_divmod` | [`Solvers/README.md`](Solvers/README.md) ([`NatAlgebra.lean`](Solvers/NatAlgebra.lean), [`NatAlgebraLemmas.lean`](Solvers/NatAlgebraLemmas.lean)) |
| Multi-limb crypto/bignum arithmetic (`MUL`+`UMULH`, `ADDS`+`ADC`/`CINC` carry chains, radix-`2^64`/`2^52`/`2^51`/`2^26` limb sums, Montgomery/Barrett/Solinas reductions mod constant prime `p`) | `limb_smt`, `limb_smt [def1, ...]` (`proofLib.limb.timeoutMs`, `proofLib.limb.trace`) | [`BV/README.md`](BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt) ([`LimbCert.lean`](BV/LimbCert.lean), [`LimbSmt.lean`](BV/LimbSmt.lean)) |
| Hypothesis-aware `ite`/`dite`/`cond` pruning, `Bool`↔`Prop` reflection (`==`/`!=`/`&&`/`decide`), & `Option`/`Except`/`Prod` `do`-block inversion | `cond_norm`, `cond_solve`, `cond_solve!` | [`Solvers/README.md`](Solvers/README.md) ([`CondNorm.lean`](Solvers/CondNorm.lean), [`CondNormLemmas.lean`](Solvers/CondNormLemmas.lean)) |
| Linear `Nat` functionals over `List.sum`, `map`, `filter`, `flatMap`, `take`/`drop`, & `length` (budget / partition bounds) | `list_sum_solve` | [`Solvers/README.md`](Solvers/README.md) ([`ListSum.lean`](Solvers/ListSum.lean), [`ListSumLemmas.lean`](Solvers/ListSumLemmas.lean)) |
| `Specs.Codec.Enc` combinator (`emit`/`check`/`pickCanon`/`capture`/`bind`) intro/inversion/uniqueness & prefix-cursor wire framing (`w₁ ++ r₁ = w₂ ++ r₂`, `take`/`drop`, cursor `>>=`) | `enc_cursor_solve`, `enc_cursor_solve [def1, ...]`, `cursor_solve`, `enc_cursor_norm`, `@[enc_cursor_simp]` | [`Solvers/README.md`](Solvers/README.md) ([`EncCursor.lean`](Solvers/EncCursor.lean), [`EncCursorLemmas.lean`](Solvers/EncCursorLemmas.lean)) |
| Pure evaluators (ALU/SIMD/scalar FP & Int↔FP), `AddWithCarry`/`subPState` flags, `BitVec.setWidth`, `Init` shims | `evalPureInstr?`, `EvalPureFp`, `SimdEval` (`narrowSimdLanes_*`, `zipSimdLanes_*`), `subPState`, `BitVec.toNat_setWidth`, `ite_eq_left`/`ite_eq_right` | [`BV/README.md`](BV/README.md) ([`EvalPureFp.lean`](BV/EvalPureFp.lean)), [`Meta/README.md`](Meta/README.md) ([`Compat.lean`](Meta/Compat.lean)) |
| Relocatable `CodeAtom`/`ObjDataAtom`, sub-atom ranges, placement rebinding, `.rodata` tables | `CodeAtomLoaded`, `CodeAtomRangeLoaded`, `sliceRange_noReloc`, `sliceSubAtom_noReloc`, `slice_atom_bytes%`, `rebindPlSym`, `rebindPlAtom1`, `RODataAtomLoaded`, `GotSlotFrozen`, `withNat` | [`Object/README.md`](Object/README.md), [`Core/README.md`](Core/README.md) ([`ObjUnit.lean`](Core/ObjUnit.lean), [`Object/Types.lean`](Object/Types.lean), [`Object/ElfSlice.lean`](Object/ElfSlice.lean)) |
| Whole-ELF `ElfRunsTo` adequacy, static carving & dead-symbol masking, `brk`, `madvise` / `MAP_FIXED` | `elab_static_carve ... [masking [...]]`, `extract_loaded_ctx`, `extract_writable_init`, `elfRunsTo_oomTrue_of_budgeted` | [`Process/README.md`](Process/README.md) |
| Linux AArch64 `SVC #0` syscalls & excused-stop / divergence (`stopAllowed`, `SepNoStop`) | `ExecAt.step_sys_exit`, `ExecAt.stop_regs`, `Reaches.stop_diverge_loop_here`, `Reaches.step_sys_*_in_ctx` | [`Logic/README.md`](Logic/README.md), [`Core/README.md`](Core/README.md) ([`SyscallDefs.lean`](Core/SyscallDefs.lean), [`SyscallFsDefs.lean`](Core/SyscallFsDefs.lean)) |
| ISA-free pure byte/slice/align/ASCII/SIMD-lane/Protobuf helpers (`Carbon.Pure`) | `readSlice`/`writeSlice`, `leBytes*` ↔ `word*OfBytesLE`, `mapPrefix`/`copyPrefix`/`fillPrefix`, `pageOf_add_lo12Of`, `asciiToUpper`, `lane*`/`simd*`/`sqdmulh*`, `WireType`/`encodeVarint`/`decodeVarint`/`skipField` | [`Pure/README.md`](Pure/README.md) |
| Protobuf / `prost` separation-logic cursors & existential heap allocator (`AllocIface`) | `SliceCursorOwn`, `SliceWindowOwn`, `ProtoDecodeLoopInv`, `AllocIface`, `mallocAbiSpec`, `freeAbiSpec`, `callocAbiSpec` | [`Codec/README.md`](Codec/README.md), [`Specs/README.md`](Specs/README.md) |
| Verified decompilation (`LowIR` SSA proofs lifted to `AbiCallOk`) | `checkFnDecompiled_of_perBlock`, `ir_enter`, `ir_steps`, `ir_bv`, `ir_branch_bv`, `liftFnAtom_abi_sound` | [`VDec/README.md`](VDec/README.md), [`VDec/COOKBOOK.md`](VDec/COOKBOOK.md) ([`Tactics.lean`](VDec/IR/Tactics.lean), [`AbiBridge.lean`](VDec/Lift/AbiBridge.lean)) |

*(See [`Core/README.md`](Core/README.md) for the boundary between the 4 user-facing `Core/` helper modules and the 14 sealed internal `Iris` model modules, which are privately imported inside [`Logic/Core.lean`](Logic/Core.lean) and never imported by user proofs.)*

### Which Solver When?

All five zero-TCB solvers below construct kernel-checked proofs strictly over `[propext, Classical.choice, Quot.sound]` (zero `Lean.ofReduceBool`, zero `bv_decide`):

| Goal Shape | Reach For | Boundary & Details |
|---|---|---|
| Any `BitVec`, AArch64 flag, mask, shift, overflow, alignment, or SWAR goal | **`bv_solve`** *(default #1)* | Runs Tiers 0–6 (incl. `bv_smt` by default); use **`bv_solve_fast`** for Tiers 0–4 only ([`BV/README.md`](BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt)). |
| Mixed `BitVec`/`UInt*` + `Int`/`Nat` (`List.length`, `Fin.val`, `Min.min`, `Int.natAbs`) + `ite`/`cond` + `AddWithCarry`/`PState` + EUF | **`bv_smt`** *(direct)* | Skips Tiers 1–5 heartbeats; also gives fast non-Z3 SAT counterexamples ([`BV/README.md`](BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt)). |
| Reassociated/subtracted offsets (`sp - 64 + 16`), shifted indices (`base + (i <<< 3)`), pointer aliases (`p = base + k`), or multi-chunk `ptsTo`/`ptsToUninit` coalescing | **Automatic spatial planner** *(zero new tactic)* | Fires transparently in `sep_frame`, `sep_frame!`, `ptsTo_focus`, `sym_step`, and `sym_call` when syntactic linear-offset matching misses (`proofLib.sep.useSpatialPlanner`; [`Sep/README.md`](Sep/README.md#automatic-spatial-carving--coalescing-planner-spatialplannerlean)). |
| General `List` / `take`/`drop`/`extract`/`++`/`replicate`/`map`/`set`/indexing vs. deep nested `readSlice`/`writeSlice` + `BitVec 64` offsets | **`list_solve`** vs. **`slice_smt`** | **`list_solve`** ([`Solvers/README.md`](Solvers/README.md)) is a fast pure-Lean normalizer (no subprocess). **`slice_smt`** ([`BV/README.md`](BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt)) handles deep read-over-write stitching/disjointness/commutation/overlap, `leBytes*`/`word*OfBytesLE` splits, and symbolic `[base, base+len)` bounds (also auto-invoked by `sep_frame!`). |
| Pure `Nat`/`Int` polynomial rings & radix-`2^k` `div`/`mod`/alignment vs. multi-limb crypto/bignum arithmetic | **`nat_ring` / `nat_divmod`** vs. **`limb_smt`** | **`nat_ring` / `nat_divmod`** ([`Solvers/README.md`](Solvers/README.md)) handle pure `Nat`/`Int` rings, simple `lhs % m = rhs % m`, shifts/masks, and `e % d = 0`. **`limb_smt` / `limb_smt [def1, ...]`** ([`BV/README.md`](BV/README.md#when-to-reach-for-each-solver-bv_solve-bv_smt-slice_smt-limb_smt)) solves `MUL`+`UMULH`, `ADDS`+`ADC`/`CINC` carry chains, radix-`2^64`/`2^52`/`2^51`/`2^26` limb sums, and Montgomery/Barrett/Solinas reductions mod constant primes `p`. |

---

## 3. Disassembly & Inner-Loop Checking Cheat Sheet

### Searching `ProofLib` & `VerifiedLibraries`

```bash
# Concept / BM25 search across public decls and curated READMEs (synonyms like `wand`, `uninit`, `nonnull` work):
./tools/dev/lean-sig/lean-sig search "wand" ProofLib/
./tools/dev/lean-sig/lean-sig search "rebind codeAtomRealizesSlice" --compact

# Type-shape search (`--from` / `--to` match entailments and CPS `Reaches`; ASCII `!=`, `|-`, `-*` supported):
./tools/dev/lean-sig/lean-sig search --from ptsTo --to ptsToUninit
./tools/dev/lean-sig/lean-sig search --from ptsToUninit --to ptsTo
./tools/dev/lean-sig/lean-sig search --type "ptsTo != 0#64"

# Search curated guides only, or search by exact/substring/regex symbol name (public-first; supports `.md` targets):
./tools/dev/lean-sig/lean-sig search "stack frame" --docs-only
./tools/dev/lean-sig/lean-sig lookup ptsTo_uninit_of_full ProofLib/

# Look up the AtomSep tactic, guide README, and live public lemmas for an AArch64 mnemonic:
./tools/dev/lean-sig/lean-sig rule SUBS
```

### Inspecting Generated Atoms & Disassembly (Never Read `Generated/` Directly)

```bash
# Disassemble a symbol from a generated *Atoms target (prints +0xXX atom offsets and RelocSites):
./tools/dev/lean-sig/lean-sig disasm <AtomsTarget> <sym>

# Look up an atom's exact Lean constant name or signature without reading huge *Atoms.lean files:
./tools/dev/lean-sig/lean-sig lookup <pattern> <Path/To/Generated/TargetAtoms.lean>
```

### Fast Inner-Loop Proof Checking

```bash
# Fast inner-loop check from a theorem onward (2.4x faster than --decl when profiling isn't needed):
./tools/dev/lean-sig/lean-sig check <File.lean> --close-from <thm> --no-build-stale-deps --tail 40

# Isolate and profile a single slow declaration (elaboration vs kernel time + peak RSS):
./tools/dev/lean-sig/lean-sig check <File.lean> --decl <thm> --profile --no-build-stale-deps --tail 40

# Multi-file proof chains in a shared worktree using a private .olean overlay directory:
export OV="/path/to/scratch/worker/ov"
./tools/dev/lean-sig/lean-sig check --overlay "$OV" --close-from <thm> --tail 60 <File.lean>
./tools/dev/lean-sig/lean-sig check --emit-olean --overlay "$OV" --tail 60 <Upstream.lean>
```

**Mandatory CLI Guardrails:**
- **NEVER** pipe `lean-sig` or `lake build` into `| head` or `| tail` (masks non-zero exit codes); always pass `--tail <N>` directly to `lean-sig`.
- **NEVER** set `LEAN_NUM_THREADS=32` on single-file `lean-sig check` calls (causes severe thread contention; leave default `≤ 4`).
- **NEVER** run `lean-sig check --emit-olean` without `--overlay "$OV"` inside standalone packages with `srcDir := "../.."` (writes unbacked `.olean` paths or collides with `.lake` locks).
- **NEVER** run `lake env lean` / `lake lean` directly on proof files.

---

## 4. 12 High-Frequency Pitfalls & Instant Fixes

| # | Pitfall / Symptom | Root Cause | Instant Fix |
|---:|---|---|---|
| **1** | `dsimp only` hangs for `60s+` or hits `maxHeartbeats` on `Reaches` / `AbiCallOk` | Bare `dsimp only` (with no `[...]`) unfolds **all** `@[expose]` definitions—including `CodeAtomLoaded`'s entire instruction byte list! | **Never** write bare `dsimp only`. Write `dsimp only [mySpec]` to unfold specific defs, or `dsimp only []` to zeta-reduce `let` bindings only. |
| **2** | `by ac_rfl` takes `2s+` per call or times out in `whnf` on `SepProp` | `ac_rfl` runs default-transparency `isDefEq`, unfolding `Nat.succ` chains on symbolic offsets (`2.07s` vs `0.05s`). | Always use **`by sep_perm`** for `SepProp` AC equalities and entailments (`40x` faster, safe open-term normalization). |
| **3** | `Invalid field 'nzcv'` / `'pc'` / `'v0'` on `rb : MachineRegs`, or giant goals after `cases rb` | Flags live at **`rb.pstate`** (`Arm64.PState`), SIMD registers live at **`rb.simd.v0`..`rb.simd.v31`**, and **`pc` is an external argument** of `Reaches onExit pc` (not in `MachineRegs`). `cases rb` explodes 36 fields. | Project `rb.pstate` and `rb.simd.v0`; use `norm_regs`, `sym_bind_regs`, `sym_latch_regs`, or `MachineRegs.eta_eq` instead of `cases rb`. |
| **4** | `sym_branch hbr` gives `==` instead of `=`, OR next `·` bullet fails with `No goals to be solved` | (a) Branch conditions simplify to boolean `(rb.x0 == 0#64) = true/false` (`!=`). (b) When a branch condition reduces to closed `true` or `false`, `sym_branch` **silently prunes the dead branch**, leaving **1 goal** instead of 2! | Convert `hbr` with `beq_iff_eq` / `bne_iff_ne` (or `decide_eq_true_eq`). On concrete-input calls where one branch is dead, do not write a second `·` bullet. |
| **5** | Loop or cut helper fails at `sym_ret` with `pc' = rb0.x30` unprovable, or `CalleeSavedPreserved.mk` fails with `12 vs 20 fields` | **`CalleeSavedPreserved` has 20 fields (`x19..x29`, `sp`, low-64 `d8..d15`) and deliberately EXCLUDES `x30` (`LR`)!** | Use **`AbiLoopPreserved rb0 rb`** (extends `CalleeSavedPreserved` with `x30_eq`) or carry spilled stack `x30` explicitly across loop invariants and mid-function `Reaches` helpers; heed `carbon.symexec.lintX30` warnings in `sym_generalize_regs`/`sym_latch_regs`, and compose via `.refl` / `.trans`. |
| **6** | `sep_rw [h]` fails on `h : a + 8#64 = b`, OR `rw [ptsTo_append]` corrupts the postcondition | `sep_rw` accepts **only** `SepProp` `=` / `⊢` / `\|==>` lemmas (never pure `BitVec` `=`). Plain `rw` on `Reaches` rewrites matching terms in **both** `pre` and `post`! | Use `sep_rw` for spatial rewrites in `pre`; for pure address rewrites in `pre` only, rewrite via `conv` on `pre` or `ptsTo_focus` / `sep_perm` (which normalizes linear offsets automatically). |
| **7** | `sep_perm: could not derive RHS from LHS` when RHS contains `regsOwn ?m` | `sep_perm`'s internal matcher rejects unassigned metavariables inside atom arguments (`allowMVar := false`), though it supports a trailing `LHS = target ∗ ?R` frame MVar. | Instantiate inner metavariables (`regsOwn rb`) first, or use **`sep_frame`** when framing spatial entailments with `?frame` holes. |
| **8** | `sym_step` or `sym_call` slows to `30s+` or hits `whnf` timeout when `(rb.x1 + 0xf318#64).toNat` is in context | `omega` side-condition discharge scans local `.toNat` hypotheses and reduces `(0xf318#64).toNat` into `62,232` unary `Nat.succ` constructors on **every** step. | Never keep unreduced `(x + K#64).toNat` hypotheses across `sym_steps`/`sym_call`; state bounds in `Nat` (`x.toNat + 62232`) or introduce `.toNat` facts right where consumed. |
| **9** | `simp` / `sym_step` hits `maxHeartbeats` on a 15-field C/Rust struct byte packer `packWidget` | Leaving a multi-field `leBytes64 a ++ leBytes64 b ++ ...` packer transparent causes `simp`'s `DiscrTree` to WHNF-expand 20-way `++` trees inside `List.length`. | Attach **`@[abi_struct_pack]`** (or run `#abi_struct_pack packWidget` from [`ABI/StructPack.lean`](ABI/StructPack.lean)) to automatically generate `@[simp]` `<name>_length`, `<name>_readSlice_<off>`, and `<name>_writeSlice_<off>` lemmas and mark the packer `@[irreducible]`. |
| **10** | `sym_ret`, `sym_pack_post`, or `sym_or_left` fails to recognize `post` | Those tactics inspect `post` at reducible transparency and will not unfold a `semireducible` helper `def myExitPost : BitVec 64 → SepProp`. | Run `dsimp only [myExitPost]` before `sym_ret`/`sym_pack_post`/`sym_or_*`, or mark short continuation aliases `@[expose, reducible]`. |
| **11** | `sym_call` fails on `.call26`/`.jump26` veneer side goal, OR `Application type mismatch` passing `undefWeak = false` | Direct `BL` / tail `B` relocations require `pl.veneerAt callerAtom.id 0xXX = none` in scope. Conversely, non-weak `.sym "foo" false` reduces `pl.isUndefWeakTarget ... = false` to `false = false` by `rfl`! | Bundle `veneerAt ... = none` fields into a per-module `*Placement pl` `Prop` structure; pass **zero** `undefWeak` hypotheses for non-weak `.sym name false` calls. |
| **12** | `15+ GiB` RSS / `maxRecDepth` certifying multi-KiB `.rodata` tables with `by decide` | Naive `decide` / unary `Nat` list indexing builds millions of kernel WHNF thunks on `8–32 KiB` `.rodata` lookup tables. | Guard intermediate offsets/indices with `Carbon.Process.withNat` + `Nat.beq` / `Nat.blt` (see [`Object/README.md`](Object/README.md#4-certifying-large-rodata-lookup-tables-in-low-rss)). |
