# `ProofLib/BV`: Pure Instruction Evaluators, `NZCV` Flags, & `BitVec` Automation

`ProofLib/BV/` (`namespace Carbon`, `ProofLib.BV.KernelSat`, `ProofLib.BV.SliceSmt`, `ProofLib.BV.LimbCert`, `ProofLib.BV.LimbSmt`) contains the reflection-friendly pure evaluators, `BitVec` / `PState` lemmas, tiered zero-TCB `BitVec`, byte-slice, and multi-limb arithmetic automation (`bv_solve`, `bv_smt`, `slice_smt`, `limb_smt`, `bv_kernel`, `bv_bits`, `bv_arith`, `bv_norm`), and development-only Z3 validation (`bv_smt_check`, `bv_oracle`) that power [`SymExec/`](../SymExec/README.md) without touching `Iris` or `State` heaps, alongside standard-library compatibility shims in [`../Meta/Compat.lean`](../Meta/Compat.lean).

---

## 1. Module Overview (`ProofLib/BV/*`)

| Module | Primary Definitions & Theorems | Purpose |
|---|---|---|
| [`Regs.lean`](Regs.lean) | `SimdRegs` (`v0..v31`), `MachineRegs` (`x0..x30`, `sp`, `pstate`, `fpsr`, `simd`), `spAligned`, `CalleeSavedPreserved` (`.refl`, `.trans`) | Flat $O(1)$-projection architectural register bank (`MachineRegs.ofState`, `applyToState`, `eta_eq`). |
| [`Flags.lean`](Flags.lean) | `AddWithCarry`, `subPState`, `addPState`, `logicalPState`, `ConditionHolds` `@[simp]` bridges | Symbolic `NZCV` flag carriers that simplify cleanly at `B.cond` without premature `~~~y` bit-inversion. |
| [`Norm.lean`](Norm.lean) | `@[bv_norm]`, width-cast bridges, `AddWithCarry` flag reductions, power-of-2 mask ↔ `mod`/`div` bridges, Hacker's Delight & widening-multiply lemmas, concrete-mask simprocs | Curated width-parametric domain normalizer for `bv_norm` and `bv_solve` (zero extra axioms; avoids unary `Nat` WHNF). |
| [`BitExt.lean`](BitExt.lean) | `bv_bits`, `bv_disjoint_or`, `bvMaskGetLsbDSimproc` | Registers core `Norm` rules into `@[bv_norm]`, provides width-independent bitwise extensionality (`BitVec.eq_of_getLsbD_eq`) + finite small-width `decide +kernel`, and rewrites provably bit-disjoint `a \|\|\| b` to `a + b`. |
| [`KernelSat.lean`](KernelSat.lean) | `bv_kernel`, `bv_kernel_raw` | Direct proof-term AIG bitblaster + CaDiCaL trimmed-LRAT CPS kernel reconstructor for hard fixed-width `BitVec`/`Bool`/`Prop` goals (zero `Kernel.whnf` reflection, zero `Lean.ofReduceBool`; strictly `[propext, Classical.choice, Quot.sound]`). |
| [`CertCheck.lean`](CertCheck.lean) & [`BitSliceCert.lean`](BitSliceCert.lean) | `checkFarkas_sound`, `checkModLin_sound`, `checkKbDisjoint_or_eq_add`, `checkBitwiseEq_sound`, `checkSliceEq_sound` | Verified `O(log N)`-depth small-scale reflective leaf checkers tuned for Lean's `Kernel.whnf` evaluator (strictly `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`). |
| [`BvSmt.lean`](BvSmt.lean), [`BvSmtLeaves.lean`](BvSmtLeaves.lean), [`BvSmtEncode.lean`](BvSmtEncode.lean), & [`BvSmtLemmas.lean`](BvSmtLemmas.lean) | `bv_smt`, `bvSmtGoal`, `proofLib.bv.smtPath`, `proofLib.bv.smtTrace`, `proofLib.bv.smtTimeoutMs`, `proofLib.bv.smtMaxConflicts` | Proof-producing custom `QF_UFBVLIA` solver (`tools/bv-smt`) + hybrid zero-TCB Lean proof reconstructor (direct CPS `Expr.letE` RUP/EUF DAG + reflective leaf checkers + `bv_kernel` fallback for nonlinear SWAR leaves). |
| [`SliceSmt.lean`](SliceSmt.lean) | `slice_smt`, `proofLib.slice.timeoutMs`, `proofLib.slice.trace` | Proof-producing byte-slice theory solver (`bv-smt --solve-slice`) that replays `SliceProof` trees into kernel-checked Lean proofs over `readSlice`/`writeSlice`, `List.take`/`drop`/`++`, `leBytes*`/`word*OfBytesLE`, and symbolic `Nat`/`BitVec 64` bounds (strictly `[propext, Classical.choice, Quot.sound]`). |
| [`LimbCert.lean`](LimbCert.lean) | `PExpr`, `VarEnv`, `checkLimbCert`, `checkLimbCert_sound`, `checkLimbCert_eq`, `checkLimbCert_emod`, `checkLimbCert_nat_eq`, `checkLimbCert_nat_mod`, `checkLimbCert_bv_eq` | Zero-TCB structurally recursive multivariate `Int` polynomial normalizer and ideal-membership / cofactor certificate checker tuned for `Kernel.whnf` (strictly `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`), plus `BitVec`/`AddWithCarry`/widening-product `Int` bridge lemmas. |
| [`LimbSmt.lean`](LimbSmt.lean) | `limb_smt`, `limb_smt [def1, ...]`, `proofLib.limb.timeoutMs`, `proofLib.limb.trace` | Proof-producing multi-limb arithmetic tactic combining a Rust quotient-polynomial & carry-witness finder with [`LimbCert.lean`](LimbCert.lean)'s `Kernel.whnf` ring checker for `MUL`+`UMULH` widening products, `ADDS`+`ADC`/`CINC` carry chains, radix-`2^64`/`2^52`/`2^51`/`2^26` limb sums, and Montgomery/Barrett/Solinas reductions modulo constant primes `p`. |
| [`Solve.lean`](Solve.lean) | `bv_solve`, `bv_solve_fast`, `bv_norm`, `bv_arith`, `proofLib.bv.trace`, `proofLib.bv.useKernelSat`, `proofLib.bv.useSmt` | Tiered zero-TCB kernel `BitVec` solver (Tiers 0–4 pure Lean + Tier 5 `bv_kernel` + Tier 6 `bv_smt` enabled by default via `proofLib.bv.useSmt := true`) with per-tier heartbeat caps. |
| [`SmtOracle.lean`](SmtOracle.lean) | `bv_smt_check`, `bv_oracle`, `carbon.bvOracle.timeout`, `carbon.bvOracle.z3Path` | **Dev-only** off-critical-path Z3/SMT validator with concrete Lean hex/decimal counterexamples and JSON obligation extraction (`sorryAx`; **banned in CI** outside `SmtOracle.lean` and `Testing/` by `repo-lints`). |
| [`Decode.lean`](Decode.lean) & [`RelocWords.lean`](RelocWords.lean) | Symbolic `Arm64.decode` & `evalPureInstr?` lemmas for `adrpWord`, `adrWord`, `lo12Word`, `ldrToAddWord`, `branchWord`, `imm19Word`, `tstbr14Word` | Enables symbolic stepping across relocated instruction words over abstract `pl : LinkPlacement`. |
| [`EvalPure.lean`](EvalPure.lean) | `evalPureInstr?`, `evalPureInstr?_sound`, `evalCondComparePure` | Total pure evaluator for scalar ALU, symbolic-flag `CCMP`/`CCMN`, shifts, bitfields (`UBFM`/`SBFM`/`EXTR`), `CRC32`, `CLZ`/`CLS`/`RBIT`/`REV*`, scalar FP & Int↔FP (via `EvalPureFp.lean`), and core AdvSIMD instructions (`ADD`/`SUB`, `MUL`/`MLA`/`MLS`, `SQDMULH`/`SQRDMULH`, `XTN`/`XTN2`, `SHRN`/`SHRN2`, `USRA`/`SSRA`, `SSHR`/`USHR`, `BSL`/`BIT`/`BIF`, `EOR`/`AND`/`ORR`). |
| [`EvalPureFp.lean`](EvalPureFp.lean) | `evalFpDataProc1Pure?`, `evalFpDataProc2Pure?`, `evalFpDataProc3Pure?`, `evalFpCondComparePure?`, `evalFpCondSelectPure?`, `evalFpFixedConvPure?`, `evalFmovGprVecConvPure?` | Pure single/double scalar FP and Int↔FP evaluators wired into `evalPureInstr?`: `.fpDataProc1` (`FMOV`/`FCVT`/`FABS`/`FNEG`/`FSQRT`/`FRINT*`), `.fpDataProc2` (`FMUL`/`FDIV`/`FADD`/`FSUB`/`FMAX*`/`FMIN*`/`FNMUL`), `.fpDataProc3` (`FMADD`/`FMSUB`/`FNMADD`/`FNMSUB`), `.fpCondCompare` (`FCCMP`/`FCCMPE`), `.fpCondSelect` (`FCSEL`), `.fpFixedConv` (fixed-point `FCVTZ{S,U}`/`{S,U}CVTF`), and `.fmovGprVec` integer↔FP conversions (`FCVT{N,P,M,Z,A}{S,U}`/`{S,U}CVTF`). |
| [`SimdEval.lean`](SimdEval.lean) | `zipSimdLanes_*`, `mapSimdLanes_*`, `narrowSimdLanes_*`, `evalSimdThreeSamePure?_sqdmulh_*` | `@[simp]` bridges reducing trusted `Arm64.zipSimdLanes` / `mapSimdLanes` / `narrowSimdLanes` directly to lane-algebraic `Carbon.Pure` combinators (`simdXtn*`, `simdShrn*`, `simdUsra*`, `simdSshr*`, `simdMul*`, `simdSqdmulh*`, `simdSqrdmulh*`) in [`../Pure/SimdLanes.lean`](../Pure/SimdLanes.lean). |
| [`EvalPureSimdExt.lean`](EvalPureSimdExt.lean) | `evalSimdPermutePure?`, `evalSimdThreeDiffPure?`, `evalSimdTblPure?`, `evalSimdPmullPure?`, `evalFpComparePure?`, `evalSimdFabdScalarPure?`, `evalSimdFmulElem2sPure?`, `evalAesPure?`, `evalCryptoSha*Pure?` | Extended pure evaluators for `UZP`/`TRN`/`ZIP`, widening/narrowing 3-diff SIMD, `TBL`/`TBX`, `PMULL`, `FCMP`, scalar/2S AdvSIMD FP (`FABD`, `SCVTF`/`UCVTF`, `FCVTZS`/`FCVTZU`, `FMUL Vd.2S`, `FADDP`), `AES*`, and `SHA*`/`EOR3`/`BCAX`/`XAR` (paired with lane algebra in [`../Pure/SimdLanes.lean`](../Pure/SimdLanes.lean)). |
| [`MemEval.lean`](MemEval.lean) | `checkMemSPAligned`, `evalMemReadAddr?`, `evalMemReadFinish?`, `evalMemWrite?`, `Reaches.step_evalMem*_slice_in_ctx`, `Reaches.step_evalMem{Read,Write,Write_uninit}_bvSlice_in_ctx`, `Reaches.step_evalMem{Read,Write_ptsTo}_exact_in_ctx` | Two-phase pure GPR/SIMD load & store evaluator plus constant-offset, symbolic-`BitVec`-offset (`readSlice`/`writeSlice`), and explicit address-equality exact-match `Reaches` steppers (`sym_step`/`sym_block` apply symbolic `readSlice` automatically and `writeSlice` under `set_option carbon.stepper.symWriteSlice true`). |
| [`Atomics.lean`](Atomics.lean) | `checkAtomicAligned`, `evalMemRmwAddr?`, `evalMemRmwFinish?`, `evalStxrBytes`, `step_cas_slice_in_ctx`, `step_atomicRmw_slice_in_ctx` | Pure LSE atomic RMW (`CAS*`, `SWP*`, `LDADD*`/`LDCLR*`/`LDEOR*`/`LDSET*`/`LD*MAX`/`LD*MIN`) and `STXR*`/`STLXR*` evaluators. |

---

## 2. BitVec Tactic Quick Reference

All production bitvector tactics in `ProofLib/BV/` are **100% kernel-checked** (`[propext, Classical.choice, Quot.sound]` only—zero `Lean.ofReduceBool`, zero `bv_decide`, zero `native_decide`).

### Zero-TCB Kernel Tactics (Default Workflow)

| Tactic | When to Use | What It Does |
|---|---|---|
| **`bv_solve`** *(default #1)* | First-line tactic for any `BitVec`, AArch64 flag, mask, shift, alignment, overflow, SWAR, or mixed BV+LIA goal. | Runs Tiers 0–6 with per-tier heartbeat caps: Tier 0 ground (`rfl`/`decide +kernel`) → Tier 1 `bv_norm` → Tier 2 `bv_bits` → Tier 3 `grind`/`bv_omega` → Tier 4 hybrid (`bv_norm` + `bv_disjoint_or` + `bv_arith`/`bv_normalize`/`grind`/`bv_bits`) → Tier 5 `bv_kernel` → Tier 6 `bv_smt` (enabled by default; `proofLib.bv.useSmt := true`, default `2000` ms wall-clock cap inside `bv_solve`). Set `set_option proofLib.bv.trace true` to log the winning tier and wall time, `set_option proofLib.bv.useKernelSat false` to disable Tier 5, or `set_option proofLib.bv.useSmt false` to disable Tier 6. |
| **`bv_solve_fast`** | Fast pure-Lean side conditions where you never want SAT/SMT fallback. | Runs Tiers 0–4 only (skips Tier 5 `bv_kernel` and Tier 6 `bv_smt`). |
| **`bv_norm`** | Simplifying goal/hypotheses without closing (e.g. before `omega`, `grind`, or `rw`). | Runs `try simp only [bv_norm] at *` across width casts, `AddWithCarry` flags, power-of-2 mask ↔ `mod`/`div` bridges, Hacker's Delight identities, and widening multiplies. |
| **`bv_bits`** | Pure bitwise equalities (`&&&`, `\|\|\|`, `^^^`, `~~~`, shifts, masks, `setWidth`), including width-parametric `∀ w` goals. | Applies width-independent `BitVec.eq_of_getLsbD_eq` with concrete-mask `getLsbD` simprocs and finite small-width `decide +kernel`. |
| **`bv_disjoint_or`** | Converting `a \|\|\| b` to `a + b` when operands have disjoint bit masks. | Detects provably bit-disjoint `a \|\|\| b` (`a &&& b = 0#w`) via shift bounds, alignment, or extensionality and rewrites to `a + b`. |
| **`bv_arith`** | Modular arithmetic, widening multiplies, power-of-2 bounds, and `.toNat`/`.toInt` side conditions. | Saturates power-of-2/product bounds, bridges `.toNat`/`.toInt`, and dispatches to `omega`/`grind`. |
| **`bv_kernel`** (`bv_kernel_raw`) | Hard fixed-width 32/64-bit bit-twiddling, SWAR, or mixed bitwise + arithmetic goals where pure Lean stalls. | Bitblasts into a CSE-hashed AIG, calls `cadical` for an LRAT proof, backward-trims the cone, and emits a linear-size CPS proof term checked directly by the Lean kernel (`bv_kernel_raw` skips `bv_normalize` and expects `e = true` hypotheses). |
| **`bv_smt`** | Combined `BitVec` + `Int`/`Nat` LIA + EUF congruence + `ite` + KnownBits + SWAR obligations (`QF_UFBVLIA`) where pure-BV or pure-LIA tactics stall. | Runs `tools/bv-smt --proof --proof-format json` and reconstructs the ~20-rule proof DAG into a direct zero-TCB Lean proof term (`[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`). Enabled by default as Tier 6 of `bv_solve` (`proofLib.bv.useSmt := true`, `2000` ms default cap); direct `bv_smt` defaults to `proofLib.bv.smtTimeoutMs := 5000` ms and `proofLib.bv.smtMaxConflicts := 20000`. |
| **`slice_smt`** | Pure `List (BitVec 8)` equalities over nested `readSlice`/`writeSlice`, `List.take`/`drop`/`++`, `leBytes*`/`word*OfBytesLE`, and symbolic `[base, base+len)` bounds/disjointness or mixed `BitVec 64` offset arithmetic. | Invokes `tools/bv-smt --solve-slice` and replays the returned `SliceProof` tree 1-to-1 into a kernel-checked Lean proof via `ProofLib.Pure.Bytes`, `omega`, and `bv_smt` (strictly `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`). Controls: `proofLib.slice.timeoutMs` (default `2000` ms), `proofLib.slice.trace` (default `false`). Also invoked automatically by `sep_frame!` on hard `readSlice`/`writeSlice` side equalities. |
| **`limb_smt`** (`limb_smt [def1, ...]`) | Multi-limb cryptographic/bignum arithmetic: `MUL`+`UMULH` widening products, `ADDS`+`ADC`/`CINC` multi-limb carry chains, radix-`2^64`/`2^52`/`2^51`/`2^26` limb sums, and Montgomery/Barrett/Solinas reductions modulo constant primes `p`. | Runs the Rust quotient-polynomial & carry-witness finder and validates the certificate with [`LimbCert.lean`](LimbCert.lean)'s tiny `Kernel.whnf` multivariate ring checker (strictly `[propext, Classical.choice, Quot.sound]`, zero `Lean.ofReduceBool`). Pass `[def1, ...]` to unfold local limb/radix helpers first. Controls: `proofLib.limb.timeoutMs`, `proofLib.limb.trace`. |

### When to Reach for Each Solver (`bv_solve`, `bv_smt`, `slice_smt`, `limb_smt`)

Every production solver in `ProofLib` is **zero-TCB** (`[propext, Classical.choice, Quot.sound]` only; zero `Lean.ofReduceBool`, zero `bv_decide`). Pick the right entry point immediately:

| Goal Family | Reach For | When / Boundary |
|---|---|---|
| General `BitVec`, AArch64 flags, masks, shifts, overflow, alignment, SWAR | **`bv_solve`** *(default #1)* | Runs Tiers 0–6 (including `bv_smt` by default) with per-tier heartbeat caps. Use **`bv_solve_fast`** for Tiers 0–4 only (no SAT/SMT fallback), or **`bv_kernel`** directly on hard fixed-width bit-twiddling. |
| Mixed `BitVec`/`UInt*` + `Int`/`Nat` + `ite`/`PState` + EUF congruence | **`bv_smt`** *(direct)* | Skip Tiers 1–5 heartbeats when the goal mixes `BitVec`/`UInt*` with `List.length`/`Fin.val`/`Min.min`/`Int.natAbs`, `AddWithCarry`/`PState`, `ite`/`cond`, or EUF congruence—or for a fast non-Z3 SAT counterexample. |
| Spatial framing, non-syntactic offsets, pointer aliases, multi-chunk `ptsTo`/`ptsToUninit` coalescing | **Automatic spatial planner** *(zero new tactic)* | Fires transparently inside `sep_frame`, `sep_frame!`, `ptsTo_focus`, `sym_step`, and `sym_call` when syntactic linear-offset matching misses (see [`../Sep/README.md`](../Sep/README.md#automatic-spatial-carving--coalescing-planner-spatialplannerlean); `proofLib.sep.useSpatialPlanner`). |
| Pure `List` / byte-slice algebra (`take`/`drop`/`++`, `readSlice`/`writeSlice`, `leBytes*`) | **`list_solve`** *(pure Lean)* vs. **`slice_smt`** *(SMT)* | Start with **`list_solve`** ([`../Solvers/README.md`](../Solvers/README.md)) for fast pure-Lean `List`/`take`/`drop`/`extract`/`++`/`replicate`/`map`/`set`/indexing goals. Reach for **`slice_smt`** on deep nested `writeSlice`/`readSlice` stitching/disjointness/commutation/overlap, `leBytes*`/`word*OfBytesLE` splits, and symbolic `[base, base+len)` bounds with mixed `BitVec 64` offsets (also auto-invoked by `sep_frame!`). |
| Pure `Nat`/`Int` polynomial rings & div/mod vs. multi-limb crypto/bignum arithmetic | **`nat_ring` / `nat_divmod`** *(pure Lean)* vs. **`limb_smt`** *(cert-checked)* | Use **`nat_ring` / `nat_divmod`** ([`../Solvers/README.md`](../Solvers/README.md)) for fast pure `Nat`/`Int` polynomial identities, simple `lhs % m = rhs % m`, radix-`2^k` `div`/`mod`/shift/mask, and `e % d = 0` alignment. Reach for **`limb_smt` / `limb_smt [def1, ...]`** for `MUL`+`UMULH` widening products, `ADDS`+`ADC`/`CINC` carry chains, radix-`2^64`/`2^52`/`2^51`/`2^26` limb sums, and Montgomery/Barrett/Solinas reductions modulo constant primes `p`. |

**Option Controls:**
- **`bv_solve` / `bv_smt`**: `set_option proofLib.bv.useSmt false` (toggle Tier 6), `set_option proofLib.bv.smtTimeoutMs <ms>` (default `2000` ms inside `bv_solve`, `5000` ms for direct `bv_smt`), `set_option proofLib.bv.smtMaxConflicts <n>` (default `20000`), `set_option proofLib.bv.trace true`.
- **`slice_smt`**: `set_option proofLib.slice.timeoutMs <ms>` (default `2000` ms), `set_option proofLib.slice.trace true`.
- **`limb_smt`**: `set_option proofLib.limb.timeoutMs <ms>`, `set_option proofLib.limb.trace true`.

### Dev-Only Off-Critical-Path Z3 Oracle Workflow

> **CI Policy (`repo-lints` + `axiom-audit --strict`)**: Both `bv_smt_check` and `bv_oracle` are **strictly forbidden** outside `ProofLib/BV/SmtOracle.lean` and `Testing/` directories in ready PRs. CI runners never invoke external Z3, and `bv_oracle` closes goals with `sorryAx`. Always discharge every `bv_oracle` to a zero-TCB proof before pushing a ready PR.

1. **Instant truth & counterexample check (`bv_smt_check`)**: Run `bv_smt_check` on a stubborn `BitVec`/`UInt*`/`Nat`/`Int`/`PState` goal to check validity with Z3 without closing the goal—if false, it immediately prints a concrete Lean hex/decimal counterexample (`set_option carbon.bvOracle.timeout 10`, `set_option carbon.bvOracle.z3Path "/path/to/z3"`).
2. **Unblock the critical path (`bv_oracle`)**: Temporarily drop `bv_oracle` on a Z3-validated side condition; it logs a `[bv_oracle] VALIDATED (... ms) | JSON:{...}` marker with the generalized standalone Lean statement and closes the goal with `sorryAx`.
3. **Extract, discharge in parallel, and patch back**:
   ```bash
   # Extract standalone ProofLib.BV-only obligation files + obligations.json:
   ./tools/dev/lean-sig/lean-sig bv-extract <File.lean>

   # Discharge in parallel across the zero-TCB tactic portfolio
   # (default: bv_solve,bv_smt,bv_kernel,grind,bv_omega,decide +kernel) and patch solved sites:
   ./tools/dev/lean-sig/lean-sig bv-discharge <File.lean> --workers 4 --apply

   # Preview or splice solutions manually (e.g. after parallel workers solve hard_obligations.json):
   ./tools/dev/lean-sig/lean-sig bv-patch <File.lean> --solutions <out-dir>/solutions.json --dry-run
   ./tools/dev/lean-sig/lean-sig bv-patch <File.lean> --solutions <out-dir>/solutions.json
   ```
   Any obligations not solved by the automated Tier 0 portfolio are written to `<out-dir>/hard_obligations.json` for parallel proof workers to solve against standalone minimal files and patch back via `bv-patch`.

---

## 3. Symbolic `NZCV` Flags (`AddWithCarry`, `subPState`) & Ground `DataProc1` `simproc`s

### Symbolic Flag Reduction (`Flags.lean`)

When `EvalPure` steps `SUBS` / `CMP` (`x - y`) or `ADDS` / `CMN` (`x + y`), `rb.pstate` is recorded as `subPState x y` or `addPState x y` (defined over width-parametric `Carbon.AddWithCarry`) rather than raw `Arm64.AddWithCarry64 x (~~~y) true`:
- `AddWithCarry_add_fst` / `AddWithCarry_sub_fst` reduce `(AddWithCarry x y false).1 = x + y` and `(AddWithCarry x (~~~y) true).1 = x - y`.
- `@[simp]` lemmas on `(subPState x y).n`, `.z`, `.c`, `.v` and `Arm64.ConditionHolds cond (subPState x y)` convert every AArch64 branch condition directly into clean comparisons:
  - `.EQ` / `.NE` → `(x == y)` / `(x != y)`
  - `.CS` (`.HS`) / `.CC` (`.LO`) → `decide (y ≤ x)` / `decide (x < y)` (unsigned!)
  - `.HI` / `.LS` → `decide (y < x)` / `decide (x ≤ y)`
  - `.GE` / `.LT` / `.GT` / `.LE` → `x.sle y` / `x.slt y` (signed!)
- **Symbolic `CCMP` / `CCMN` (and `FCCMP`/`FCSEL`) tuple unpacking**: `evalCondComparePure` returns a syntactic tuple `(pc + 4#64, rb.setPState (if ConditionHolds cond rb.pstate then psTrue else PState.ofBits4 nzcv))` (with `psTrue` built from `subPState`/`addPState`), and `evalFpCondComparePure?` / `evalFpCondSelectPure?` similarly push `if ConditionHolds ...` inside register/flag updates so `sym_steps` and `sym_block` step through conditional compares and selects under symbolic flags without stalling.

### Ground `CLZ` / `CLS` / `REV*` `simproc`s ([`../SymExec/Stepper.lean`](../SymExec/Stepper.lean))

Importing `ProofLib` registers kernel-checked ground `simproc`s (`reduceCountLeadingZeros`, `reduceCountLeadingSigns`, `reduceRev16_64`, `reduceRev32_64`, `reduceRev64`) that fold `Arm64.countLeadingZeros`, `Arm64.countLeadingSigns`, `Arm64.rev16_64`, `Arm64.rev32_64`, and `Arm64.rev64` on concrete `BitVec` literals (`w ≤ 128`) during `simp` and `sym_block` without unfolding 64-step recursion trees on symbolic operands.

---

## 4. Lean `BitVec.setWidth`, `ite`, & `Bool` Lemma Reference (`-DwarningAsError=true`)

Lean normalizes both `BitVec.zeroExtend v x` and `BitVec.truncate v x` to **`BitVec.setWidth v x`**, and treats deprecated `Std`/`Init` lemma names as **hard errors** under `-DwarningAsError=true`. Never guess `BitVec.*_zeroExtend` / `BitVec.*_truncate` or deprecated `if_pos` / `cond_true`:

| ❌ Do NOT Write (Non-Existent or Deprecated Error) | ✅ Exact Lean / `ProofLib` Lemma to Use |
|---|---|
| `bv_decide`, `native_decide`, `decide +native`, committed `bv_oracle` / `bv_smt_check` | **Forbidden by CI!** Use **`bv_solve`** (default #1), **`bv_smt`** (mixed BV+LIA+EUF), or **`bv_kernel`** (hard fixed-width bit-twiddling), or targeted `bv_bits`, `bv_arith`, `bv_omega`, `omega`, `decide +kernel` (closed ground props). |
| `BitVec.toNat_zeroExtend`, `BitVec.toNat_truncate` | `BitVec.toNat_setWidth` (`x.toNat % 2^v`) or `BitVec.toNat_setWidth_of_le` (when `w ≤ v`, gives `x.toNat` directly!) |
| `BitVec.getLsbD_zeroExtend`, `BitVec.getLsbD_truncate` | `BitVec.getLsbD_setWidth` (`decide (i < v) && x.getLsbD i`) |
| `BitVec.truncate_zeroExtend_of_le` | `BitVec.setWidth_setWidth_of_le` (plus `BitVec.setWidth_eq` for `x.setWidth w = x`) |
| `(x.truncate 32).zeroExtend 64` raw pattern in `rw` | First normalize with `BitVec.truncate_eq_setWidth` / `BitVec.zeroExtend_eq_setWidth`, or match `(x.setWidth 32).setWidth 64` |
| `if_pos h`, `if_neg h`, `ite_cond_eq_true`, `ite_cond_eq_false` | `ite_eq_left h` / `ite_eq_right h` ([`../Meta/Compat.lean`](../Meta/Compat.lean)), `ite_cond_eq_true` → `ite_eq_left_of_eq_true` (or `simp only [h, ↓reduceIte]`) |
| `dif_pos h`, `dif_neg h` | `dite_eq_left h` / `dite_eq_right h` ([`../Meta/Compat.lean`](../Meta/Compat.lean)) |
| `cond_true`, `cond_false` | `Bool.cond_true`, `Bool.cond_false` (plus `Bool.eq_false_of_ne_true`, `Bool.eq_true_of_ne_false` in `Compat.lean`) |
| `(a == b) = true` / `(a != b) = true` | `beq_iff_eq` (`(a == b) = true ↔ a = b`), `bne_iff_ne` (`(a != b) = true ↔ a ≠ b`), `beq_eq_false_iff_ne` |

---

## 5. Avoiding `2^64` Wrap-Around & `.toNat` WHNF Traps

1. **`omega` fails with `18446744073709551616 * g + h ≥ ...` on `BitVec 64` subtraction/addition:**
   - `(a - b).toNat` expands to `(a.toNat + (2^64 - b.toNat)) % 2^64`, and `(a + b).toNat` expands to `(a.toNat + b.toNat) % 2^64`. Feeding raw `% 2^64` terms to `omega` without a no-wrap bound leaves nonlinear division/modulo variables.
   - **Fix**: Establish `hb : b ≤ a` (or `b.toNat ≤ a.toNat`) first and rewrite with **`BitVec.toNat_sub_of_le hb`** (`(a - b).toNat = a.toNat - b.toNat`), or establish `ha : a.toNat + b.toNat < 2 ^ 64` and rewrite with **`BitVec.toNat_add_of_lt`** (`Nat.mod_eq_of_lt ha`) before calling `omega`!
2. **Never leave unreduced `(rb.x1 + 0xf318#64).toNat` in the local context across `sym_steps` / `sym_call`:**
   - `sym_step` and `sym_call` pass local `.toNat` hypotheses into `omega`, causing Meta WHNF to peel `62,232` unary `Nat.succ` constructors on **every** instruction step!
   - **Fix**: Keep bounds in reduced `Nat` form (`rb.x1.toNat + 62232 ≤ 2 ^ 64`) or derive `.toNat` facts locally inside the exact `by ...` block that needs them.
3. **Prove large closed `BitVec` identities in standalone `private theorem` helpers via `by decide`:**
   - Lean compiles `by decide` on a closed `private theorem` using GMP integers (`< 1 ms`), whereas inline `rfl` / `change` on constants `> 4096` inside open goals triggers kernel unary `Nat` reduction.
