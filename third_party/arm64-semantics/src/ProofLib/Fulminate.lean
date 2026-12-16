/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public meta import ProofLib.Fulminate.Contract

/-!
# Clean-Slate `AtomSep` Fulminate Compiler (`ProofLib.Fulminate`)

- **Layer / Role**: Untrusted dynamic invariant & contract compiler (`ProofLib.Fulminate`, `0` TCB
  LOC, zero `Iris` imports).
- **Purpose**: Umbrella module re-exporting `ProofLib.Fulminate.{IR, Pure, Sep, Contract}` and
  providing user-facing Lean commands:
  - `#fulminate_check <decl1> <decl2> ...`: compiles pure invariants, `Carbon.SepProp` spatial
    predicates, curried `Carbon.AbiSpec` contracts, and `@[fulminate_loop]` cutpoints into Rust
    targeting `fulminate_rt`, reporting any unsupported constructs (e.g., bare `-∗` without
    `@[fulminate_extern]`) as elaboration errors and logging the generated Rust source.
  - `#fulminate_compile [<decl1>, <decl2>, ...] to "<path.rs>"`: compiles the listed declarations
    and writes a license-headed Rust module to `<path.rs>`.
-/

public meta section

set_option autoImplicit false

namespace Carbon.Fulminate

open Lean Elab Command Meta

/-- Resolve an identifier syntax node to a fully-qualified `Name` in the current environment. -/
private def resolveFulminateDecl (id : Ident) : CommandElabM Name :=
  liftTermElabM <| Lean.Elab.realizeGlobalConstNoOverloadWithInfo id

/-- Dry-run Fulminate compilation and print the generated Rust module via `logInfo`. -/
elab "#fulminate_check " ids:ident+ : command => do
  let mut names : Array Name := #[]
  for id in ids do
    names := names.push (← resolveFulminateDecl id)
  let rustSrc ← liftTermElabM <| compileDeclsToRust names false
  logInfo m!"{rustSrc}"

/-- Compile declarations with Fulminate and write the generated Rust module to `path`. -/
elab "#fulminate_compile " "[" ids:ident,* "]" " to " path:str : command => do
  let mut names : Array Name := #[]
  for id in ids.getElems do
    names := names.push (← resolveFulminateDecl id)
  let rustSrc ← liftTermElabM <| compileDeclsToRust names true
  let outPath := System.FilePath.mk path.getString
  if let some parent := outPath.parent then
    IO.FS.createDirAll parent
  IO.FS.writeFile outPath rustSrc
  logInfo m!"Fulminate: wrote {rustSrc.length} bytes ({names.size} target(s)) to `{outPath}`"

/-- Compile declarations with Fulminate and assert that every expected substring appears in the
    generated Rust output (useful for regression tests and compilation smoke checks). -/
elab "#fulminate_assert " "[" ids:ident,* "]" " contains " "[" needles:str,* "]" : command => do
  let mut names : Array Name := #[]
  for id in ids.getElems do
    names := names.push (← resolveFulminateDecl id)
  let rustSrc ← liftTermElabM <| compileDeclsToRust names false
  for needleStx in needles.getElems do
    let needle := needleStx.getString
    if (rustSrc.splitOn needle).length <= 1 then
      throwError "Fulminate assertion failed: expected substring `{needle}` in generated Rust:\n{rustSrc}"

end Carbon.Fulminate
