/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

module

public import Arm64.Trusted.Pure.Bytes

@[expose] public section

namespace Build.Vx.Tests.LeanBinaryModuleHelper

/-- Exercises linking a local `is_module = True` library together with a
    `//third_party/` `is_module = True` + `strip_import_prefix = "src"` library. -/
def checkArm64LeRoundTrip (w : BitVec 32) : Bool :=
  let bs := Arm64.leBytes32 w
  bs.length == 4 && Arm64.word32OfBytesLE bs 0 == w

end Build.Vx.Tests.LeanBinaryModuleHelper
