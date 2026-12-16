/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

import build.vx.tests.LeanBinaryBase

namespace Build.Vx.Tests.LeanBinaryHelper

open Build.Vx.Tests.LeanBinaryBase

def greet (who : String) : String :=
  s!"vx-lean-binary:{who}"

def fibPlusOffset : Nat → Nat
  | n => fib n + magicOffset
where
  fib : Nat → Nat
    | 0 => 0
    | 1 => 1
    | k + 2 => fib (k + 1) + fib k

end Build.Vx.Tests.LeanBinaryHelper
