/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Trusted specification of the FIDL v2 wire format (`role = "trusted"`,
definitions only -- zero theorems, zero tactics).

Covers core wire primitives, the 16-byte transactional message header, strict
RFC-3629 UTF-8 validation (via `Sdk.Vx.Tcb.Unicode`), and 8-byte alignment and
zero-padding helpers. Uses `BitVec 8`, `BitVec 16`, `BitVec 32`, and `BitVec 64`
(via `Sdk.Vx.Tcb.Zircon.Types`) so wire byte sequences align directly with
machine-level byte-slice assertions.
-/
module

public import sdk.vx.tcb.unicode.Utf8
public import sdk.vx.tcb.zircon.types.Bytes

namespace Sdk.Vx.Tcb.Fidl.Wire

@[expose] public section

export Sdk.Vx.Tcb.Zircon.Types (
  Byte encodeU16LE encodeU32LE encodeU64LE decodeU16LE decodeU32LE decodeU64LE
)

/-- Size in bytes of a FIDL v2 transactional message header (`fidl_message_header_t`). -/
def headerSize : Nat := 16

/-- FIDL v2 wire-format error conditions (aligned with GIDL conformance errors). -/
inductive DecodeError where
  | tooFewBytes
  | tooManyBytes
  | invalidMagicNumber
  | invalidDisambiguator
  | nonZeroReservedBytes
  | unsupportedWireFormat
  | invalidOrdinal
  | invalidTxid
  | invalidDynamicFlags
  | unexpectedHandles
  | invalidPresenceIndicator
  | nonNullableWithNullValue
  | nonEmptyStringWithNullBody
  | countExceeds32BitLimit
  | stringTooLong
  | nonZeroPadding
  | invalidUtf8
  deriving BEq, DecidableEq, Repr

/-- Standard FIDL v2 constants (`zircon/system/public/zircon/fidl.h`). -/
def magicNumberInitial : Byte := 0x01#8
def atRestFlags0UseV2 : Byte := 0x02#8
def dynamicFlagsStrict : Byte := 0x00#8
def dynamicFlagsFlexible : Byte := 0x80#8

/-- Bitmask of defined RFC-0138 `dynamic_flags` bits (bit 7 = `FLEXIBLE`; bits 0..6 are
    reserved/future and ignored on decode per `DynamicFlags::from_bits_truncate`). -/
def dynamicFlagsKnownMask : Byte := 0x80#8

/-- Truncate raw `dynamic_flags` to defined RFC-0138 bits (`DynamicFlags::from_bits_truncate`). -/
def dynamicFlagsTruncate (flags : Byte) : Byte :=
  flags &&& dynamicFlagsKnownMask

/-- Whether `dynamic_flags` marks a flexible interaction (bit 7 set, ignoring reserved bits). -/
def dynamicFlagsIsFlexible (flags : Byte) : Bool :=
  dynamicFlagsTruncate flags == dynamicFlagsFlexible

def presenceAbsent : BitVec 64 := 0x0000000000000000#64
def presencePresent : BitVec 64 := 0xffffffffffffffff#64

/-- RFC-0059 maximum element count for vectors and strings (`2^32 - 1`). -/
def maxVectorCount : Nat := 0xffffffff

/-- Round `n` up to the next multiple of 8 (FIDL out-of-line object alignment). -/
def align8 (n : Nat) : Nat :=
  ((n + 7) / 8) * 8

/-- Number of trailing zero padding bytes needed to 8-byte-align `n` bytes. -/
def padLen8 (n : Nat) : Nat :=
  align8 n - n

/-- `k` zero bytes. -/
def zeroBytes (k : Nat) : List Byte :=
  List.replicate k 0x00#8

/-- Returns `true` iff every byte in `bs` is `0x00`. -/
def allZero : List Byte → Bool
  | [] => true
  | b :: rest => (b == 0x00#8) && allZero rest

-- Re-export canonical RFC-3629 UTF-8 predicates & codecs from `//sdk/vx/tcb/unicode:utf8`.
export Sdk.Vx.Tcb.Unicode (
  isUtf8Cont isValidUtf8 utf8EncodeCharBytes stringToWireBytes
  decodeUtf8Chars decodeUtf8Bytes decodeOptUtf8Bytes
)

/-- 16-byte FIDL transactional message header (`fidl_message_header_t`). -/
structure Header where
  txid : BitVec 32
  atRestFlags0 : Byte := atRestFlags0UseV2
  atRestFlags1 : Byte := 0x00#8
  dynamicFlags : Byte := dynamicFlagsStrict
  magicNumber : Byte := magicNumberInitial
  ordinal : BitVec 64
  deriving BEq, DecidableEq, Repr

/-- Encode a 16-byte FIDL transactional message header. -/
def encodeHeader (h : Header) : List Byte :=
  encodeU32LE h.txid ++
  [h.atRestFlags0, h.atRestFlags1, h.dynamicFlags, h.magicNumber] ++
  encodeU64LE h.ordinal

/-- Decode a 16-byte FIDL transactional message header from exactly 16 bytes. -/
def decodeHeaderBytes (bs : List Byte) : Except DecodeError Header :=
  match bs with
  | [t0, t1, t2, t3, f0, f1, dyn, magic, o0, o1, o2, o3, o4, o5, o6, o7] =>
    match decodeU32LE [t0, t1, t2, t3], decodeU64LE [o0, o1, o2, o3, o4, o5, o6, o7] with
    | some txid, some ordinal =>
      .ok {
        txid := txid
        atRestFlags0 := f0
        atRestFlags1 := f1
        dynamicFlags := dyn
        magicNumber := magic
        ordinal := ordinal
      }
    | _, _ => .error .tooFewBytes
  | _ =>
    if bs.length < headerSize then .error .tooFewBytes else .error .tooManyBytes

/-- Validate that a decoded header is a well-formed FIDL v2 transactional header:
    - `magicNumber == 0x01` (`magicNumberInitial`)
    - `(atRestFlags0 &&& 0x02) == 0x02` (`USE_V2_WIRE_FORMAT`). Note: although the prose FIDL
      wire-format doc states that bindings must not check `at_rest_flags`, Fuchsia's production
      bindings (e.g. Rust `TransactionHeader::validate_wire_format`) intentionally require the
      v2 bit (`0x02`) to reject legacy v1 messages while ignoring unknown at-rest flag bits;
      this specification follows the production bindings deliberately.
    - `ordinal != 0` -/
def validateHeaderV2 (h : Header) : Except DecodeError Unit :=
  if h.magicNumber != magicNumberInitial then
    .error .invalidMagicNumber
  else if (h.atRestFlags0 &&& atRestFlags0UseV2) != atRestFlags0UseV2 then
    .error .unsupportedWireFormat
  else if h.ordinal == 0#64 then
    .error .invalidOrdinal
  else
    .ok ()

/-- Extract the 64-bit FIDL transactional method ordinal from raw channel bytes (bytes 8..15). -/
def msgOrdinal? (bytes : List Byte) : Option (BitVec 64) :=
  if bytes.length < headerSize then
    none
  else
    decodeU64LE ((bytes.drop 8).take 8)

end

end Sdk.Vx.Tcb.Fidl.Wire
