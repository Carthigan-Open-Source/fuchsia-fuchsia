/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Dsl.SepLogic
public import Specs.Dsl.Core
public import Specs.Dsl.Linux
public import Specs.Dsl.RustAbi
public import Specs.Dsl.Abi
public import Specs.Dsl.CType

/-!
# Opt-In User-Readable Specification DSL (`Specs.Dsl`)

Umbrella module re-exporting the ground separation logic (`Specs.Dsl.SepLogic`), OS- and
ABI-parametric subroutine Hoare specifications (`Specs.Dsl.Core`), Linux user-space subroutine
and ELF library wrappers (`Specs.Dsl.Linux`), Rust ABI encoders (`Specs.Dsl.RustAbi`),
`c_spec` / `rust_spec` macros (`Specs.Dsl.Abi`), and ownership-typed `c_type_spec` /
`rust_type_spec` surface (`Specs.Dsl.CType`).

Zero `ProofLib` or `Iris` imports; gated by `LIBRARY_SPEC_MODULES` in `tools/tcb-map` so
whole-process campaigns incur zero TCB expansion.
-/

set_option autoImplicit false

@[expose] public section

end
