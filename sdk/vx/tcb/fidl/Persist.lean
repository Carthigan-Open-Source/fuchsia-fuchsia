/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Trusted specification of RFC-0120 FIDL v2 persistence decoding
(`role = "trusted"`, definitions only -- zero theorems, zero tactics).

Defines the 8-byte RFC-0120 `WireMetadata` header (`fidl_wire_format_metadata_t` /
Fuchsia Rust `fidl::persistence::WireMetadata`) and persisted decoders
(`decodePersistedValue` / `decodePersisted`) composing `Sdk.Vx.Tcb.Fidl.Schema`
with zero Zircon handles. Persisted encoders live in `Sdk.Vx.Specs.Fidl.Encoder`
(`role = "spec"`).

References (relative to Fuchsia tree root):
- `docs/contribute/governance/rfcs/0120_standalone_use_of_fidl_wire_format.md`
- `src/lib/fidl/rust/fidl/src/persistence.rs`
- `src/lib/fidl/rust/fidl/src/encoding.rs`
- `docs/reference/fidl/language/wire-format/README.md`
-/
module

public import sdk.vx.tcb.fidl.Wire
public import sdk.vx.tcb.fidl.Schema

namespace Sdk.Vx.Tcb.Fidl.Persist

@[expose] public section

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

/-- Size in bytes of the RFC-0120 `WireMetadata` header (8 bytes, 8-byte aligned). -/
def wireMetadataSize : Nat := 8

/-- Required value of the RFC-0120 `disambiguator` byte (`0x00`). -/
def wireMetadataDisambiguator : Byte := 0x00#8

/-- 8-byte RFC-0120 FIDL wire format metadata header (`fidl_wire_format_metadata_t` /
    `fidl::persistence::WireMetadata`).

    Wire layout (8 bytes, little-endian, 8-byte aligned):
    - Byte 0: `disambiguator` (MUST be `0x00`)
    - Byte 1: `magicNumber` (`0x01` = `magicNumberInitial`)
    - Byte 2: `atRestFlags0` (FIDL v2 sets bit 1 `0x02` = `atRestFlags0UseV2`)
    - Byte 3: `atRestFlags1` (`0x00` on encode; unrecognized at-rest flag bits ignored on decode)
    - Bytes 4..7: `reserved0..reserved3` (MUST be `[0x00, 0x00, 0x00, 0x00]`)

    Unlike the 16-byte transactional `Wire.Header`, RFC-0120 `WireMetadata` has no
    `dynamic_flags` field; all four trailing bytes 4..7 are zero reserved bytes. -/
structure WireMetadata where
  disambiguator : Byte := wireMetadataDisambiguator
  magicNumber : Byte := magicNumberInitial
  atRestFlags0 : Byte := atRestFlags0UseV2
  atRestFlags1 : Byte := 0x00#8
  reserved0 : Byte := 0x00#8
  reserved1 : Byte := 0x00#8
  reserved2 : Byte := 0x00#8
  reserved3 : Byte := 0x00#8
  deriving BEq, DecidableEq, Repr

/-- Canonical FIDL v2 `WireMetadata` header. -/
def wireMetadataV2 : WireMetadata := {}

/-- Canonical 64-bit little-endian opaque value for `wireMetadataV2` (`0x0000000000020100`). -/
def wireMetadataV2U64 : BitVec 64 := 0x0000000000020100#64

/-- Decode an 8-byte RFC-0120 `WireMetadata` header from exactly 8 bytes. -/
def decodeWireMetadata (bs : List Byte) : Except DecodeError WireMetadata :=
  match bs with
  | [d, magic, f0, f1, r0, r1, r2, r3] =>
    .ok {
      disambiguator := d
      magicNumber := magic
      atRestFlags0 := f0
      atRestFlags1 := f1
      reserved0 := r0
      reserved1 := r1
      reserved2 := r2
      reserved3 := r3
    }
  | _ =>
    if bs.length < wireMetadataSize then .error .tooFewBytes else .error .tooManyBytes

/-- Validate an RFC-0120 `WireMetadata` header for FIDL v2 persistence:
    - `disambiguator == 0x00` (RFC-0120)
    - `magicNumber == 0x01` (`magicNumberInitial`)
    - `(atRestFlags0 &&& 0x02) == 0x02` (`USE_V2_WIRE_FORMAT`). Note: although RFC-0120 prose
      states that bindings must not check `at_rest_flags`, Fuchsia's production bindings (e.g.
      Rust `fidl::persistence::WireMetadata::validate_wire_format`) intentionally require the
      v2 bit (`0x02`) to reject legacy v1 payloads while ignoring unknown at-rest flag bits;
      this specification follows the production bindings deliberately (matching `Wire.validateHeaderV2`).
    - `reserved0..reserved3 == 0x00` (RFC-0120) -/
def validateWireMetadataV2 (m : WireMetadata) : Except DecodeError Unit :=
  if m.disambiguator != wireMetadataDisambiguator then
    .error .invalidDisambiguator
  else if m.magicNumber != magicNumberInitial then
    .error .invalidMagicNumber
  else if (m.atRestFlags0 &&& atRestFlags0UseV2) != atRestFlags0UseV2 then
    .error .unsupportedWireFormat
  else if m.reserved0 != 0x00#8 || m.reserved1 != 0x00#8 ||
          m.reserved2 != 0x00#8 || m.reserved3 != 0x00#8 then
    .error .nonZeroReservedBytes
  else
    .ok ()

/-- Whether `ty` is a valid non-resource RFC-0120 persistable top-level layout (non-nullable
    value struct, value table, or value union; RFC-0120 forbids persisting resource types,
    primitives, strings, vectors, arrays, handles, boxes, or optional unions as top-level objects). -/
def isPersistableTopLevel : FidlType → Bool
  | .struct _ _ false => true
  | .table _ false => true
  | .union _ _ false false => true
  | _ => false

/--Whether `ty`'s syntactic kind is a top-level struct, table, or non-nullable union
   (prior to `isResource` checking, so resource structs/tables/unions report
   `.resourceTypeNotPersistable` rather than `.typeMismatch`). -/
def isTopLevelCompound : FidlType → Bool
  | .struct _ _ _ => true
  | .table _ _ => true
  | .union _ _ false _ => true
  | _ => false

/-- Strict RFC-0120 persisted decoder enforcing non-resource (`isResource = false`,
    `!ty.containsHandle env`, including `resource struct` declarations with zero handle fields)
    top-level struct/table/union validation with zero handles `[]`. -/
def decodePersistedValue (env : FidlTypeEnv) (ty : FidlType) (isResource : Bool)
    (bytes : List Byte) : Except EvalError FidlValue :=
  if isResource || ty.containsHandle env then
    .error (.schema .resourceTypeNotPersistable)
  else if !isTopLevelCompound ty || !isPersistableTopLevel ty then
    .error (.schema .typeMismatch)
  else if bytes.length < wireMetadataSize then
    .error (.schema (.wire .tooFewBytes))
  else
    match decodeWireMetadata (bytes.take wireMetadataSize) with
    | .error e => .error (.schema (.wire e))
    | .ok md =>
      match validateWireMetadataV2 md with
      | .error e => .error (.schema (.wire e))
      | .ok () =>
        decodeValueWithResource env ty false (bytes.drop wireMetadataSize) []

/-- Decode a non-resource top-level FIDL struct/table/union value from RFC-0120 persisted bytes,
    delegating to `decodePersistedValue`. -/
def decodePersisted (env : FidlTypeEnv) (ty : FidlType) (bytes : List Byte) :
    Except EvalError FidlValue :=
  decodePersistedValue env ty false bytes

end

end Sdk.Vx.Tcb.Fidl.Persist
