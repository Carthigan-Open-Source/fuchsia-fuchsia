/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Codec.Prost

/-!
# Wire-Format Codec Steppers & Cursor Invariants (`ProofLib.Codec`)

- **Layer / Role**: Untrusted proof infrastructure umbrella (`ProofLib:Proof`, zero `Iris` imports).
- **Purpose**: Re-exports separation-logic slice-cursor invariants and steppers for wire-format
  decoders and encoders (`ProofLib.Codec.Prost`).
-/
