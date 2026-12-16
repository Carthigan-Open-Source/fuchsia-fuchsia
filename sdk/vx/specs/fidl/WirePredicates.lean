/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema

/-!
# Architecture-Neutral FIDL v2 Wire Predicates (`role = "spec"`)

Declarative, tactic-free, ISA-independent wire-format classification predicates,
little-endian byte-packing helpers, alignment/padding predicates, depth-aware
cursor-indexed decoder wrappers, structural shape-equivalence relations, and
total `Repr` instances built solely over `//sdk/vx/tcb/fidl:{wire,schema}`.

Equivalence theorems relating these leaf classifiers directly to TCB
`Wire.validateHeaderV2`, `Schema.checkHandleSpec`, and `Schema.decodeUnknownEnvelope`
are kernel-checked in `//sdk/vx/tests/fidl:fidl_specs_test`.
-/

namespace Sdk.Vx.Specs.Fidl

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

/-! ## 0. Total Structural `Repr` Instances (Outside `role = "trusted"`) -/

/-- Total structural `Repr` formatter for `FidlType` and its nested field/variant descriptors. -/
def FidlType.reprPrec : FidlType → Nat → Std.Format
  | .prim p, n => Repr.addAppParen (.group (.nest 2 ("FidlType.prim" ++ .line ++ reprArg p))) n
  | .string m nl, n =>
    Repr.addAppParen (.group (.nest 2 ("FidlType.string" ++ .line ++ reprArg m ++ .line ++ reprArg nl))) n
  | .vector e m nl, n =>
    Repr.addAppParen (.group (.nest 2 ("FidlType.vector" ++ .line ++ FidlType.reprPrec e max_prec ++ .line ++ reprArg m ++ .line ++ reprArg nl))) n
  | .array e c, n =>
    Repr.addAppParen (.group (.nest 2 ("FidlType.array" ++ .line ++ FidlType.reprPrec e max_prec ++ .line ++ reprArg c))) n
  | .struct sz fs res, n =>
    let fsFmt : Std.Format := match goFields fs with
      | [] => "[]"
      | fmts => .bracket "[" (.joinSep fmts ("," ++ .line)) "]"
    Repr.addAppParen (.group (.nest 2 ("FidlType.struct" ++ .line ++ reprArg sz ++ .line ++ fsFmt ++ .line ++ reprArg res))) n
  | .table fs res, n =>
    let fsFmt : Std.Format := match goTableFields fs with
      | [] => "[]"
      | fmts => .bracket "[" (.joinSep fmts ("," ++ .line)) "]"
    Repr.addAppParen (.group (.nest 2 ("FidlType.table" ++ .line ++ fsFmt ++ .line ++ reprArg res))) n
  | .union vs fl nl res, n =>
    let vsFmt : Std.Format := match goVariants vs with
      | [] => "[]"
      | fmts => .bracket "[" (.joinSep fmts ("," ++ .line)) "]"
    Repr.addAppParen (.group (.nest 2 ("FidlType.union" ++ .line ++ vsFmt ++ .line ++ reprArg fl ++ .line ++ reprArg nl ++ .line ++ reprArg res))) n
  | .handle s, n => Repr.addAppParen (.group (.nest 2 ("FidlType.handle" ++ .line ++ reprArg s))) n
  | .strictEnum p ms, n =>
    Repr.addAppParen (.group (.nest 2 ("FidlType.strictEnum" ++ .line ++ reprArg p ++ .line ++ reprArg ms))) n
  | .strictBits p mask, n =>
    Repr.addAppParen (.group (.nest 2 ("FidlType.strictBits" ++ .line ++ reprArg p ++ .line ++ reprArg mask))) n
  | .box inner, n =>
    Repr.addAppParen (.group (.nest 2 ("FidlType.box" ++ .line ++ FidlType.reprPrec inner max_prec))) n
  | .ref name sz align, n =>
    Repr.addAppParen (.group (.nest 2 ("FidlType.ref" ++ .line ++ reprArg name ++ .line ++ reprArg sz ++ .line ++ reprArg align))) n
where
  reprField : FidlField → Std.Format
    | ⟨nm, ty, off⟩ =>
      "{ name := " ++ repr nm ++ ", ty := " ++ FidlType.reprPrec ty 0 ++ ", offset := " ++ repr off ++ " }"
  goFields : List FidlField → List Std.Format
    | [] => []
    | f :: rest => reprField f :: goFields rest
  reprTableField : FidlTableField → Std.Format
    | ⟨ord, nm, ty⟩ =>
      "{ ordinal := " ++ repr ord ++ ", name := " ++ repr nm ++ ", ty := " ++ FidlType.reprPrec ty 0 ++ " }"
  goTableFields : List FidlTableField → List Std.Format
    | [] => []
    | f :: rest => reprTableField f :: goTableFields rest
  reprVariant : FidlUnionVariant → Std.Format
    | ⟨ord, nm, ty⟩ =>
      "{ ordinal := " ++ repr ord ++ ", name := " ++ repr nm ++ ", ty := " ++ FidlType.reprPrec ty 0 ++ " }"
  goVariants : List FidlUnionVariant → List Std.Format
    | [] => []
    | v :: rest => reprVariant v :: goVariants rest
termination_by structural t => t

instance : Repr FidlType := ⟨FidlType.reprPrec⟩
instance : Repr FidlField := ⟨fun f _ => FidlType.reprPrec.reprField f⟩
instance : Repr FidlTableField := ⟨fun f _ => FidlType.reprPrec.reprTableField f⟩
instance : Repr FidlUnionVariant := ⟨fun v _ => FidlType.reprPrec.reprVariant v⟩

instance : Repr FidlMethodKind where
  reprPrec
    | .oneWay req, n => Repr.addAppParen ("FidlMethodKind.oneWay " ++ reprArg req) n
    | .twoWay req resp, n =>
      Repr.addAppParen ("FidlMethodKind.twoWay " ++ reprArg req ++ " " ++ reprArg resp) n
    | .event resp, n => Repr.addAppParen ("FidlMethodKind.event " ++ reprArg resp) n

instance : Repr FidlMethod where
  reprPrec m _ :=
    "{ name := " ++ repr m.name ++
    ", ordinal := " ++ repr m.ordinal ++
    ", strict := " ++ repr m.strict ++
    ", kind := " ++ repr m.kind ++ " }"

instance : Repr FidlProtocol where
  reprPrec p _ :=
    "{ name := " ++ repr p.name ++
    ", methods := " ++ repr p.methods ++
    ", openness := " ++ repr p.openness ++ " }"

/-- Total structural `Repr` formatter for `FidlValue` and `FidlTableEntryValue`. -/
def FidlValue.reprPrec : FidlValue → Nat → Std.Format
  | .null, _ => "FidlValue.null"
  | .bool v, n => Repr.addAppParen ("FidlValue.bool " ++ reprArg v) n
  | .int8 v, n => Repr.addAppParen ("FidlValue.int8 " ++ reprArg v) n
  | .uint8 v, n => Repr.addAppParen ("FidlValue.uint8 " ++ reprArg v) n
  | .int16 v, n => Repr.addAppParen ("FidlValue.int16 " ++ reprArg v) n
  | .uint16 v, n => Repr.addAppParen ("FidlValue.uint16 " ++ reprArg v) n
  | .int32 v, n => Repr.addAppParen ("FidlValue.int32 " ++ reprArg v) n
  | .uint32 v, n => Repr.addAppParen ("FidlValue.uint32 " ++ reprArg v) n
  | .int64 v, n => Repr.addAppParen ("FidlValue.int64 " ++ reprArg v) n
  | .uint64 v, n => Repr.addAppParen ("FidlValue.uint64 " ++ reprArg v) n
  | .float32 v, n => Repr.addAppParen ("FidlValue.float32 " ++ reprArg v) n
  | .float64 v, n => Repr.addAppParen ("FidlValue.float64 " ++ reprArg v) n
  | .string v, n => Repr.addAppParen ("FidlValue.string " ++ reprArg v) n
  | .vector xs, n =>
    let xsFmt : Std.Format := match goList xs with
      | [] => "[]"
      | fmts => .bracket "[" (.joinSep fmts ("," ++ .line)) "]"
    Repr.addAppParen ("FidlValue.vector " ++ xsFmt) n
  | .array xs, n =>
    let xsFmt : Std.Format := match goList xs with
      | [] => "[]"
      | fmts => .bracket "[" (.joinSep fmts ("," ++ .line)) "]"
    Repr.addAppParen ("FidlValue.array " ++ xsFmt) n
  | .struct fs, n =>
    let fsFmt : Std.Format := match goList fs with
      | [] => "[]"
      | fmts => .bracket "[" (.joinSep fmts ("," ++ .line)) "]"
    Repr.addAppParen ("FidlValue.struct " ++ fsFmt) n
  | .table es, n =>
    let esFmt : Std.Format := match goEntries es with
      | [] => "[]"
      | fmts => .bracket "[" (.joinSep fmts ("," ++ .line)) "]"
    Repr.addAppParen ("FidlValue.table " ++ esFmt) n
  | .union ord val, n =>
    Repr.addAppParen ("FidlValue.union " ++ reprArg ord ++ " " ++ FidlValue.reprPrec val max_prec) n
  | .unionUnknown ord env, n =>
    Repr.addAppParen ("FidlValue.unionUnknown " ++ reprArg ord ++ " " ++ reprArg env) n
  | .handle h, n => Repr.addAppParen ("FidlValue.handle " ++ reprArg h) n
  | .box val, n =>
    Repr.addAppParen ("FidlValue.box " ++ FidlValue.reprPrec val max_prec) n
where
  goList : List FidlValue → List Std.Format
    | [] => []
    | x :: rest => FidlValue.reprPrec x 0 :: goList rest
  reprEntryVal : FidlTableEntryValue → Nat → Std.Format
    | .known val, n =>
      Repr.addAppParen ("FidlTableEntryValue.known " ++ FidlValue.reprPrec val max_prec) n
    | .unknown env, n =>
      Repr.addAppParen ("FidlTableEntryValue.unknown " ++ reprArg env) n
  reprEntry : Nat × FidlTableEntryValue → Std.Format
    | (ord, ev) => "(" ++ repr ord ++ ", " ++ reprEntryVal ev 0 ++ ")"
  goEntries : List (Nat × FidlTableEntryValue) → List Std.Format
    | [] => []
    | e :: rest => reprEntry e :: goEntries rest
termination_by structural v => v

instance : Repr FidlValue := ⟨FidlValue.reprPrec⟩
instance : Repr FidlTableEntryValue := ⟨FidlValue.reprPrec.reprEntryVal⟩

instance : Repr TransactionalMsg where
  reprPrec msg _ :=
    "{ txid := " ++ repr msg.txid ++
    ", ordinal := " ++ repr msg.ordinal ++
    ", payload := " ++ repr msg.payload ++ " }"

/-! ## 1. Little-Endian Packing & Byte-List Readers -/

/-- Little-endian 2-byte packing into a 16-bit word. -/
def pack16 (b0 b1 : Byte) : BitVec 16 :=
  b1 ++ b0

/-- Little-endian 4-byte packing into a 32-bit word. -/
def pack32 (b0 b1 b2 b3 : Byte) : BitVec 32 :=
  b3 ++ b2 ++ b1 ++ b0

/-- Little-endian 8-byte packing into a 64-bit word. -/
def pack64 (b0 b1 b2 b3 b4 b5 b6 b7 : Byte) : BitVec 64 :=
  b7 ++ b6 ++ b5 ++ b4 ++ b3 ++ b2 ++ b1 ++ b0

/-- Little-endian `u8` read at byte offset `off` (default `0`). -/
def readByteLE (bs : List Byte) (off : Nat) : BitVec 8 :=
  bs.getD off 0#8

/-- Little-endian `u16` read at byte offset `off`. -/
def readU16LE (bs : List Byte) (off : Nat) : BitVec 16 :=
  pack16 (bs.getD off 0#8) (bs.getD (off + 1) 0#8)

/-- Little-endian `u32` read at byte offset `off`. -/
def readU32LE (bs : List Byte) (off : Nat) : BitVec 32 :=
  pack32 (bs.getD off 0#8) (bs.getD (off + 1) 0#8)
    (bs.getD (off + 2) 0#8) (bs.getD (off + 3) 0#8)

/-- Little-endian `u64` read at byte offset `off`. -/
def readU64LE (bs : List Byte) (off : Nat) : BitVec 64 :=
  pack64 (bs.getD off 0#8) (bs.getD (off + 1) 0#8)
    (bs.getD (off + 2) 0#8) (bs.getD (off + 3) 0#8)
    (bs.getD (off + 4) 0#8) (bs.getD (off + 5) 0#8)
    (bs.getD (off + 6) 0#8) (bs.getD (off + 7) 0#8)

/-! ## 2. Wire Leaf Header & Aggregate Classification Predicates -/

/-- Exact functional model of transactional header validation on a known ordinal
    (`twoWay`, `expectedOrd`, `minBody`; derived from `Wire.decodeHeaderBytes` and
    `Wire.validateHeaderV2`, where `dynamicFlags` is ignored on known ordinals per RFC-0138). -/
def headerCheckOk (bytes : List Byte) (twoWay : Bool) (_dynFlags : Byte)
    (expectedOrd : BitVec 64) (minBody : Nat) : Bool :=
  match decodeHeaderBytes (bytes.take 16) with
  | .error _ => false
  | .ok hdr =>
    (validateHeaderV2 hdr).isOk &&
    (if twoWay then hdr.txid != 0#32 else hdr.txid == 0#32) &&
    (hdr.ordinal == expectedOrd) &&
    decide (minBody ≤ bytes.length - 16)

/-- Receiver-side functional predicate for a valid two-way FIDL v2 header on the two 64-bit
    little-endian header words `(word0, ordinal)`. Defined directly in terms of `headerCheckOk`
    (which delegates to trusted `Wire.decodeHeaderBytes` and `Wire.validateHeaderV2`). -/
def fidlHeaderV2Valid (word0 ordinal : BitVec 64) (nbytes : BitVec 32)
    (expectedOrdinal : BitVec 64) : Bool :=
  decide (16 ≤ nbytes.toNat) &&
  headerCheckOk (encodeU64LE word0 ++ encodeU64LE ordinal) true 0#8 expectedOrdinal 0

/-- Functional return-code model of an optional bounded FIDL v2 string header when the string
    is the sole top-level field of a message (`nbytes` is the total message body length:
    16-byte string header plus 8-byte-aligned out-of-line string payload):
    `1` = absent (`None`), `2` = present (`Some`), `0` = invalid. -/
def fidlOptStringHeaderKind (count presence : BitVec 64) (nbytes maxLen : BitVec 32) : BitVec 32 :=
  if nbytes.toNat < 16 then
    0#32
  else if presence == presenceAbsent then
    if count == 0#64 && nbytes.toNat == 16 then 1#32 else 0#32
  else if presence == presencePresent then
    if count.toNat ≤ maxLen.toNat && nbytes.toNat == 16 + align8 count.toNat then 2#32 else 0#32
  else
    0#32

/-- Normalize `ZX_RIGHT_SAME_RIGHTS` (`0x80000000`) to `0` (`ZX_RIGHT_NONE`, unconstrained rights). -/
def normalizeHandleRights (reqRights : BitVec 32) : BitVec 32 :=
  if reqRights == ZX_RIGHT_SAME_RIGHTS then 0#32 else reqRights

/-- Handle object-type and rights compatibility predicate derived directly from trusted
    `Schema.checkHandleSpec`. -/
def handleRightsOk (objType rights reqType reqRights : BitVec 32) : Bool :=
  (checkHandleSpec
    { objType := reqType, rights := reqRights, nullable := false }
    { handle := 0#32, objType := objType, rights := rights }).isOk

/-- Classification of a 4-byte handle presence indicator:
    `2` = present (`handlePresent`), `1` = absent (`handleAbsent`, nullable only),
    `0` = invalid (including `len < 4`). -/
def handlePresenceKind (indicator : BitVec 32) (len : BitVec 64) (nullable : BitVec 32) :
    BitVec 32 :=
  if len.toNat < 4 then 0#32
  else if indicator == handlePresent then 2#32
  else if indicator == handleAbsent && nullable != 0#32 then 1#32
  else 0#32

/-- `flags` field (bits `48..64`) of a little-endian 8-byte FIDL v2 envelope word. -/
def envelopeFlags (word : BitVec 64) : BitVec 16 := word.extractLsb' 48 16

/-- `num_handles` field (bits `32..48`) of a little-endian 8-byte FIDL v2 envelope word. -/
def envelopeNumHandles (word : BitVec 64) : BitVec 16 := word.extractLsb' 32 16

/-- First 4 bytes (bits `0..32`: inline value or `num_bytes`) of an envelope word. -/
def envelopeLo (word : BitVec 64) : BitVec 32 := word.extractLsb' 0 32

/-- Classification of a raw 8-byte FIDL v2 envelope word (RFC-0113/0114):
    `2` = inline (`flags = envelopeFlagInline`, `num_handles ≤ 1`),
    `1` = zero envelope,
    `3` = out-of-line (`flags = envelopeFlagOutOfLine`, `num_bytes ≥ 8`,
    `num_bytes % 8 = 0`, `num_handles * 4 ≤ num_bytes`), `0` = invalid. -/
def envelopeClass (word : BitVec 64) : BitVec 32 :=
  if envelopeFlags word == envelopeFlagInline then
    if (envelopeNumHandles word).toNat ≤ 1 then 2#32 else 0#32
  else if envelopeFlags word != envelopeFlagOutOfLine then 0#32
  else if word == 0#64 then 1#32
  else if 8 ≤ (envelopeLo word).toNat ∧ (envelopeLo word).toNat % 8 = 0 ∧
      (envelopeNumHandles word).toNat * 4 ≤ (envelopeLo word).toNat then 3#32
  else 0#32

/-- Length-guarded envelope classification (`len < 8` is invalid). -/
def envelopeKind (word len : BitVec 64) : BitVec 32 :=
  if len.toNat < 8 then 0#32 else envelopeClass word

/-- Inline-value projection: the inline 4-byte value for inline envelopes, else `0`. -/
def envelopeOutInline (word len : BitVec 64) : BitVec 32 :=
  if envelopeKind word len == 2#32 then envelopeLo word else 0#32

/-- Out-of-line byte-count projection: `num_bytes` for out-of-line envelopes, else `0`. -/
def envelopeOutNumBytes (word len : BitVec 64) : BitVec 32 :=
  if envelopeKind word len == 3#32 then envelopeLo word else 0#32

/-- Handle-count projection: `num_handles` for present envelopes, else `0`. -/
def envelopeOutNumHandles (word len : BitVec 64) : BitVec 32 :=
  if envelopeKind word len == 2#32 || envelopeKind word len == 3#32 then
    (envelopeNumHandles word).zeroExtend 32
  else 0#32

/-- Classification of a 16-byte `vector<T>:maxCount` header `(count, presence)` with
    `sizeof(T) = elemSize`:
    `1` = absent (`presenceAbsent`, `count = 0`, nullable only),
    `2` = present (`presencePresent`, `count ≤ maxCount`, and both `count` and
    `elemSize` within `maxVectorCount`), `0` = invalid (including `len < 16`). -/
def vectorHeaderKind (count presence maxCount elemSize len : BitVec 64) (nullable : BitVec 32) :
    BitVec 32 :=
  if len.toNat < 16 then 0#32
  else if presence = presenceAbsent then
    if count = 0#64 ∧ nullable ≠ 0#32 then 1#32 else 0#32
  else if presence = presencePresent ∧ count.toNat ≤ maxCount.toNat ∧
      count.toNat ≤ maxVectorCount ∧ elemSize.toNat ≤ maxVectorCount then 2#32
  else 0#32

/-- Present-count projection: `count` for present vectors, else `0`. -/
def vectorHeaderOutCount (count presence maxCount elemSize len : BitVec 64) (nullable : BitVec 32) :
    BitVec 64 :=
  if vectorHeaderKind count presence maxCount elemSize len nullable = 2#32 then count else 0#64

/-- Classification of a 16-byte table header `(maxOrd, presence)`:
    `1` = empty (`maxOrd = 0`), `2` = non-empty (`maxOrd ≤ maxOrdCap` and within
    `maxVectorCount`), `0` = invalid (including `len < 16`). -/
def tableHeaderKind (maxOrd presence maxOrdCap len : BitVec 64) : BitVec 32 :=
  if len.toNat < 16 then 0#32
  else if presence = presencePresent then
    if maxOrd = 0#64 then 1#32
    else if maxOrd.toNat ≤ maxOrdCap.toNat ∧ maxOrd.toNat ≤ maxVectorCount then 2#32
    else 0#32
  else 0#32

/-- Max-ordinal projection: `maxOrd` for non-empty tables, else `0`. -/
def tableHeaderOutMaxOrd (maxOrd presence maxOrdCap len : BitVec 64) : BitVec 64 :=
  if tableHeaderKind maxOrd presence maxOrdCap len = 2#32 then maxOrd else 0#64

/-- Classification of a 16-byte inline union header `(ordinal, envelope)` against
    the explicit list of 1-based `knownOrdinals`:
    `1` = absent (`ordinal = 0`, zero envelope, nullable),
    `2` = known variant (`ordinal ≠ 0`, `ordinal.toNat ∈ knownOrdinals`, present envelope),
    `3` = unknown flexible variant (`ordinal ≠ 0`, `ordinal.toNat ∉ knownOrdinals`,
          flexible, present envelope),
    `0` = invalid (including `len < 16`, or any non-member ordinal in a strict union). -/
def unionKind (ord envWord : BitVec 64) (knownOrdinals : List Nat) (flexible nullable : BitVec 32)
    (len : BitVec 64) : BitVec 32 :=
  if len.toNat < 16 then 0#32
  else if ord == 0#64 then
    if envelopeClass envWord == 1#32 && nullable != 0#32 then 1#32 else 0#32
  else if envelopeClass envWord == 2#32 || envelopeClass envWord == 3#32 then
    if knownOrdinals.contains ord.toNat then 2#32
    else if flexible != 0#32 then 3#32
    else 0#32
  else 0#32

/-- Variant-ordinal projection: the ordinal for known/unknown variants, else `0`. -/
def unionOutOrdinal (ord envWord : BitVec 64) (knownOrdinals : List Nat)
    (flexible nullable : BitVec 32) (len : BitVec 64) : BitVec 64 :=
  if unionKind ord envWord knownOrdinals flexible nullable len == 2#32 ||
     unionKind ord envWord knownOrdinals flexible nullable len == 3#32 then ord else 0#64

/-- Envelope-kind projection: the envelope classification when valid, else `0`. -/
def unionOutEnvKind (ord envWord : BitVec 64) (knownOrdinals : List Nat)
    (flexible nullable : BitVec 32) (len : BitVec 64) : BitVec 32 :=
  if unionKind ord envWord knownOrdinals flexible nullable len == 0#32 then 0#32
  else envelopeClass envWord

/-! ## 3. Depth-Aware Cursor-Indexed Decoding & Wire Alignment -/

/-- Deduplicate protocol methods by ordinal, keeping the first occurrence (matching
    `List.find?` semantics for library-wide ordinal dispatch when multiple protocols
    compose or share an identical method selector). -/
def dedupMethodsByOrdinal (ms : List FidlMethod) : List FidlMethod :=
  let rec go (seen : List (BitVec 64)) : List FidlMethod → List FidlMethod
    | [] => []
    | m :: rest =>
      if seen.contains m.ordinal then go seen rest
      else m :: go (m.ordinal :: seen) rest
  go [] ms

/-- Depth-aware cursor-indexed call to trusted `Schema.boundedDecodeInlineAtDepth`
    at `refUnfoldFuel env`, preserving the caller's active `oolDepth` and `allowHandles`. -/
def decodeInlineAt (env : FidlTypeEnv) (oolDepth : Nat) (allowHandles : Bool)
    (ty : FidlType) (bytes : List Byte) (hs : List FidlHandle) (off ool nextH : Nat) :
    Except EvalError (FidlValue × List Byte × List FidlHandle) :=
  boundedDecodeInlineAtDepth (refUnfoldFuel env) env allowHandles oolDepth ty
    ((bytes.drop off).take ty.inlineSize) (bytes.drop ool) (hs.drop nextH)

/-- Look up a table field descriptor by its 1-based ordinal. -/
def findTableField : List FidlTableField → Nat → Option FidlTableField
  | [], _ => none
  | f :: fs, ord => if f.ordinal == ord then some f else findTableField fs ord

/-- Pure single-slot table step model matching one table-envelope step of
    `Schema.decodeTableSlotsWith` at table-slot OOL depth `oolDepth` (where the table
    envelope array itself occupies `oolDepth` and any non-zero known child value is decoded
    at `oolDepth + 1` with `allowHandles`). Per FIDL v2 / GIDL, unknown flexible envelopes
    carrying handles consume their handles even when `allowHandles = false`. -/
def decodeTableOneSlot (env : FidlTypeEnv) (fields : List FidlTableField)
    (ord : Nat) (_isLast : Bool) (envBytes ool : List Byte) (hs : List FidlHandle)
    (oolDepth : Nat) (allowHandles : Bool) :
    Except EvalError (List Byte × List FidlHandle) :=
  if envBytes.length != 8 then
    .error (.schema (.wire .tooFewBytes))
  else if allZero envBytes then
    .ok (ool, hs)
  else if oolDepth ≥ maxOolDepth then
    .error (.schema .depthExceeded)
  else
    match findTableField fields ord with
    | some tf =>
      match decodeEnvelopeWith
          (fun t i o h => boundedDecodeInlineAtDepth (refUnfoldFuel env) env allowHandles (oolDepth + 1) t i o h)
          tf.ty envBytes ool hs with
      | .error e => .error e
      | .ok (_, ool1, hs1) => .ok (ool1, hs1)
    | none =>
      match decodeUnknownEnvelope envBytes ool hs with
      | .error e => .error (.schema e)
      | .ok (_, ool1, hs1) => .ok (ool1, hs1)

/-- Minimum byte alignment of a value's inline offset required by alignment-checked
    wire validators: `8` for strings, vectors, tables, unions, boxes, and recursive refs;
    `4` for handles; the maximum over fields / elements for structs and arrays; `1` for scalars. -/
def wireAlign : FidlType → Nat
  | .string _ _ | .vector _ _ _ | .table _ _ | .union _ _ _ _ | .box _ => 8
  | .ref _ _ align => align
  | .handle _ => 4
  | .array e _ => wireAlign e
  | .struct _ fs _ => goFields 1 fs
  | _ => 1
where
  goFields (acc : Nat) : List FidlField → Nat
    | [] => acc
    | ⟨_, ty, _⟩ :: fs => goFields (max acc (wireAlign ty)) fs
termination_by structural t => t

/-- Alignment precondition of a value validator for type `ty` at `off`: 8-byte aligned
    message buffer and out-of-line cursor, and an inline offset aligned to `wireAlign ty`. -/
def ValAligned (ty : FidlType) (buf off ool : BitVec 64) : Prop :=
  buf.toNat % 8 = 0 ∧ ool.toNat % 8 = 0 ∧ off.toNat % wireAlign ty = 0

/-- Alignment precondition of an envelope-slot validator at `eo`: 8-byte aligned message
    buffer, envelope offset, and out-of-line cursor. -/
def EnvAligned (buf eo ool : BitVec 64) : Prop :=
  buf.toNat % 8 = 0 ∧ eo.toNat % 8 = 0 ∧ ool.toNat % 8 = 0

/-! ## 4. Strict Enum/Bits, Struct Layout & Structural Type Predicates -/

/-- Raw little-endian unsigned `w`-bit scalar at byte offset `off`. -/
def rawScalarAt (w : Nat) (bytes : List Byte) (off : Nat) : Nat :=
  match w with
  | 8 => (readByteLE bytes off).toNat
  | 16 => (readU16LE bytes off).toNat
  | 32 => (readU32LE bytes off).toNat
  | _ => (readU64LE bytes off).toNat

/-- Contiguous strict-enum run `{(lo + i) % 2^w | i < n}`. -/
def enumRunList (w lo n : Nat) : List Nat :=
  (List.range n).map (fun i => (lo + i) % 2 ^ w)

/-- Contiguous strict-enum run check: `(raw - lo) mod 2^w < n`. -/
def enumRunOk (w raw lo n : Nat) : Bool :=
  decide ((raw + (2 ^ w - lo % 2 ^ w)) % 2 ^ w < n)

/-- Multi-run member list `⋃_{(lo, n) ∈ runs} enumRunList w lo n` for sparse strict enums. -/
def enumRunsList (w : Nat) (runs : List (Nat × Nat)) : List Nat :=
  runs.flatMap (fun (lo, n) => enumRunList w lo n)

/-- Multi-run check: `raw` belongs to at least one run `(lo, n) ∈ runs`. -/
def enumRunsOk (w raw : Nat) (runs : List (Nat × Nat)) : Bool :=
  runs.any (fun (lo, n) => enumRunOk w raw lo n)

/-- Supported strict scalar widths (`8`, `16`, `32`, `64`). -/
def StrictWidth (w : Nat) : Prop := w = 8 ∨ w = 16 ∨ w = 32 ∨ w = 64

/-- End position after the last field of a struct (for tail-padding offset computation). -/
def structFieldsEnd (pos : Nat) : List FidlField → Nat
  | [] => pos
  | f :: fs => structFieldsEnd (f.offset + f.ty.inlineSize) fs

/-- Well-formedness of struct field offsets: non-decreasing and within `inlineSize`. -/
def structFieldsValid (inlineSize pos : Nat) : List FidlField → Prop
  | [] => pos ≤ inlineSize
  | f :: fs => pos ≤ f.offset ∧ f.offset + f.ty.inlineSize ≤ inlineSize ∧
      structFieldsValid inlineSize (f.offset + f.ty.inlineSize) fs

/-- Computable boolean well-formedness check matching `structFieldsValid`. -/
def structFieldsValidBool (inlineSize pos : Nat) : List FidlField → Bool
  | [] => decide (pos ≤ inlineSize)
  | f :: fs =>
    decide (pos ≤ f.offset) && decide (f.offset + f.ty.inlineSize ≤ inlineSize) &&
      structFieldsValidBool inlineSize (f.offset + f.ty.inlineSize) fs

/-- Gap and tail padding intervals `(start, len)` of a struct starting from `pos`. -/
def structPadsFrom (inlineSize pos : Nat) : List FidlField → List (Nat × Nat)
  | [] => if pos < inlineSize then [(pos, inlineSize - pos)] else []
  | f :: fs =>
    (if pos < f.offset then [(pos, f.offset - pos)] else []) ++
    structPadsFrom inlineSize (f.offset + f.ty.inlineSize) fs

/-- Pure structural check for trivial non-resource `FidlType` (non-bool scalar primitive,
    fixed array of trivial elements, or tightly packed zero-padding value struct of trivial
    fields; reduces by `rfl`). -/
def isTrivialType : FidlType → Bool
  | .prim .bool => false
  | .prim _ => true
  | .array e _ => isTrivialType e
  | .struct sz fs false => goFields sz 0 fs
  | _ => false
where
  goFields (inlineSize pos : Nat) : List FidlField → Bool
    | [] => pos == inlineSize
    | ⟨_, ty, off⟩ :: fs =>
      (pos == off) && decide (off + ty.inlineSize ≤ inlineSize) &&
      isTrivialType ty && goFields inlineSize (off + ty.inlineSize) fs
termination_by structural t => t

/-- Pure structural check that decoding a `FidlType` never consumes OOL bytes (reduces by `rfl`). -/
def hasNoOol : FidlType → Bool
  | .prim _ | .strictEnum _ _ | .strictBits _ _ | .handle _ => true
  | .string _ _ | .vector _ _ _ | .table _ _ | .box _ | .ref _ _ _ => false
  | .array e _ => hasNoOol e
  | .struct _ fs _ => goFields fs
  | .union vs flex _ _ => !flex && goVariants vs
where
  goFields : List FidlField → Bool
    | [] => true
    | ⟨_, ty, _⟩ :: fs => hasNoOol ty && goFields fs
  goVariants : List FidlUnionVariant → Bool
    | [] => true
    | ⟨_, _, ty⟩ :: vs => decide (ty.inlineSize ≤ 4) && hasNoOol ty && goVariants vs
termination_by structural t => t

/-- Pure structural check that decoding a `FidlType` never consumes handles (reduces by `rfl`). -/
def hasNoHandles : FidlType → Bool
  | .prim _ | .strictEnum _ _ | .strictBits _ _ | .string _ _ => true
  | .handle _ | .table _ _ | .ref _ _ _ => false
  | .vector e _ _ | .array e _ | .box e => hasNoHandles e
  | .struct _ fs _ => goFields fs
  | .union vs flex _ _ => !flex && goVariants vs
where
  goFields : List FidlField → Bool
    | [] => true
    | ⟨_, ty, _⟩ :: fs => hasNoHandles ty && goFields fs
  goVariants : List FidlUnionVariant → Bool
    | [] => true
    | ⟨_, _, ty⟩ :: vs => hasNoHandles ty && goVariants vs
termination_by structural t => t

/-- Computable syntactic check that a `FidlType` contains no handle fields (and no flexible
    tables/unions or recursive `.ref` nodes that could consume unknown handles). -/
abbrev typeStrictlyHandleFree : FidlType → Bool := hasNoHandles

/-! ## 5. Wire-Shape Equivalence & Validation-Shape Refinement Predicates -/

/-- Two non-bool primitives of identical byte width have identical wire validation
    (including IEEE-754 `float32` <-> `int32`/`uint32` and `float64` <-> `int64`/`uint64`). -/
def primIntEquiv : FidlPrimType → FidlPrimType → Bool
  | .bool, .bool => true
  | .int8, .int8 | .int8, .uint8 | .uint8, .int8 | .uint8, .uint8 => true
  | .int16, .int16 | .int16, .uint16 | .uint16, .int16 | .uint16, .uint16 => true
  | .int32, .int32 | .int32, .uint32 | .int32, .float32
  | .uint32, .int32 | .uint32, .uint32 | .uint32, .float32
  | .float32, .int32 | .float32, .uint32 | .float32, .float32 => true
  | .int64, .int64 | .int64, .uint64 | .int64, .float64
  | .uint64, .int64 | .uint64, .uint64 | .uint64, .float64
  | .float64, .int64 | .float64, .uint64 | .float64, .float64 => true
  | _, _ => false

/-- Two primitives have identical `scalarBits?`-validated strict-enum / strict-bits semantics:
    integer primitives of equal width are equivalent (signedness ignored), while `bool`, `float32`,
    and `float64` have `scalarBits? = none` and match only themselves. -/
def primStrictScalarEquiv : FidlPrimType → FidlPrimType → Bool
  | .bool, .bool => true
  | .int8, .int8 | .int8, .uint8 | .uint8, .int8 | .uint8, .uint8 => true
  | .int16, .int16 | .int16, .uint16 | .uint16, .int16 | .uint16, .uint16 => true
  | .int32, .int32 | .int32, .uint32 | .uint32, .int32 | .uint32, .uint32 => true
  | .int64, .int64 | .int64, .uint64 | .uint64, .int64 | .uint64, .uint64 => true
  | .float32, .float32 => true
  | .float64, .float64 => true
  | _, _ => false

/-- Decidable structural wire-shape equivalence ignoring field/variant names and signedness
    of integer primitives, strict enums, and strict bits, while preserving `isResource` on
    structs, tables, and unions (reduces by `rfl` with no depth cap). -/
def wireShapeEquiv : FidlType → FidlType → Bool
  | .prim p1, .prim p2 => primIntEquiv p1 p2
  | .string m1 n1, .string m2 n2 => m1 == m2 && n1 == n2
  | .handle s1, .handle s2 => s1 == s2
  | .strictEnum p1 ms1, .strictEnum p2 ms2 => primStrictScalarEquiv p1 p2 && ms1 == ms2
  | .strictBits p1 m1, .strictBits p2 m2 => primStrictScalarEquiv p1 p2 && m1 == m2
  | .vector e1 m1 n1, .vector e2 m2 n2 => m1 == m2 && n1 == n2 && wireShapeEquiv e1 e2
  | .array e1 c1, .array e2 c2 => c1 == c2 && wireShapeEquiv e1 e2
  | .struct sz1 fs1 isRes1, .struct sz2 fs2 isRes2 =>
    sz1 == sz2 && isRes1 == isRes2 && goFields fs1 fs2
  | .table fs1 isRes1, .table fs2 isRes2 =>
    isRes1 == isRes2 && goTableFields fs1 fs2
  | .union vs1 fl1 nu1 isRes1, .union vs2 fl2 nu2 isRes2 =>
    fl1 == fl2 && nu1 == nu2 && isRes1 == isRes2 && goUnionVariants vs1 vs2
  | .box i1, .box i2 => wireShapeEquiv i1 i2
  | .ref n1 sz1 a1, .ref n2 sz2 a2 => n1 == n2 && sz1 == sz2 && a1 == a2
  | _, _ => false
where
  goFields : List FidlField → List FidlField → Bool
    | [], [] => true
    | ⟨_, ty1, off1⟩ :: fs1, ⟨_, ty2, off2⟩ :: fs2 =>
      off1 == off2 && wireShapeEquiv ty1 ty2 && goFields fs1 fs2
    | _, _ => false
  goTableFields : List FidlTableField → List FidlTableField → Bool
    | [], [] => true
    | ⟨ord1, _, ty1⟩ :: fs1, ⟨ord2, _, ty2⟩ :: fs2 =>
      ord1 == ord2 && wireShapeEquiv ty1 ty2 && goTableFields fs1 fs2
    | _, _ => false
  goUnionVariants : List FidlUnionVariant → List FidlUnionVariant → Bool
    | [], [] => true
    | ⟨ord1, _, ty1⟩ :: vs1, ⟨ord2, _, ty2⟩ :: vs2 =>
      ord1 == ord2 && wireShapeEquiv ty1 ty2 && goUnionVariants vs1 vs2
    | _, _ => false
termination_by structural t1 => t1

/-- Non-trivial fields of a struct (filtering out `isTrivialType` fields). -/
def structNonTriv (fs : List FidlField) : List FidlField :=
  fs.filter (fun f => !isTrivialType f.ty)

/-- Decidable validation-shape refinement: `t1` validates the exact same wire constraints as `t2`
    with `t1.inlineSize = t2.inlineSize` (so 8-byte alignment padding, `<= 4`-byte inline envelope
    thresholds, and vector/array element strides agree, while ignoring field names and trivial
    fields that do not change padding intervals; reduces by `rfl` with no depth cap). -/
def valValidRefines (t1 t2 : FidlType) : Bool :=
  wireShapeEquiv t1 t2 ||
  match t1, t2 with
  | .struct sz1 fs1 isRes1, .struct sz2 fs2 isRes2 =>
    (sz1 == sz2) &&
    (isRes1 == isRes2) &&
    structFieldsValidBool sz1 0 fs1 &&
    structFieldsValidBool sz2 0 fs2 &&
    (structPadsFrom sz1 0 fs1 == structPadsFrom sz2 0 fs2) &&
    goNonTriv fs1 (structNonTriv fs2)
  | _, _ => false
where
  goNonTriv : List FidlField → List FidlField → Bool
    | [], [] => true
    | [], _ :: _ => false
    | ⟨_, ty1, off1⟩ :: fs1, fs2 =>
      if isTrivialType ty1 then
        goNonTriv fs1 fs2
      else
        match fs2 with
        | [] => false
        | ⟨_, ty2, off2⟩ :: rest2 =>
          off1 == off2 && valValidRefines ty1 ty2 && goNonTriv fs1 rest2
termination_by structural t1 => t1

end Sdk.Vx.Specs.Fidl
