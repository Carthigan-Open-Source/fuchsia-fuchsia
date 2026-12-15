/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Executable runtime test (`lean_test`) cross-checking Lean's `FidlgenCurry.Ir.parse`
and `extractJsonSelectors` on the LIVE raw JSON text of all three canonical Fuchsia
`*.fidl.json` files (`echo.fidl.json`, `fuchsia_examples.fidl.json`,
`fuchsia_io.fidl.json`):

1. Confirms `Ir.parse <jsonText>` produces an `IrLibrary` identical (via `reprStr`)
   to the kernel-verified `RealIrData` AST constants (`echoIr`, `fuchsiaExamplesIr`,
   `fuchsiaIoIr`), eliminating any possibility of drift between disk JSON and kernel
   proofs.
2. Confirms `extractJsonSelectors` extracts the exact `@selector` maps (including
   `fuchsia.io/Directory.Open` → `"fuchsia.io/Directory.Open3"`).
3. Runs `validateIrLayouts`, `validateIrOrdinalsWith`, and `lowerIrToSchema` end to end
   on the freshly parsed JSON documents and verifies fail-closed rejection on tampered
   JSON inputs.
-/
import Lean.Data.Json
import tools.fidl.fidlgen_curry.ir.Ir
import tools.fidl.fidlgen_curry.schema.Lower
import tools.fidl.fidlgen_curry.verify.Sha256
import tools.fidl.fidlgen_curry.verify.LayoutCheck
import tools.fidl.fidlgen_curry.verify.RealIrData

open FidlgenCurry.Ir
open FidlgenCurry.Lower
open FidlgenCurry.Verify.Sha256
open FidlgenCurry.Verify.LayoutCheck
open FidlgenCurry.Verify.RealIrData

private def check (label : String) (cond : Bool) : IO Unit := do
  if !cond then
    throw (IO.userError s!"FAIL: {label}")

private def checkLiveFixture (name jsonText : String) (expectedIr : IrLibrary)
    (expectedSelectors : SelectorMap) : IO Unit := do
  let j ← match Lean.Json.parse jsonText with
    | .ok v => pure v
    | .error e => throw (IO.userError s!"{name}: Json.parse failed: {e}")
  let parsed ← match parseLibrary j with
    | .ok lib => pure lib
    | .error e => throw (IO.userError s!"{name}: parseLibrary failed: {e}")
  check s!"{name}: Ir.parse matches kernel AST" (reprStr parsed == reprStr expectedIr)
  let sels ← match extractJsonSelectors j with
    | .ok s => pure s
    | .error e => throw (IO.userError s!"{name}: extractJsonSelectors failed: {e}")
  check s!"{name}: extractJsonSelectors matches expected" (sels == expectedSelectors)
  match validateIrLayouts parsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"{name}: validateIrLayouts failed: {e}")
  match validateLayoutHints parsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"{name}: validateLayoutHints failed: {e}")
  match validateIrOrdinalsWith sels parsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"{name}: validateIrOrdinalsWith failed: {e}")
  match lowerIrToSchema parsed with
  | .ok _ => pure ()
  | .error e => throw (IO.userError s!"{name}: lowerIrToSchema failed: {e}")
  IO.println s!"PASS live fixture: {name} (selectors = {sels.length})"

def main : IO UInt32 := do
  checkLiveFixture "echo.fidl.json" echoJsonText echoIr echoSelectors
  checkLiveFixture "fuchsia_examples.fidl.json" fuchsiaExamplesJsonText
    fuchsiaExamplesIr fuchsiaExamplesSelectors
  checkLiveFixture "fuchsia_io.fidl.json (Openable slice)" fuchsiaIoJsonText fuchsiaIoIr fuchsiaIoSelectors
  -- Full unsliced `fuchsia.io` + `fuchsia.unknown` live validation across all protocols & types.
  let unkJson ← match Lean.Json.parse fuchsiaUnknownJsonText with
    | .ok v => pure v
    | .error e => throw (IO.userError s!"fuchsia.unknown Json.parse failed: {e}")
  let unkLib ← match parseLibrary unkJson with
    | .ok lib => pure lib
    | .error e => throw (IO.userError s!"fuchsia.unknown parseLibrary failed: {e}")
  let unkSels ← match extractJsonSelectors unkJson with
    | .ok s => pure s
    | .error e => throw (IO.userError s!"fuchsia.unknown extractJsonSelectors failed: {e}")
  match validateIrLayouts unkLib with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"fuchsia.unknown validateIrLayouts failed: {e}")
  match validateIrOrdinalsWith unkSels unkLib with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"fuchsia.unknown validateIrOrdinalsWith failed: {e}")
  let ioFullJson ← match Lean.Json.parse fuchsiaIoFullJsonText with
    | .ok v => pure v
    | .error e => throw (IO.userError s!"fuchsia.io full Json.parse failed: {e}")
  let ioFullParsed ← match parseLibrary ioFullJson with
    | .ok lib => pure { lib with deps := [unkLib.toDep] }
    | .error e => throw (IO.userError s!"fuchsia.io full parseLibrary failed: {e}")
  check "fuchsia.io full: composed selectors require dependency JSON"
    (!(extractJsonSelectors ioFullJson).isOk)
  let ioFullSels ← match extractJsonSelectors ioFullJson [unkJson] with
    | .ok s => pure s
    | .error e => throw (IO.userError s!"fuchsia.io full extractJsonSelectors failed: {e}")
  match validateIrLayouts ioFullParsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"fuchsia.io full validateIrLayouts failed: {e}")
  match validateLayoutHints ioFullParsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"fuchsia.io full validateLayoutHints failed: {e}")
  match validateIrOrdinalsWith ioFullSels ioFullParsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"fuchsia.io full validateIrOrdinalsWith failed: {e}")
  match lowerIrToSchema ioFullParsed with
  | .ok _ => pure ()
  | .error e => throw (IO.userError s!"fuchsia.io full lowerIrToSchema failed: {e}")
  IO.println s!"PASS live fixture: full fuchsia.io + fuchsia.unknown (protocols = {ioFullParsed.protocols.length}, selectors = {ioFullSels.length})"
  checkLiveFixture "conformance.fidl.json (resource tables & flexible resource unions)"
    conformanceResourcesJsonText conformanceResourcesIr conformanceResourcesSelectors
  -- Full unsliced `conformance.fidl.json` live validation (including recursive structs/vectors/tables/unions & LargeArrays).
  let confFullJson ← match Lean.Json.parse conformanceFullJsonText with
    | .ok v => pure v
    | .error e => throw (IO.userError s!"conformance full Json.parse failed: {e}")
  let confFullParsed ← match parseLibrary confFullJson with
    | .ok lib => pure lib
    | .error e => throw (IO.userError s!"conformance full parseLibrary failed: {e}")
  let confFullSels ← match extractJsonSelectors confFullJson with
    | .ok s => pure s
    | .error e => throw (IO.userError s!"conformance full extractJsonSelectors failed: {e}")
  match validateIrLayouts confFullParsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"conformance full validateIrLayouts failed: {e}")
  match validateLayoutHints confFullParsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"conformance full validateLayoutHints failed: {e}")
  match validateIrOrdinalsWith confFullSels confFullParsed with
  | .ok () => pure ()
  | .error e => throw (IO.userError s!"conformance full validateIrOrdinalsWith failed: {e}")
  match lowerIrToSchema confFullParsed with
  | .ok _ => pure ()
  | .error e => throw (IO.userError s!"conformance full lowerIrToSchema failed: {e}")
  IO.println s!"PASS live fixture: full conformance.fidl.json (structs = {confFullParsed.structs.length}, tables = {confFullParsed.tables.length}, unions = {confFullParsed.unions.length})"
  -- Negative live-JSON tamper check: corrupt EchoString's ordinal in JSON text.
  let badOrdJson := echoJsonText.replace "7173851304094106866" "7173851304094106867"
  match parse badOrdJson with
  | .error e => throw (IO.userError s!"tampered ordinal JSON failed to parse: {e}")
  | .ok badLib =>
    check "tampered JSON ordinal rejected" (!(validateIrOrdinals badLib).isOk)
  -- Negative live-JSON tamper check: corrupt DirectoryOpenRequest inline_size 48 -> 44.
  let badSizeJson := fuchsiaIoJsonText.replace "\"inline_size\": 48" "\"inline_size\": 44"
  match parse badSizeJson with
  | .error e => throw (IO.userError s!"tampered inline_size JSON failed to parse: {e}")
  | .ok badLib =>
    check "tampered JSON inline_size rejected" (!(validateIrLayouts badLib).isOk)
  IO.println "ALL live JSON cross-checks and negative tamper tests PASSED"
  return 0
