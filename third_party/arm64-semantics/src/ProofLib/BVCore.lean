/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.BV.Solve
public import ProofLib.BV.SliceSmt
public import ProofLib.BV.LimbSmt
public import ProofLib.BV.SmtOracle
public import ProofLib.BV.SimdEval
public meta import ProofLib.BV.Solve
public meta import ProofLib.BV.SliceSmt
public meta import ProofLib.BV.LimbSmt
public meta import ProofLib.BV.SmtOracle

/-!
# Standalone Precompiled Bit-Vector & Pure ISA Evaluation Umbrella (`ProofLib.BVCore`)

- **Layer / Role**: Untrusted bit-vector decision procedures and pure AArch64 register/SIMD
  evaluators (`ProofLibBV`, zero `Iris`, `SepProp`, or `Arm64.Trusted.Process` imports).
- **Purpose**: Single plugin root for the `ProofLibBV` precompiled library
  (`libprooflib_ProofLib_BVCore.so`), re-exporting `bv_solve`, `bv_kernel`, `bv_smt`,
  `slice_smt`, `limb_smt`, `smt_oracle`, and pure register/SIMD instruction evaluators
  (`EvalPure`, `SimdEval`) without pulling in separation logic or OS process state.
-/
