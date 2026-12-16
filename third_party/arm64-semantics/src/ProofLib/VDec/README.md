# Verified Decompilation (`ProofLib.VDec`)

`ProofLib.VDec` is an untrusted (`Role::Proof`, **0 TCB edits**) verified decompilation layer inside `ProofLib`. It lifts compiled AArch64 `CodeAtom`s into a typed block-argument SSA intermediate representation (`LowIR`) checked inside the Lean 4 kernel via `decide +kernel`, extracts pure, state-passing, and monadic (`MProg`) high-level Lean views with verified struct lenses, automates cross-optimization translation validation and loop-invariant synthesis, and transfers finished IR or high-level proofs into standard `Carbon.AbiCallOk` theorems over abstract `LinkPlacement`.

> **Writing a proof with `VDec`?** Start with the copy-pasteable [**`VDec` Proof Cookbook**](COOKBOOK.md) (pure/RO extraction, stateful struct lenses, monadic callees & `allocas`, direct `LowIR` `ir_*` proofs, `AutoEquiv` cross-opt transfer, and troubleshooting) instead of reading test suites. Per-directory API references: [`IR/README.md`](IR/README.md) · [`Extract/README.md`](Extract/README.md) · [`Lift/README.md`](Lift/README.md) · [`Transfer/README.md`](Transfer/README.md).

## 1. Trust Boundary, Packaging, & Layering

`Arm64/Trusted/` is completely untouched. Every IR definition, computable lifter, soundness proof, high-level extractor, equivalence tactic, and host decompiler binary lives outside the TCB:

```text
  CodeAtom (Arm64.Trusted bytes + relocs)
       │  tools/arm64-decompile             [untrusted host Rust CLI]
       ▼
  FnMachCFG + FnHints + LowIR.IRFn
       │  O(N + |relocs|) cursor-indexed FnCert [checked by `decide +kernel`
       ▼                                         directly against Arm64.decode]
  LowIR (typed block-argument De Bruijn SSA: i32, i64, v128, flags)
       │  VDec.Extract / VDec.High / VDec.IR    [pure, state, MProg, or direct SepProp]
       ▼
  High-level / MProg / IRFnOk proof             [human / agent proof + AutoEquiv TV]
       │  VDec.Lift.liftFnAtom_abi_sound*       [proved once and for all]
       ▼
  Carbon.AbiCallOk onExit (pl.atomAddr atom.id) ctx spec
```

Packaging and layering invariants:
- **Opt-in `[[lean_lib]] VDec` target**: `ProofLib/VDec/` is declared as a non-default `[[lean_lib]] VDec` in [`ProofLib/lakefile.toml`](../lakefile.toml) (`Role::Proof`, 0 TCB edits) so default `ProofLib` builds stay unchanged while downstream packages can import `ProofLib.VDec.*` directly. CI guards the full pipeline via [`ProofLib/Testing/VDec/Smoke.lean`](../Testing/VDec/Smoke.lean) in `Testing`.
- **Strict one-way layering**: `ProofLib.VDec` imports only focused `ProofLib.*` and `Arm64.Trusted.*` modules (zero umbrella `import ProofLib`, zero `ProofLib.Core.Model*` / `GroundBridge`, zero `import all`), and core `ProofLib` never imports `ProofLib.VDec`.
- **Zero secondary heap model**: `wpOps`, `wpTerm`, and `IRReaches` interpret `LowIR` directly into sealed `Carbon.SepProp`, so decompiled functions call hand-proved `ProofLib` `AbiCallOk` callees (and vice versa) with no memory-model translation.
- **Exact trusted pure evaluators**: `LowIR` pure operators invoke the same `Arm64` evaluators used by the ISA semantics. There is no algebraic normalizer inside the checker; simplification lives in untrusted `ProofLib.VDec.IR` and `ProofLib.VDec.High` tactics.
- **Linear-time kernel certificates**: [`FnCert.lean`](Lift/FnCert.lean) checks `CodeAtom.bytes` in a single pass (`eqBytesGapped`), advances sorted relocations in `O(N + |relocs|)` via a relocation cursor (`RelocCursorInv`), and lifts each basic block independently via `ListForall2`, keeping `decide +kernel` peak RSS under `1.2 GiB` even on `250+`-instruction or `200`-relocation functions.
- **Inductive `wpOps`**: Mid-block `conseq`, `bupd`, `pure_left`, and `exists_left` constructors let proofs unpack callee postcondition existentials (and ghost updates) inside multi-call basic blocks without splitting machine blocks.
- **Zero external solver trust**: Off-kernel Z3 pre-checks (`--prove-equiv --z3-check` and `--synth-invariants`) produce pure Lean 4 proof terms and invariant hints checked strictly by the Lean 4 kernel — never solver axioms, `bv_decide`, or `sorry`.
- **Strict axioms**: `liftLeafAtom_sound`, `liftFnAtom_sound`, `liftFnAtom_abi_sound`, and `liftFnAtom_autoEquiv_*` depend strictly on `[propext, Classical.choice, Quot.sound]` (pinned by `#guard_msgs` in [`Smoke.lean`](../Testing/VDec/Smoke.lean) and the VDec test suites).

## 2. Module Map

`ProofLib.VDec` comprises `57` Lean modules under `ProofLib/VDec/`, `21` test suites (plus `4` fixture modules) under `ProofLib/Testing/VDec/`, and the deterministic Rust decompiler (`35` source files) under `tools/arm64-decompile/`.

### Lean Modules (`ProofLib/VDec/`, 57 modules + 25 test/fixture modules)

| Directory | Modules | Responsibility |
| --- | --- | --- |
| [`ProofLib/VDec/IR/`](IR/README.md) *(7)* | [`Syntax.lean`](IR/Syntax.lean), [`BV.lean`](IR/BV.lean), [`WP.lean`](IR/WP.lean), [`Focus.lean`](IR/Focus.lean), [`Loop.lean`](IR/Loop.lean), [`SimdLib.lean`](IR/SimdLib.lean), [`Tactics.lean`](IR/Tactics.lean) | De Bruijn block-argument `LowIR` AST (`i32`/`i64`/`v128`/`flags`, `Op.undef64`, direct & indirect calls, atomic ops `loadAtomic`/`storeAtomic`/`atomicRmw`/`cas`/`stxr`, `Term.switch` jump tables), width-cast/mask/flag normal forms (`ir_bv`), shallow-over-deep inductive `wpOps` & `IRReaches`, spatial focusing (`8/16/32/64`-bit, pairs, byte/halfword slices), loop combinators, 8-lane NEON/bit-scan algebra, and tactics (`ir_enter`, `ir_steps`, `ir_pure`, `ir_branch`, `ir_branch_bv`, `ir_exists`, `ir_pure_left`, `ir_bupd`). |
| [`ProofLib/VDec/Lift/`](Lift/README.md) — Leaf *(6)* | [`MachCFG.lean`](Lift/MachCFG.lean), [`LeafLift.lean`](Lift/LeafLift.lean), [`LeafCore.lean`](Lift/LeafCore.lean), [`LeafAluSound.lean`](Lift/LeafAluSound.lean), [`LeafInstSound.lean`](Lift/LeafInstSound.lean), [`LeafSound.lean`](Lift/LeafSound.lean) | Frameless zero-relocation machine CFG matcher, `O(log 32)` `RegTree` leaf lifter, and once-and-for-all `liftLeafAtom_sound`. |
| [`ProofLib/VDec/Lift/`](Lift/README.md) — Function *(21)* | [`FnCFG.lean`](Lift/FnCFG.lean), [`FnLiftState.lean`](Lift/FnLiftState.lean), [`FnLift.lean`](Lift/FnLift.lean), [`FnCert.lean`](Lift/FnCert.lean), [`FnCore.lean`](Lift/FnCore.lean), [`FnRun.lean`](Lift/FnRun.lean), [`FnAluArithSound.lean`](Lift/FnAluArithSound.lean), [`FnAluBitSound.lean`](Lift/FnAluBitSound.lean), [`FnAluSound.lean`](Lift/FnAluSound.lean), [`FnSimdSound.lean`](Lift/FnSimdSound.lean), [`FnSimdMemSound.lean`](Lift/FnSimdMemSound.lean), [`FnAtomicSound.lean`](Lift/FnAtomicSound.lean), [`FnGenMemSound.lean`](Lift/FnGenMemSound.lean), [`FnFrameMemSound.lean`](Lift/FnFrameMemSound.lean), [`FnInstDelta.lean`](Lift/FnInstDelta.lean), [`FnInstSound.lean`](Lift/FnInstSound.lean), [`FnBlockInitSound.lean`](Lift/FnBlockInitSound.lean), [`FnEdgeSound.lean`](Lift/FnEdgeSound.lean), [`FnTermSound.lean`](Lift/FnTermSound.lean), [`FnSound.lean`](Lift/FnSound.lean), [`AbiBridge.lean`](Lift/AbiBridge.lean) | Full-function machine CFG (`.call26`, `.jump26`, `.adrpAdd`, split `.adrpPage` / `.addLo12` / `.ldstLo12` including `.ldst128Lo12`, indirect `.blr` / `.tailBr`, `.jumpTable` dispatch, fallthroughs), total-partition stack frame layout (`allocas ∪ slots ∪ pads`), symbolic SP/FP/page tracking, callee-saved register & private-slot lifting, caller-saved clobbering, NEON/SIMD ALU & general SIMD load/store/pair soundness ([`FnSimdMemSound.lean`](Lift/FnSimdMemSound.lean)), atomic load/store/RMW/CAS/STXR soundness ([`FnAtomicSound.lean`](Lift/FnAtomicSound.lean)), `O(N + \|relocs\|)` cursor-indexed `FnCert` composer ([`FnCert.lean`](Lift/FnCert.lean)), `liftFnAtom_sound`, and `AbiSpec ↔ IRCallSpec` / `CalleeAbiEnv` / `CalleeAddrOk` combinators supporting `argCount ≤ 8`, `retCount ≤ 2`, and FP/SIMD `v0..v7` entry locations ([`AbiBridge.lean`](Lift/AbiBridge.lean)). |
| [`ProofLib/VDec/Extract/`](Extract/README.md) *(10)* | [`Pure.lean`](Extract/Pure.lean), [`Sound.lean`](Extract/Sound.lean), [`Bridge.lean`](Extract/Bridge.lean), [`State.lean`](Extract/State.lean), [`StateSound.lean`](Extract/StateSound.lean), [`StateBridge.lean`](Extract/StateBridge.lean), [`Oracle.lean`](Extract/Oracle.lean), [`Monadic.lean`](Extract/Monadic.lean), [`MonadicSound.lean`](Extract/MonadicSound.lean), [`MonadicBridge.lean`](Extract/MonadicBridge.lean) | Verified decompilation into pure, state-passing, and effect-polymorphic monadic (`MProg`) Lean functions over `LowIR`: computable acyclic checkers (`extractPure`, `extractState`), multi-region read-only and disjoint read-write evaluators (`evalPureFuel`, `evalStateFuel`), explicit-oracle `undef64` evaluation ([`Oracle.lean`](Extract/Oracle.lean)), monadic extraction supporting direct/indirect calls, tail calls, atomics, jump tables, and scoped stack `allocas` (`evalMonadicFuel`, `evalMProgPure`, `MProgOk`), once-and-for-all soundness, and `Carbon.AbiCallOk` bridges. |
| `ProofLib/VDec/High/` *(9)* | [`Fuse.lean`](High/Fuse.lean), [`Norm.lean`](High/Norm.lean), [`Control.lean`](High/Control.lean), [`NatLoops.lean`](High/NatLoops.lean), [`Rodata.lean`](High/Rodata.lean), [`Lens.lean`](High/Lens.lean), [`EnumLens.lean`](High/EnumLens.lean), [`StoreCoalesce.lean`](High/StoreCoalesce.lean), [`Functional.lean`](High/Functional.lean) | Complete 32/64-bit flag fusion & bitvector closers ([`Fuse.lean`](High/Fuse.lean)); pure-kernel expression/guard normalization & `vdec_norm` ([`Norm.lean`](High/Norm.lean)); structured loop combinators ([`Control.lean`](High/Control.lean)); `Nat`-indexed counted loops, `AffineIvNoWrap` transport, `valForLoop`/`valFind`, and `MProgOk.forRangeM_*` rules ([`NatLoops.lean`](High/NatLoops.lean)); persistent `CrateRodata`, `RodataTablesOk`, `roTableLookup{8,16,32,64}`, `prel32_roundtrip`, and `AbiCallOk` `.rodata` adapters ([`Rodata.lean`](High/Rodata.lean)); `O(F)` `StructSchema`, `FieldLens`, `ArrayLens`, `StructCodec`, and typed slices ([`Lens.lean`](High/Lens.lean)); DWARF5 enum/niche codecs, arbitrary-stride `[T; N]` array lenses, and fractional spatial arrays ([`EnumLens.lean`](High/EnumLens.lean)); `WordLayout`/`ByteLayout`, word-window tabulators, and contiguous/SIMD store-coalescing laws ([`StoreCoalesce.lean`](High/StoreCoalesce.lean)); and non-separating `RO` borrows, `ValidPtr`/`StrRef`, `AbiRepr`, `PartialInit`/`OutSliceRepr`, and value-passing `functional{RO,Mut,Sret}AbiSpec` bridges ([`Functional.lean`](High/Functional.lean)). See [High-IR Modules & Decompiler Passes](#high-ir-modules--decompiler-passes-prooflibvdechigh). |
| [`ProofLib/VDec/Transfer/`](Transfer/README.md) *(4)* | [`Imperative.lean`](Transfer/Imperative.lean), [`Sim.lean`](Transfer/Sim.lean), [`Functionalize.lean`](Transfer/Functionalize.lean), [`AutoEquiv.lean`](Transfer/AutoEquiv.lean) | General mutable high-level imperative combinators & Hoare rules (`readFieldM`/`writeFieldM`, `whilePureCondM`, `forRangeM`, `repeatM`), relational simulation & compiler-optimization transfer (`MProgRefines`, `MProgSim`, lockstep loops, arbitrary-trip-count `k`-way loop unrolling `forRangeM_unroll_k`/`sim_loop_unroll_k`, LICM hoisting `sim_licm_hoist`, callee inlining `sim_inline_callee`), hybrid functionalization (`funcPure`, `funcStructUpdate`, `funcByteLoop`, `hybrid_block_transfer`), and automated equivalence tactics & one-line transfer combinators (`vdec_tv_pure`, `vdec_tv_mprog`, `sim_whileStepM_lockstep`, `sim_forRangeM_unroll_k_auto`, `sim_licm_hoist_whileStepM_ro`, `sim_inline_callee_auto`, `liftFnAtom_autoEquiv_*`) in [`AutoEquiv.lean`](Transfer/AutoEquiv.lean). |
| `ProofLib/Testing/VDec/` *(25)* | [`Smoke.lean`](../Testing/VDec/Smoke.lean), [`FnLiftTests.lean`](../Testing/VDec/FnLiftTests.lean), [`IrBvTests.lean`](../Testing/VDec/IrBvTests.lean), [`ExtractTests.lean`](../Testing/VDec/ExtractTests.lean), [`StateExtractTests.lean`](../Testing/VDec/StateExtractTests.lean), [`CyclicPureEmitTests.lean`](../Testing/VDec/CyclicPureEmitTests.lean), [`Wave4ExtractTests.lean`](../Testing/VDec/Wave4ExtractTests.lean), [`Wave5Tests.lean`](../Testing/VDec/Wave5Tests.lean), [`Wave6Tests.lean`](../Testing/VDec/Wave6Tests.lean), [`Wave7Tests.lean`](../Testing/VDec/Wave7Tests.lean), [`JumpTableTests.lean`](../Testing/VDec/JumpTableTests.lean), [`AtomicsFramesTests.lean`](../Testing/VDec/AtomicsFramesTests.lean), [`HighIRTests.lean`](../Testing/VDec/HighIRTests.lean), [`LensTests.lean`](../Testing/VDec/LensTests.lean), [`MonadicExtractTests.lean`](../Testing/VDec/MonadicExtractTests.lean), [`TransferTests.lean`](../Testing/VDec/TransferTests.lean), [`AutoEquivTests.lean`](../Testing/VDec/AutoEquivTests.lean), [`InvSynthTests.lean`](../Testing/VDec/InvSynthTests.lean), [`CompilerCapstoneTests.lean`](../Testing/VDec/CompilerCapstoneTests.lean), [`CrossOpt/ClassifyTests.lean`](../Testing/VDec/CrossOpt/ClassifyTests.lean), [`CrossOpt/ScoreTests.lean`](../Testing/VDec/CrossOpt/ScoreTests.lean) *(+ `4` fixtures)* | End-to-end CI smoke test, `FnLift`/`FnCFG`, `ir_bv`, pure/RO/RW/cyclic/pair/carry/cold-unreachable extraction suites, ISA coverage (`BFM`/`BICS`/`PRFM`/SIMD memory), real Clang `-O2` `.rodata` jump-table `switch` tests, atomics + general frames + `.ldst128Lo12` + `v0` ABI tests, real-binary `HighIR` + DWARF + skeleton suite, DWARF struct-lens suite, monadic call + escaped-alloca suite, mutable + hybrid functional transfer suite, automated cross-opt equivalence (`AutoEquiv`) suite, kernel-checked synthesized loop-invariant (`InvSynth`) suite, full-stack compiler-pass capstone (`CompilerCapstoneTests`), and cross-optimization transfer suites. |

### Host Rust Decompiler (`tools/arm64-decompile/src/`, 35 files)

- **Library root, CLI driver, declarative config, planner, DWARF/ABI inference, leaf lifter, High-IR & lens passes, emitters, equivalence & invariant synthesis, & census**: [`lib.rs`](../../tools/arm64-decompile/src/lib.rs) (library crate `arm64_decompile`), [`main.rs`](../../tools/arm64-decompile/src/main.rs) (CLI), [`config.rs`](../../tools/arm64-decompile/src/config.rs) (declarative `decompile.toml` batch config supporting `[[fn]]`, `[[equiv]]`, and `shared_lenses`, `write_if_changed`, stale-shard cleanup, and Lake output manifest), [`plan.rs`](../../tools/arm64-decompile/src/plan.rs) (`--plan` whole-crate SCC call-graph planner, interprocedural region/stack summaries, monomorphized clone clustering, and `--emit-toml` generator), [`atoms.rs`](../../tools/arm64-decompile/src/atoms.rs) (`*Atoms.lean` + `.bin` + `ExportDef` loader), [`dwarf.rs`](../../tools/arm64-decompile/src/dwarf.rs) (ELF/`.o`/`.a`/`*Index.json` DWARF reader), [`infer.rs`](../../tools/arm64-decompile/src/infer.rs) (module/namespace/ABI/call-sig/indirect-sig auto-inference), [`decode.rs`](../../tools/arm64-decompile/src/decode.rs) (AArch64 decoder), [`cfg.rs`](../../tools/arm64-decompile/src/cfg.rs), [`lift.rs`](../../tools/arm64-decompile/src/lift.rs), [`emit.rs`](../../tools/arm64-decompile/src/emit.rs), [`pure_emit.rs`](../../tools/arm64-decompile/src/pure_emit.rs) (`--emit-pure` shallow Lean emitter + per-block TV proofs), [`dwarf_hints.rs`](../../tools/arm64-decompile/src/dwarf_hints.rs) (untrusted DWARF/layout hint loader via `rust-obj2lean::untrusted_dwarf`, `--dwarf`, `--names`, `--layout-json`, `--struct-spec`), [`dwarf_enum.rs`](../../tools/arm64-decompile/src/dwarf_enum.rs) (direct `gimli`/`object` DWARF5 `DW_TAG_enumeration_type`/`DW_TAG_variant_part`/`DW_TAG_array_type` enum, niche ADT, fixed `[T; N]` array, & `MaybeUninit<T>` recovery), [`norm.rs`](../../tools/arm64-decompile/src/norm.rs) (deterministic High-IR expression & branch-guard fixpoint normalizer targeting `VDec.High.Norm`), [`rodata_inline.rs`](../../tools/arm64-decompile/src/rodata_inline.rs) (symbolic `.rodata` scalar constant & contiguous indexed lookup-table inliner targeting `VDec.High.Rodata`), [`nat_loops.rs`](../../tools/arm64-decompile/src/nat_loops.rs) (counted SSA natural-loop detector & `forRange`/`valForLoop`/`valFind` emitter targeting `VDec.High.NatLoops`), [`coalesce.rs`](../../tools/arm64-decompile/src/coalesce.rs) (per-base byte-map coalescer for contiguous & out-of-order scalar/SIMD stores targeting `VDec.High.StoreCoalesce`), [`high_emit.rs`](../../tools/arm64-decompile/src/high_emit.rs) (unified `--emit-high` DWARF-named, flag-fused, normalized, structured-loop view over both pure/state and monadic functions + `<fn>High_eq_pure` / `<fn>MonadicHigh_eq`, auto-importing required `ProofLib.VDec.High.*` modules), [`lens_emit.rs`](../../tools/arm64-decompile/src/lens_emit.rs) (`--emit-lenses` and `--emit-shared-lenses` DWARF/layout `StructSchema`/`FieldLens`/`ArrayLens`/`ArrayFieldLens`/`EnumCodec`/`StructCodec` generator), [`monadic_emit.rs`](../../tools/arm64-decompile/src/monadic_emit.rs) (`--emit-monadic` `MProg` emitter for callees, atomics, & escaped stack `allocas` + `<fn>Monadic_eq`), [`skeleton_emit.rs`](../../tools/arm64-decompile/src/skeleton_emit.rs) (`--emit-skeleton` / `--skeleton-out` / `--bv-oracle` ready-to-compile proof skeletons), [`equiv_emit.rs`](../../tools/arm64-decompile/src/equiv_emit.rs) (`--prove-equiv` + `--z3-check` structural equivalence classifier, off-kernel Z3 pre-checker, and zero-TCB `AutoEquiv` certificate emitter), [`inv_synth.rs`](../../tools/arm64-decompile/src/inv_synth.rs) (`--synth-invariants` concrete `IrFn` trace mining + incremental two-phase Z3 Houdini loop-invariant & measure synthesizer), [`census.rs`](../../tools/arm64-decompile/src/census.rs) (`--census` multi-suite lift, pure, high, and monadic coverage analyzer).
- **Full-function lifter (`src/fn_lift/`, 11 files)**: [`mod.rs`](../../tools/arm64-decompile/src/fn_lift/mod.rs), [`mach_cfg.rs`](../../tools/arm64-decompile/src/fn_lift/mach_cfg.rs), [`frame.rs`](../../tools/arm64-decompile/src/fn_lift/frame.rs), [`abs_state.rs`](../../tools/arm64-decompile/src/fn_lift/abs_state.rs), [`liveness.rs`](../../tools/arm64-decompile/src/fn_lift/liveness.rs), [`state.rs`](../../tools/arm64-decompile/src/fn_lift/state.rs), [`alu.rs`](../../tools/arm64-decompile/src/fn_lift/alu.rs), [`mem.rs`](../../tools/arm64-decompile/src/fn_lift/mem.rs), [`simd.rs`](../../tools/arm64-decompile/src/fn_lift/simd.rs), [`jump_table.rs`](../../tools/arm64-decompile/src/fn_lift/jump_table.rs) (`.rodata` compact/wide and inline computed-goto `switch` jump-table recovery), [`lift.rs`](../../tools/arm64-decompile/src/fn_lift/lift.rs).

### High-IR Modules & Decompiler Passes (`ProofLib/VDec/High/`)

`--emit-high` and `--emit-lenses` / `--emit-shared-lenses` pair deterministic Rust analysis passes in `arm64-decompile` with pure-kernel Lean modules under `ProofLib/VDec/High/` (auto-imported only when referenced):

- **Expression & guard normalization** ([`Norm.lean`](High/Norm.lean) + [`norm.rs`](../../tools/arm64-decompile/src/norm.rs)): Deterministic fixpoint normalization in `norm.rs` paired with the pure-kernel `vdec_norm` tactic (`vdec_norm`, `vdec_norm at h`, `vdec_norm at *`), which never unfolds `AddWithCarry`. Covers cast-tower and bit-width collapse (32/64-bit and width-parametric), algebraic and `allOnes` constant folding, `cmn` (`addPState`) equality and signed-flag reductions, non-wrapping unsigned range-shift folding (`x - c1 < c2 ↔ c1 ≤ x ∧ x < c1 + c2`), guard negation push, `ite`-bool roundtrip collapse, and `UBFM` bitfield/shift normalization.
- **Static `.rodata` inlining & lookup tables** ([`Rodata.lean`](High/Rodata.lean) + [`rodata_inline.rs`](../../tools/arm64-decompile/src/rodata_inline.rs)): `@[irreducible]` persistent `CrateRodata` bundle over `RODataAtomLoaded` (keeping `sep_frame` AC search `O(1)` regardless of static table count), `RodataSliceSpec` / `RodataTablesOk`, pure little-endian readers (`roReadU{8,16,32,64}LE`) and `O(1)` indexed table lookups (`roTableLookup{8,16,32,64}`), `R_AARCH64_PREL32` signed 32-bit PC-relative roundtrip lemmas (`prel32_roundtrip`, `prel32_roundtrip_tableBase`), `vdec_rodata`, and `Carbon.AbiCallOk` context adapters (`abiCallOk_with_crateRodata`, `abiCallOk_pure_with_crateRodata`, `abiCallOk_state_with_crateRodata`, `abiCallOk_stateVoid_with_crateRodata`, `abiCallOk_*PairRel_with_crateRodata`). During `--emit-high`, `rodata_inline.rs` resolves relocation-free scalar constants and contiguous indexed lookup tables (default cap `256` entries) directly against `RodataStore`.
- **`Nat`-indexed counted loops & affine IV transport** ([`NatLoops.lean`](High/NatLoops.lean) + [`nat_loops.rs`](../../tools/arm64-decompile/src/nat_loops.rs)): `AffineIvNoWrap` arithmetic transport for zero-based unit-stride and strided pointer induction variables, pure value-level loops (`valForLoop`, `valFind`), `whileFuel` / `whileStepFuel` transport theorems (`whileFuel_eq_forRange`, `whileFuel_eq_forRange_nat`, `whileFuel_eq_forRange_affine`), and monadic loop rules (`MProgOk.forRangeM_nat_inv`, `MProgOk.forRangeM_affine_inv`, `MProgOk.forRangeM_of_valForLoop`, `MProgOk.forRangeM_frame_ro`). `nat_loops.rs` recognizes counted `<u` / `!=` / `≤u` SSA natural loops and lowers them to `forRange` / `valForLoop` / `valFind` with `NatLoops` bridge lemmas.
- **Functional borrows, value representations, & typed `AbiSpec` bridges** ([`Functional.lean`](High/Functional.lean)): Non-separating read-only borrows `RO R P := ∃ F, R ⊢ P ∗ F` (handling overlapping or aliased `&T` inputs via persistent `.discarded` shares without manual `Dfrac` splitting) and `dq`-parametric `structOwnRO`; `ValidPtr` and address-carrying `StrRef` aligned with `RustSliceOwn`; `AbiRepr` / `LawfulAbiRepr` typeclasses (scalars, `StructCodec`, niche `Option StrRef`); `PartialInit`, `outSliceOwn`, and `OutSliceRepr` for sound early-return and capacity out-slice specs; and typed value-passing `AbiSpec` / `AbiCallOk` bridges (`functionalROAbiSpec`, `functionalMutAbiSpec`, `functionalMutRetAbiSpec`, `functionalSretAbiSpec` and `abiCallOk_functional{RO,Mut,MutRet,Sret}*`) lifting pure `StructA → StructB` contracts from `VDec.Extract` without exposing `List RWRegion` to callers.
- **Word layouts & contiguous/SIMD store coalescing** ([`StoreCoalesce.lean`](High/StoreCoalesce.lean) + [`coalesce.rs`](../../tools/arm64-decompile/src/coalesce.rs)): Relational `WordLayout` and `ByteLayout` struct representations, kernel-fast word-window tabulators (`tabulateWords`, `tabulateOptWords`, `wordsToOptBytes`), `O(1)` adjacent and zero-run store-coalescing laws (`writeRWRegions_coalesce_adjacent`, `writeRWRegions_coalesce_zero`), out-of-order and SIMD `u128`/`u256` word-window updates (`writeOptSlice_words_u128`, `writeOptSlice_words_u256`, `writeOptSlice_tabulateOptWords_{u64,u128,u256}`), and separation-logic bridges between `ptsToUninit`, `rwBytesOwn`, `PtsToU64Array`, and `WordLayout` / `ByteLayout`. `coalesce.rs` tracks byte-granularity store runs per symbolic base across scalar and SIMD (`stp x,x`, `str q`, `stp q,q`) initializations, respecting overwrites and aliasing barriers while reconstructing canonical ascending byte payloads or 8-byte word-patch windows.
- **DWARF5 enum/niche codecs & fixed `[T; N]` array lenses** ([`EnumLens.lean`](High/EnumLens.lean) + [`dwarf_enum.rs`](../../tools/arm64-decompile/src/dwarf_enum.rs)): Verified enum and niche-packed ADT codecs (`CEnumCodec`, `FlagEnumCodec`, `SingleWordNicheCodec`, `Packed2NicheCodec`, `TaggedEnumCodec`) with injectivity and bridges to `ProofLib.ABI.RustRepr` (`NicheOptionOwn`, `NicheOptionTagAt`, `NicheOptionPtrAt`, `RustSliceOwn`, `NicheResultAt`); arbitrary-stride (including non-power-of-2) fixed-length `[T; N]` array lenses (`ArrayFieldLens`, `StructArrayLens`) with `VDec.Extract.State` framing laws; and fractional spatial array predicates (`fixedArrayOwn`, `FixedArrayRepr`, `FixedVecRepr`). `dwarf_enum.rs` reads DWARF5 `DW_TAG_enumeration_type`, `DW_TAG_variant_part`, and `DW_TAG_array_type` directly from `.elf`/`.o`/`.a` via `gimli`/`object`, transparently unwraps `MaybeUninit<T>` / `ManuallyDrop<T>`, and feeds `lens_emit.rs` (`--emit-lenses` / `--emit-shared-lenses`) to emit Lean `inductive`, codec, and `ArrayFieldLens` declarations.

## 3. Quickstart & Declarative Out-of-Source Workflow

### Step 0: Preflight Check (`lean-sig doctor`) — Never Abandon VDec Over Missing Binaries

Run the 100 ms preflight before writing any machine proof:

```bash
./tools/dev/lean-sig/lean-sig doctor --build
```

`lean-sig doctor` verifies that `arm64-decompile` (`tools/target/release/arm64-decompile`), `bv-smt`, `lean-sig`, and the `ProofLib.VDec` / `ProofLib.BV` `.olean`s are built and fresh (`--build` compiles any missing or stale Rust binary in ~20 s). **Never fall back to hand-stepped `sym_step` proofs simply because `arm64-decompile` was not pre-built** or because a single atom fails to lift: run `--census` / `--plan` and use VDec on every eligible function, reserving direct `ProofLib` strictly for tiny wrappers (`< 15–35` insns) or per-atom unsupported patterns.

### Step 1: Build `VDec` and the Decompiler

```bash
timeout 600 lake -d ProofLib build --no-ansi VDec
cargo build --locked --release --manifest-path tools/Cargo.toml --bin arm64-decompile
```

### Step 2: Plan a Crate & Configure Out-of-Source Generation (`decompile.toml`)

Generated `*Decomp.lean`, `*Lenses.lean`, and `*Equiv.lean` files are **never committed to git** (`0` committed generated Proof LOC). Instead, generate a declarative `Proofs/Build/decompile.toml` with the whole-crate call-graph planner (`--plan`), which computes SCC proof waves, infers interprocedural region/stack summaries, deduplicates monomorphized clones into `[[equiv]]` entries, and emits shared crate-level struct lenses:

```bash
./tools/target/release/arm64-decompile \
  --plan \
  --atoms MyPkg/Generated/WidgetAtoms.lean \
  --roots widget_entry \
  --emit-toml MyPkg/Proofs/Build/decompile.toml

./tools/target/release/arm64-decompile \
  --config MyPkg/Proofs/Build/decompile.toml \
  --out-manifest MyPkg/.lake/vdec-manifest.txt
```

A generated `Proofs/Build/decompile.toml` declares crate-level lenses, lifted function targets, and clone equivalence certificates in one place:

```toml
base_dir = "../.."
atoms = "Generated/WidgetAtoms.lean"
out_dir = "Generated"
shared_lenses = "WidgetLenses.lean"

[[fn]]
atom = "my_fn"
fn_name = "myFn"
out = "MyFnDecomp.lean"
emit_high = true

[[equiv]]
src_atom = "my_fn"
bin_atom = "my_fn_clone"
out = "MyFnCloneEquiv.lean"
```

Lake automatically runs `arm64-decompile --config Proofs/Build/decompile.toml --out-manifest ...` during `target rustExports` (`ensureDecompiles` in [`scripts/LakeExports.lean`](../../scripts/LakeExports.lean)), writing `Generated/<Crate>Lenses.lean`, `Generated/*Decomp.lean` (plus any `<Stem>/{Meta,Shard*}.lean` shards), and `Generated/*Equiv.lean` on demand before Lean compiles `Proofs/` modules.

For ad-hoc single-function exploration, you can also invoke `arm64-decompile` directly:

```bash
./tools/target/release/arm64-decompile \
  --atoms MyPkg/Generated/WidgetAtoms.lean \
  --atom my_fn \
  --emit-high \
  --out MyPkg/Generated/MyFnDecomp.lean
```

`arm64-decompile` defaults to full-function mode (`--mode fn`), prints a concise inference summary to `stderr` (suppress with `-q`), and automatically infers the remaining metadata:

| Parameter | Automatic Inference | Explicit Override (when needed) |
| --- | --- | --- |
| `--atom-import`, `--namespace`, `--open` | Derived from `--atoms`, `--out`, and the `namespace` inside `*Atoms.lean` (falls back to `VDec.Decompiled` for stdout). | `--atom-import <Mod>`, `--namespace <Ns>`, `--open <Ns>`, `--fn-name <id>` |
| `--args`, `--ret` | Combined from DWARF (`.elf`/`.o`/`.a`/`*Index.json`, auto-discovered nearby or passed via `--dwarf`) and static CFG liveness / dead-under-void return analysis (handles `x0..x7`, `v0..v7`, `x8` `sret`, void, and 2-reg `(x0, x1)` returns). | `--args x0,x1` / `--args ""`, `--ret x0` / `--ret x0,x1` / `--ret ""` |
| Direct callees (`.call26`, `.jump26`) | Resolved per callee via: DWARF → inter-procedural analysis of sibling atoms in the same `*Atoms.lean` → built-in C/libc table → caller-site static dataflow. | `--call-sig name:a:r` or `--call-sig atom:idExpr:a:r` (only for callees needing override) |
| Indirect calls (`blr`, tail `br`) | Inferred per call site from pre-call materializable/prepared registers and post-call `x0`/`x1` reads. | `--indirect-sig <off>:a:r`, `default:a:r`, `tail:<off>:a`, `tail-default:a` |
| Escaped stack allocas | Inferred from escaped `sp`/`x29` addresses (including directly-stored stack buffers promoted from private slots) and refined with DWARF local variable sizes when available. | `--allocas off:sz,...` |
| Shallow & high-level views | Pure/state extraction (`<fn>Pure*` / `<fn>PureFuel*`) is emitted automatically whenever eligible; `--emit-high` emits unified high-level views (`<fn>High*` or `<fn>MonadicHigh*`) with expression/guard normalization, `.rodata` inlining, counted `Nat` loops, and store coalescing, and `--emit-lenses` / `--emit-shared-lenses` emits struct, `[T; N]` array, and DWARF5 enum/niche codecs. | `--emit-pure`, `--no-pure`, `--emit-monadic`, `--emit-high`, `--emit-lenses`, `--emit-shared-lenses` |
| Parallel block sharding, CFG arm splitting, & leaf mode | Single standalone module (`--shards 1`, `--mode fn`, `--max-callee-stack 0`). | `--shards N` (recommended for `≥ 40`-block cert builds), `--split-arms <DIR> [--max-arms N]` (partitions large switch/dispatcher CFGs into parallel `Common.lean`, `Arm0..ArmK.lean`, `Dispatch.lean` proof modules), `--mode leaf`, `--dwarf <path>`, `--no-dwarf` |

Supported relocations, instructions, and outputs:
- **Split PC-relative addressing**: Supports adjacent relaxable `.adrpAdd` pairs, split `.adrpPage` (tracking symbolic `.symPage` base values across instructions and block boundaries), non-adjacent `.addLo12`, and scaled `:lo12:` scalar and 128-bit SIMD memory accesses (`.ldst8Lo12`..`.ldst128Lo12`).
- **Jump tables, atomics, & SIMD memory**: Recovers Clang/LLVM `.rodata` compact/wide offset tables and inline computed-goto `switch` dispatch into `Term.switch` ([`jump_table.rs`](../../tools/arm64-decompile/src/fn_lift/jump_table.rs)); lifts acquire/release loads & stores, atomic RMWs, CAS, and LL/SC (`LDAR*`/`STLR*`/`LD<op>*`/`SWP*`/`CAS*`/`STXR*`/`DMB`) via [`FnAtomicSound.lean`](Lift/FnAtomicSound.lean); and lifts general `STR`/`STUR`/`LDP`/`STP` SIMD memory ops via [`FnSimdMemSound.lean`](Lift/FnSimdMemSound.lean).
- **Indirect calls & tail calls**: `.blr argCount retCount` lifts to `Op.callIndirect` and `.tailBr argCount` lifts to `Term.tailCallIndirect`; bind address-indexed contracts via `CalleeEnv.hasCallAddr` and `CalleeAddrOk` (or `calleeEnvOfListWithAddr` / `calleeAbiEnv_ofListWithAddr`).
- **Emitted artifacts**: `<fn>MachCFG`, `<fn>Hints`, `<fn>IR`, `<fn>_decompiled : checkFnDecompiled ... = true := by ...`, and `<fn>_all64`, plus `<fn>Pure*` / `<fn>Monadic*` / `<fn>High*` / `<fn>MonadicHigh*` and `O(N)` kernel-checked translation-validation theorems.

### Step 3: Prove `IRFnOk` and Lift to `Carbon.AbiCallOk`

When verifying directly at the `LowIR` layer (or when writing manual hooks around high-level extracted proofs), import `ProofLib.VDec.IR.Tactics` and `ProofLib.VDec.Lift.AbiBridge`, bind callees with `calleeEnvOfList` + `calleeAbiEnv_ofList`, verify the `LowIR` CFG, and lift with `liftFnAtom_abi_sound_withMaxCalleeStack` (or `liftFnAtom_abi_locs_sound` when entry arguments include FP/SIMD registers `v0..v7`):

```lean
import ProofLib.VDec.IR.Tactics
import ProofLib.VDec.Lift.AbiBridge

-- 1. Map interned SymIds from myFnMachCFG.symSigs to IRCallSpecs
@[expose] def myFnCallees (pl : LinkPlacement) : CalleeEnv :=
  calleeEnvOfList pl myFnMachCFG.symSigs [
    fun s => ∃ ..., s = abiCallSpec 2 1 (helperSpec ...),
    fun s => ∃ ..., s = abiCallSpec 1 0 (otherHelperSpec ...)]

-- 2. Verify the LowIR body using ProofLib.VDec.IR.Tactics
theorem myFn_ir_ok (pl : LinkPlacement) ... :
    IRFnOk myFnIR (myFnCallees pl) (abiCallSpec 2 1 (myFnSpec ... 0)) := by
  apply irFnOk_abi2; intro ab a0 a1
  apply irReaches_noAllocas rfl     -- omit if fn.allocas ≠ []
  ir_enter                          -- step block + normalize leading pure ops
  ir_steps                          -- auto-step pure + scalar load/store/pair ops
  ir_branch_bv hcond                -- split condBr + normalize NZCV flags without unfolding AddWithCarry
  · ...                             -- use ir_exists / ir_pure_left / ir_bupd after calls
  · ir_ret

-- 3. Lift to standard Carbon.AbiCallOk
theorem myFn_atom_ok (onExit : ProcessOutcome → Prop) (pl : LinkPlacement) ... :
    AbiCallOk onExit (pl.atomAddr my_fnAtom.id) ctx (myFnSpec ... (frameSz + mcs)) :=
  liftFnAtom_abi_sound_withMaxCalleeStack
    my_fnAtom myFnMachCFG myFnHints myFnIR (myFnCallees pl)
    (myFnSpec ... (frameSz + mcs)) 2 1 mcs
    hctx myFn_decompiled myFn_all64
    rfl rfl rfl rfl       -- hentryBin, hlocs, hrets, hstack
    {}                    -- honly : OnlyArgsRets 2 1 (myFnSpec ...)
    hcallees (myFn_ir_ok pl ...)
    (by decide)           -- optional hret : retCount ≤ 2 (pass before hcallAddr)
    hcallAddr             -- optional CalleeAddrOk (omit if no indirect blr/br calls)
```

#### Direct & Indirect Callees Cookbook
- **Direct callees (`CalleeAbiEnv`)**: Bind `myFnMachCFG.symSigs` entries with `calleeEnvOfList` + `calleeAbiEnv_1`..`calleeAbiEnv_8` or the arbitrary-arity `callee_abi_env [h0, h1, ...]` macro (using `calleeEntryOk_abi` for `.sym` targets, `calleeEntryOk_abi_atom` for `.atom id 0` targets, `calleeEntryOk_abi*_atOffsets` for multi-offset call sites, and `calleeEntryOk_data` for data symbols/tables or dead-only panic targets). In `MProgOk`, step direct/tail calls in one line via `mprog_call` (paired with `mprog_pure_left_sep` / `mprog_exists_left_sep` / `mprog_or_left_sep` and `mprog_ret_noalloca` / `mprog_ret_alloca` / `mprog_ret_frame`); in direct `LowIR`, step calls with `wpOps_call0` / `wpOps_call1` / `wpOps_call2` and normalize with `ir_abi_simp` (`abiCallPost_0..2` and `abiCallPostSret_0..2` are also `@[simp]`).
- **Indirect `blr` / tail `br` callees (`CalleeAddrOk`)**: Build the environment with `calleeEnvOfListWithAddr pl myFnMachCFG.symSigs [...] (fun target s => target = ... ∧ ∃ ..., s = abiCallSpecAddr a r (calleeSpec ...))`. Indirect entries **must** use `abiCallSpecAddr` (not `abiCallSpec`) so `calleeAddrOk_abi` discharges `CalleeAddrOk`; pair with `callee_abi_env_with_addr [...]` (or `calleeAbiEnv_ofListWithAddr`) for the direct entries, step indirect calls in IR with `wpOps_callIndirect0` / `wpOps_callIndirect1` / `wpOps_callIndirect2` + `ir_abi_simp`, and pass `(hcallAddr := ...)` to `liftFnAtom_abi_sound*`.
- **Choosing `MProgOk` vs. direct `LowIR` (`IRFnOk`)**: Use `MProgOk` (`mprog_call`, `mprog_step`, `evalMProgPure_*_rw_singleton`, `MProgOk.extract_ro_readStateMem16`) for shallow extracted call chains, escaped stack `allocas`, and `.rodata`-table SIMD kernels; prefer direct `IRFnOk` (`ir_steps`, `wpOps_call*`) for glue functions mixing multiple out-pointers with stateful allocator/interface contracts or custom mid-block separation-logic invariants.

**Core `ProofLib.VDec.IR.Tactics` cheatsheet**:
- `ir_enter`: steps `IRReaches.step` into the current block and normalizes leading pure ops.
- `ir_steps`: repeats `ir_step_mem` across straight-line pure ops and scalar/pair loads & stores (including `.X64`/`.W32`/`.H16`/`.B8` stores directly into `ptsToUninit`, auto-framing via `sep_perm` and reducing `Val.as64`/`Val.as32`), stopping cleanly at `.call`, `.callIndirect`, slice memory ops, `.undef64`, or terminators.
- `ir_pure`: reduces leading pure ops and `envGet` lookups in `O(N)` without unfolding memory ops.
- `ir_bv` / `ir_bv at h`: closed `simp only` normalizer for `LowIR` width casts (`truncate`/`zeroExtend`), low-bit masks, and AArch64 flag comparisons (`subPState` `CC`/`CS`/`HI`/`LS` and `logicalPState` `EQ`/`NE`).
- `ir_abi_simp`: normalizes `abiCallSpec` / `abiCallSpecSret` / `abiCallSpecAddr` pre- and postconditions (`abiCallPre_0..8`, `abiCallPreSret_0..8`, `abiCallPost_0..2`, `abiCallPostSret_0..2`, `abiCallPostAddr_*`, `regsOfArgs_0..8`, `regsOfArgsSret_0..8`) without hitting recursion limits.
- `ir_branch h` / `ir_branch_bv h`: splits `condBr` into taken (`h : cond = true`) and not-taken (`h : cond = false`) arms; `ir_branch_bv` additionally normalizes `ConditionHolds` on `subPState` and `logicalPState` without unfolding `AddWithCarry`.
- `ir_exists pat` / `ir_pure_left pat` / `ir_bupd` / `ir_conseq` / `ir_conseq Q`: mid-block structural rules inside `wpOps` (`ir_exists` and `ir_pure_left` accept arbitrary `rcasesPat` patterns such as `h`, `_`, `⟨a, b⟩`, `rfl`; `ir_conseq Q` applies `wpOps.conseq (Q := Q)`).
- `ir_undef x`: introduces a universally quantified `BitVec 64` for `Op.undef64` at conditional merge points.
- `ir_load8_u32_byte`, `ir_load16_u32_slice`, `ir_load32_u32_slice`, `ir_load64_slice`, `ir_loadPair64_slice`, `ir_store8_byte`, `ir_store16_slice`, `ir_store32_slice`, `ir_store64_slice`, `ir_loadD_slice`: typed slice memory steps over `ptsTo base dq bs`.
- `ir_pull_frame` / `ir_frame` / `ir_ret`: pull a focused atom to the front of a `SepProp` (`sep_perm` / `sep_cancel`), close residual framing, and discharge `ret` terminator goals.

## 4. Automated Proof Workflows

### Automated Translation Validation (`--prove-equiv --z3-check`)

Prove cross-optimization or monomorphized-clone equivalence between a verified reference atom (`--src-atom`) and an optimized target atom (`--atom`), then transfer `Carbon.AbiCallOk` in one line via [`ProofLib/VDec/Transfer/AutoEquiv.lean`](Transfer/AutoEquiv.lean):

```bash
./tools/target/release/arm64-decompile \
  --prove-equiv --z3-check \
  --src-atoms MyPkg/Generated/WidgetO1Atoms.lean --src-atom my_fn \
  --atoms MyPkg/Generated/WidgetO3Atoms.lean --atom my_fn \
  --src-decomp-import MyPkg.Generated.MyFnO1Decomp \
  --bin-decomp-import MyPkg.Generated.MyFnO3Decomp \
  --out MyPkg/Generated/MyFnEquiv.lean
```

`--z3-check` runs a fast off-kernel Z3 SMT-LIB2 equivalence pre-check (failing early with a counterexample when two binaries diverge) before [`equiv_emit.rs`](../../tools/arm64-decompile/src/equiv_emit.rs) emits a zero-TCB Lean 4 certificate classified into one of six kernel-checked `AutoEquiv` strategies:
- **`AcyclicPure`**: pure/read-only acyclic equality discharged by `vdec_tv_pure` (`liftFnAtom_autoEquiv_pure*`).
- **`LockstepLoop`**: matching loop structures proved via `sim_whileStepM_lockstep` / `sim_whileStepM_lockstep_fuel`.
- **`LicmHoist`**: read-only loop-invariant code motion proved via `sim_licm_hoist_whileStepM_ro` / `sim_licm_hoist_forRangeM_ro`.
- **`LoopUnroll`**: `k`-way loop unrolling (`k ∈ {2, 4, 8}`, with optional epilogue loop) proved via `sim_forRangeM_unroll_k_auto`.
- **`CalleeInline`**: direct callee inlining proved via `sim_inline_callee_auto` / `sim_inline_callee_bind`.
- **`StructuralMProg`**: general monadic `MProg` refinement (stores, allocas, atomics, calls) discharged by `vdec_tv_mprog` (`liftFnAtom_autoEquiv_monadic*`).

### Loop-Invariant Synthesis (`--synth-invariants --emit-skeleton`)

For cyclic functions, combine `--synth-invariants` with `--emit-skeleton` (or `--skeleton-out`) to synthesize candidate loop invariants and decreasing termination measures automatically:

```bash
./tools/target/release/arm64-decompile \
  --atoms MyPkg/Generated/WidgetAtoms.lean \
  --atom my_loop \
  --emit-high --synth-invariants \
  --skeleton-out MyPkg/Proofs/MyLoopProof.lean
```

[`inv_synth.rs`](../../tools/arm64-decompile/src/inv_synth.rs) executes the lifted `IrFn` CFG on deterministic concrete inputs to mine candidate invariants over SSA block arguments and DWARF struct fields, filters them through an incremental two-phase Z3 Houdini inductiveness loop (`--no-z3` switches to trace-only mode), and injects surviving `<fn>LoopInv_blk*` predicates and `<fn>LoopMeas_blk*` termination measures directly into the generated proof skeleton. Every synthesized definition is plain Lean 4 checked strictly by the Lean kernel via `VDec.High.whileFuel_inv` or `VDec.Transfer.whileStepM_ok`.

### Fast Interactive Loop (`lean-sig daemon` + `bv-discharge --vdec`)

Pair the persistent `lean-sig` LSP daemon with parallel zero-TCB bitvector obligation discharge for sub-second interactive proof iteration:

```bash
# 1. Start and warm the per-package LSP daemon once
./tools/dev/lean-sig/lean-sig daemon start --warm MyPkg/Proofs/MyFnProof.lean

# 2. Sub-0.5s incremental declaration check (falls back transparently to cold check)
./tools/dev/lean-sig/lean-sig check MyPkg/Proofs/MyFnProof.lean --lsp --decl myFn_ir_ok
```

Warm `--lsp --decl` checks average **`~0.29s`** median vs **`~5.7s`** cold (**`19.5×`** speedup) with bounded daemon RSS.

For arithmetic- or bit-manipulation-heavy skeletons, generate `bv_oracle` placeholders and discharge them in parallel into zero-TCB kernel tactics (`vdec_bv_solve_fast`, `vdec_tv_pure`, `vdec_bv_solve`, `bv_solve`, `bv_omega`, `omega`):

```bash
# 1. Emit a proof skeleton with bv_oracle holes
./tools/target/release/arm64-decompile \
  --atoms MyPkg/Generated/WidgetAtoms.lean \
  --atom my_fn \
  --emit-high --emit-skeleton --bv-oracle \
  --skeleton-out MyPkg/Proofs/MyFnProof.lean

# 2. Discharge obligations in parallel and splice kernel-checked tactics back in
./tools/dev/lean-sig/lean-sig bv-discharge MyPkg/Proofs/MyFnProof.lean \
  --vdec --workers 4 --apply
```

## 5. Adoption Rubric (`ProofLib.VDec` vs. Direct `ProofLib`)

Measured on live checked-in production drop-in ports (`10` functions across `4` packages, `241` instructions total) and a controlled blind A/B evaluation (`4` previously unproved C functions, `134` instructions total, paired fresh agents on identical `AbiSpec` contracts); see `docs/vdec-eval-report.md` for the complete per-function tables and methodology.

| Workload Class | Manual Proof LOC vs. Direct `ProofLib` | Incremental Check Speedup | Blind A/B Wall-Clock Speedup | Recommendation |
| --- | --- | --- | --- | --- |
| Pure / read-only DAGs & loops via **`VDec.Extract`** (`--emit-pure` / `evalPureFuel`) | **`2.0×–4.8×` smaller** (`−50%` to `−79%`; `−33%` to `−42%` below manual `LowIR`) | **`2.0×–3.4×` faster** (`2.4s–2.5s` incremental) | — | **Use `VDec.Extract`** (zero manual IR/assembly stepping; pure Lean proof) |
| Disjoint read-write DAGs & loops via **`VDec.Extract.State*`** (`--emit-pure` / `evalStateFuel`) | **`1.7×–2.8×` smaller** (`−40%` to `−64%` vs manual; `−40%` to `−53%` below manual `LowIR`) | **`1.1×–1.7×` faster** (`1.6×–1.9×` faster `lake build`) | — | **Use `VDec.Extract.StateBridge`** (zero separation logic inside loops/blocks) |
| NEON SIMD / register-heavy loops | **`1.8×` smaller** machine proof (`−29%–31%` total file LOC) | **`1.8×–2.2×` faster** | — | **Use `VDec`** |
| Multi-call framed functions (callee-saved spills + loop) | **Parity** (eliminates frame/spill threading) | **`1.8×` faster** | **`1.80×` faster** | **Use `VDec`** |
| Unrolled / multi-block loops (`≥ 25` insns, rodata) | **`1.6×–2.2×` smaller** (`−39%` to `−54%` manual LOC) | **`1.5×` faster** | **`1.11×` faster** | **Use `VDec.Extract`** (read-only) or **`VDec`** (mutating) |
| Multi-function helper modules (`5` helpers: loops, frames, slices) | **`−15%` to `−50%`** manual LOC | **`1.7×–3.4×` faster** | — | **Use `VDec.Extract` / `VDec`** |
| Small frameless mutating loops & branching lookups (`9–20` insns) | `−11%` to `+35%` (depends on ABI bridge overhead) | **`1.2×–1.8×` faster** | **`1.36×–1.50×` faster** | **Use `VDec`** for loops/branches; **Direct `ProofLib`** for tiny straight-line glue (`< 15` insns) |

Key measured properties:
- **Production drop-in impact**: Across live checked-in production ports spanning `11` functions (`7` proof modules, up to `222` instructions and `4` nested loops), `VDec` + `VDec.Extract` cut manual proof LOC by **`2.0×–4.8×`** on pure and read-only functions (including a further **`33%–42%`** cut over manual `LowIR` proofs), sped up incremental `lean-sig check` by **`2.3×+`**, and preserved byte-identical `AbiCallOk` signatures with `0` edits to `Spec/`, `Theorems/`, or callers.
- **Cross-optimization proof transfer**: For pure and read-only functions, [`CrossOpt/ClassifyTests.lean`](../Testing/VDec/CrossOpt/ClassifyTests.lean) and [`CrossOpt/ScoreTests.lean`](../Testing/VDec/CrossOpt/ScoreTests.lean) transfer `AbiCallOk` across `-O1`/`-Oz` and `-O3` via pure Lean equality, while [`AutoEquivTests.lean`](../Testing/VDec/AutoEquivTests.lean) automates cross-optimization transfer for lockstep loops, read-only LICM hoisting, arbitrary-trip-count `k`-way unrolling, callee inlining, and monadic `MProg` refinement.
- **New-proof acceleration (blind A/B)**: Across `4` previously unproved C functions (`15–66` insns), fresh agents using `VDec` beat manual `ProofLib` on **`4/4`** benchmarks in wall-clock proving time (**`1.36×` faster** aggregate, `−26.7%` time, `−20.4%` agent turns) and **`4/4`** in incremental check time (**`1.69×` faster** aggregate, `30.24s` vs `51.11s`), with cold kernel-cert + proof build time at parity (`51.28s` vs `51.11s`).
- **Peak RSS**: Kernel certificates (`decide +kernel`) and `LowIR` proofs both stay at **`1.5–1.9 GiB`** fresh-worker `VmHWM` (`−101` to `−107 MiB` lower than direct `ProofLib` on large SIMD modules).

### When to Prefer Direct `ProofLib`
- **Tiny glue functions (`< 15` instructions)**: a straight-line `sym_steps` + `sym_ret` proof in `ProofLib` is shorter than maintaining a separate `*Decomp.lean` entry and `CalleeEnv`.
- **Non-structural compiler rewrites on stateful functions**: while `VDec.Transfer.AutoEquiv` (`--prove-equiv`) automates lockstep loops, read-only LICM hoisting, `k`-way unrolling, callee inlining, and structural `MProg` refinement, aggressive non-structural CFG rewrites on mutating/call-heavy functions can still require manual simulation lemmas or direct `ProofLib` proofs.
- **Unsupported instructions & frames**: functions requiring floating-point scalar/vector arithmetic (`fadd`/`fmul`/`fcvt`) or dynamic variable-length stack frames (`alloca` / VLA) not modeled in [`FnLift.lean`](Lift/FnLift.lean) should be proved directly in `ProofLib` (and can be called seamlessly from `VDec` callers via `AbiCallOk`).

## 6. Measured Performance & Scaling Benchmarks

All metrics below are measured end to end with zero TCB edits and strict `[propext, Classical.choice, Quot.sound]` axiom pins:

| Benchmark / Scaling Gate | Workload | Measured Result |
| --- | --- | --- |
| **Corpus lift coverage** (`--census-default`) | `10`-suite production corpus (`1,028` atoms, `115,247` insns) | **`936/1,028` atoms (`91.1%`)**, **`87,125/115,247` insns (`75.6%`; `84.5%` of compiled AAPCS64 code)** |
| **Unified `--emit-high` coverage** | All lifted atoms in the `10`-suite production corpus | **`936/936` lifted atoms (`100%`)** across pure, state-passing, and monadic high-level views |
| **Struct-lens scaling** (`StructSchema` + `writeOptPatches`) | `50`-field struct | **`2.78 ms`** kernel check (`O(F)` sorted schema & patch codec) |
| **Relocation-heavy kernel cert** (`FnCert` cursor) | `200`-reloc basic block | **`0.82s`** `decide +kernel` check (`O(N + \|relocs\|)` cursor) |
| **Large cyclic CFG emission** | `40`-block cyclic CFG | **`0` `mutual` blocks** (structured loop emission) |
| **Loop-invariant synthesis** (`--synth-invariants`) | Real `-O2` mutating C loops | **`66–95 ms`/loop** (concrete trace mining + incremental two-phase Z3 Houdini pre-filter) |
| **Incremental LSP checking** (`lean-sig daemon`) | Warm `--lsp --decl` vs cold check | **`294 ms` median** (**`19.5×` faster** than `5,723 ms` cold; **`1.19 GiB`** peak RSS) |
| **Whole-crate planning & out-of-source build** (`--plan` + `--config`) | `18`-function multi-wave C crate | **`16/16` reachable atoms lifted**, **`2` clones deduplicated**, **`0` committed `*Decomp.lean` LOC** |
| **Full-stack compiler-pass capstone** ([`CompilerCapstoneTests.lean`](../Testing/VDec/CompilerCapstoneTests.lean)) | `29`-function (`936` `-O2` insns) C bytecode IR optimizer (`5` SCC waves, `10`-arm jump table, SC atomic, mutating pass loops, `3` lane clones) | `--plan` **`0.03s`** (`26/27` = **`96.3%`** lifted, `2` clones deduplicated); `--config` **`0.36s`** (`29` out-of-source files / `23,134` generated LOC, **`0` committed generated LOC**); Z3 Houdini **`123–445 ms`** (`7–8` inductive invariants/loop); warm `--lsp --decl` **`0.368s` median** (`0.055s` Lean, **`32×`** faster than cold; `1.14 GiB` worker RSS) |
