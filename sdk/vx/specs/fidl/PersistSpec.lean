/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Persist

/-!
# Architecture-Neutral RFC-0120 Persistence Header Specification (`role = "spec"`)

Canonical declarative predicate `persistHeaderValid` specifying the exact functional behavior
of `vx_fidl_persist::vx_fidl_wire_validate_persist_header` over trusted `Sdk.Vx.Tcb.Fidl.Persist`.

Zero `Arm64` imports, zero `ProofLib` imports, zero tactics (`spec_audit_test`-compliant).
-/

namespace Sdk.Vx.Specs.Fidl

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Persist

/-- Exact functional predicate of `vx_fidl_persist::vx_fidl_wire_validate_persist_header`:
    returns `true` iff `bytes` has at least 8 bytes and its leading 8-byte `WireMetadata`
    header satisfies `validateWireMetadataV2`. -/
def persistHeaderValid (bytes : List Byte) : Bool :=
  if bytes.length < wireMetadataSize then false
  else
    match decodeWireMetadata (bytes.take wireMetadataSize) with
    | .error _ => false
    | .ok md => (validateWireMetadataV2 md).isOk

end Sdk.Vx.Specs.Fidl
