/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

import build.vx.tests.LeanBinaryHelper

open Build.Vx.Tests.LeanBinaryHelper

def main (args : List String) : IO UInt32 := do
  let relRunfile <- match args with
    | ["--check-arg", "ok", "--check-runfile", rel] => pure rel
    | _ =>
      IO.eprintln s!"unexpected CLI args: {args}"
      return 1
  if greet "host" != "vx-lean-binary:host" then
    IO.eprintln "greet mismatch"
    return 1
  if fibPlusOffset 10 != 71 then
    IO.eprintln "computation mismatch"
    return 1
  let rfDir <- match <- IO.getEnv "RUNFILES_DIR" with
    | some dir => pure dir
    | none => pure ((<- IO.appPath).toString ++ ".runfiles")
  let payloadPath := System.FilePath.mk rfDir / "_main" / relRunfile
  let payload <- IO.FS.readFile payloadPath
  if payload != "transitive-runfile-ok" then
    IO.eprintln s!"unexpected transitive runfile payload: {payload}"
    return 1
  return 0
