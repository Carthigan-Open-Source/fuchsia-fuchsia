/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
STUB: Trusted dynamic FIDL v2 channel transport specification
(`role = "trusted"`, definitions only -- zero theorems, zero tactics).

Will ground channel transport behavior in RFC-0053 (epitaphs), RFC-0138
(unknown interactions and `closed`/`ajar`/`open` protocol openness), RFC-0028
(handle rights validation and attenuation), and FIDL dynsuite semantics.
Once the Zircon types and component trace-safety TCB modules land, this module
will also import them to relate channel events to Zircon process traces.
See `//tools/fidl/fidlgen_curry/README.md`.
-/
module

public import sdk.vx.tcb.fidl.Wire
public import sdk.vx.tcb.fidl.Schema

namespace Sdk.Vx.Tcb.Fidl.Transport

@[expose] public section

/-- Maximum FIDL channel message byte size (`ZX_CHANNEL_MAX_MSG_BYTES`). -/
def ZX_CHANNEL_MAX_MSG_BYTES : Nat := 65536

/-- Maximum FIDL channel message handle count (`ZX_CHANNEL_MAX_MSG_HANDLES`). -/
def ZX_CHANNEL_MAX_MSG_HANDLES : Nat := 64

/-- RFC-0138 protocol openness levels. -/
inductive Openness where
  | closed
  | ajar
  | open_
  deriving BEq, DecidableEq, Repr

end

end Sdk.Vx.Tcb.Fidl.Transport
