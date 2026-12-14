/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

import Arm64.Trusted.Pure.Bytes
import build.vx.tests.LeanBinaryHelper
import build.vx.tests.LeanBinaryModuleHelper

open Build.Vx.Tests.LeanBinaryHelper
open Build.Vx.Tests.LeanBinaryModuleHelper

theorem leBytes32_expected :
    Arm64.leBytes32 0x12345678#32 = [0x78#8, 0x56#8, 0x34#8, 0x12#8] := by
  decide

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
  if !checkArm64LeRoundTrip 0x12345678#32 then
    IO.eprintln "arm64 module leBytes32 roundtrip mismatch"
    return 1
  if Arm64.leBytes32 0x12345678#32 != [0x78#8, 0x56#8, 0x34#8, 0x12#8] then
    IO.eprintln "arm64 strip_import_prefix direct call mismatch"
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
