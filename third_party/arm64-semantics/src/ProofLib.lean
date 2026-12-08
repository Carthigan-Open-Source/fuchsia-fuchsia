/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Meta.Compat
public import ProofLib.Pure
public import ProofLib.Solvers
public import ProofLib.Logic
public import ProofLib.Core.ObjUnit
public import ProofLib.Specs.Allocator
public import ProofLib.BV.SimdEval
public import ProofLib.BV.MemEval
public import ProofLib.BV.Atomics
public import ProofLib.BV.Solve
public import ProofLib.BV.SliceSmt
public import ProofLib.BV.LimbSmt
public import ProofLib.BV.SmtOracle
public import ProofLib.Sep.Tree
public import ProofLib.Sep.Tactics
public import ProofLib.Sep.Focus
public import ProofLib.Sep.Array
public import ProofLib.Sep.StackFrame
public import ProofLib.ABI.Sret
public import ProofLib.ABI.StructPack
public import ProofLib.ABI.RodataReloc
public import ProofLib.ABI.RustRepr
public import ProofLib.Codec
public import ProofLib.SymExec.FnRegistry
public import ProofLib.SymExec.Stepper
public import ProofLib.SymExec.BlockChunk
public import ProofLib.SymExec.InvFrame
public import ProofLib.ABI.DeriveFnSpecs
public import ProofLib.Process.ElfInit
public import ProofLib.Process.StaticCarve

/-!
# Clean-Slate Program Logic, Relocation-Native Symbolic Execution, & ELF Linking (`ProofLib`)

Top-level umbrella module for Arm D's compositional verification infrastructure:
- `ProofLib.Pure`: ISA-free pure byte, alignment, slice, SIMD lane, and wire-format helpers.
- `ProofLib.Solvers`: deterministic non-BV, non-SMT pure solvers (`list_solve`, `list_norm`, `nat_ring`, `nat_divmod`, `cond_norm`, `cond_solve`, `cond_solve!`, `list_sum_solve`, `enc_cursor_solve`, `cursor_solve`, `enc_cursor_norm`).
- `ProofLib.Logic`: strictly sealed `SepProp`, `Dfrac` ownership, `Reaches`, syscall specs, and `AbiCallOk`.
- `ProofLib.Core.ObjUnit`: per-atom `CodeAtomLoaded` / `RODataAtomLoaded` / `GotSlotFrozen` / `VeneerLoaded` assertions and relocation-native steppers.
- `ProofLib.Specs.Allocator`: existential allocator interface `AllocIface`.
- `ProofLib.BV.MemEval`: total pure GPR/SIMD memory evaluator and subslice `Reaches` steppers.
- `ProofLib.BV.Atomics`: pure LSE atomic RMW (`CAS*`, `SWP*`, `LD<op>*`) and `STXR*`/`STLXR*` evaluators and subslice `Reaches` steppers.
- `ProofLib.Sep.Tactics`: reflected `sepBig` spatial tactics (`sep_perm`, `sep_cancel`, `sep_frame`, `sep_rw`, `sep_apply`).
- `ProofLib.ABI.RustRepr`: canonical `rustc` pointer/niche layout predicates (`RustSliceOwn`, `RustVecOwn`, `NicheOptionOwn`, `NicheResultAt`) and `.rodata` jump-table dispatch (`sym_br_table`).
- `ProofLib.Codec`: separation-logic wire-cursor invariants and steppers (`ProofLib.Codec.Prost`).
- `ProofLib.SymExec.FnRegistry`: `@[fn_spec]` callee contract registry and `#check_fn_specs` completeness lint.
- `ProofLib.SymExec.Stepper`: `MachineRegs.mk`-normalizing symbolic execution (`sym_step`, `sym_stxr`, `sym_steps`, `sym_branch`, `sym_call`, `sym_jump`, `sym_stack_alloc`, `sym_stack_free`, `sym_ret`).
- `ProofLib.SymExec.BlockChunk`: isolated `Reaches.cut_at` chunked symbolic execution (`sym_chunk_steps`, `sym_cuts`, `sym_block_chunks`) and AdvSIMD lane bridges.
- `ProofLib.Process.ElfInit`: `ElfRunsTo` / `ElfCorrect` / `ElfSafe` adequacy, disjoint `memPool` carving, and `ExecveStackLayout`.
-/
