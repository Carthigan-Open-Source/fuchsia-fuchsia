/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.VDec.Extract.GotBridge
public import ProofLib.VDec.Extract.LiftMacro
public import ProofLib.VDec.Extract.Oracle
public import ProofLib.VDec.Extract.RWArray
public import ProofLib.VDec.High.EnumLens
public import ProofLib.VDec.High.Functional
public import ProofLib.VDec.High.LangCxx
public import ProofLib.VDec.High.LoopCtx
public import ProofLib.VDec.High.NatLoops
public import ProofLib.VDec.High.Norm
public import ProofLib.VDec.High.Rodata
public import ProofLib.VDec.High.StoreCoalesce
public import ProofLib.VDec.Lift.FnCert
public import ProofLib.VDec.Lift.LeafSound
public import ProofLib.VDec.Transfer.AutoEquiv
public import ProofLib.VDec.Transfer.CallLoop
public import ProofLib.VDec.Transfer.CrossOpt
public import ProofLib.VDec.Transfer.Functionalize
public import ProofLib.VDec.Transfer.MemIntrinsics
public import ProofLib.VDec.Transfer.MonoReuse
public meta import ProofLib.VDec.Extract.LiftMacro
public meta import ProofLib.VDec.High.Norm
public meta import ProofLib.VDec.High.Rodata
public meta import ProofLib.VDec.High.StoreCoalesce
public meta import ProofLib.VDec.Transfer.AutoEquiv
public meta import ProofLib.VDec.Transfer.CrossOpt

/-!
# Verified Decompilation Umbrella (`ProofLib.VDec`)

- **Layer / Role**: Untrusted verified decompilation framework (`VDec` precompiled library,
  `libprooflib_ProofLib_VDec.so`).
- **Purpose**: Single plugin root for `ProofLib.VDec.*`, covering kernel-checked AArch64-to-LowIR
  lifting (`Lift`), shallow pure/state/monadic extraction (`Extract`), High-IR normalization and
  DWARF/language kits (`High`), and relational proof transfer (`Transfer`).
-/
