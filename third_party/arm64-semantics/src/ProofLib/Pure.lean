/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Arm64.Trusted.Pure
public import ProofLib.Pure.Align
public import ProofLib.Pure.Bytes
public import ProofLib.Pure.Slice
public import ProofLib.Pure.Ascii
public import ProofLib.Pure.SimdLanes
public import ProofLib.Pure.Protobuf

/-!
# Untrusted Pure Proof Library Umbrella (`ProofLib.Pure`)

- **Layer / Role**: Untrusted pure proof library barrel (`ProofLib.Pure`, `Init` +
  `Arm64.Trusted.Pure` only, enforced by `pure-import-boundary`).
- **Purpose**: Re-exports `Arm64.Trusted.Pure` together with `ProofLib.Pure.{Align, Bytes, Slice,
  Ascii}` (`namespace Carbon.Pure`) for use by pure functional models (`**/Proofs/Pure/**`) and
  higher-level `ProofLib` layers without importing AArch64 ISA/Process state or separation logic.
-/

@[expose] public section
