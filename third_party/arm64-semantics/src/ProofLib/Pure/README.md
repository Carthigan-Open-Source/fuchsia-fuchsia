# `ProofLib/Pure`: ISA-Free Byte, Slice, Alignment, ASCII, SIMD, & Protobuf Theory

[`ProofLib/Pure.lean`](../Pure.lean) re-exports `Arm64.Trusted.Pure` together with all six modules below (automatically included in `public import ProofLib`). `ProofLib/Pure/` depends **only** on `Init` and `Arm64.Trusted.Pure` — zero `Iris`, machine-state, or separation-logic imports (`pure-import-boundary`) — so pure functional model files (`**/Proofs/Pure/**`) can `public import ProofLib.Pure` with minimal `.olean` overhead.

| Module | Namespace | Purpose |
|---|---|---|
| [`Bytes.lean`](Bytes.lean) | `Carbon.Pure` | `readSlice` / `writeSlice`, `Arm64.leBytes*` ↔ `word*OfBytesLE` round-trips, 128-bit/64-bit pair bridges, ELF prefix invariance |
| [`Slice.lean`](Slice.lean) | `Carbon.Pure` | Prefix-loop functional models (`mapPrefix`, `copyPrefix`, `fillPrefix`) and 1-step slice update lemmas |
| [`Align.lean`](Align.lean) | `Carbon.Pure` | Page & `:lo12:` bitvector algebra, scaled `:lo12:` shift round-trips, and `Nat` alignment helpers |
| [`Ascii.lean`](Ascii.lean) | `Carbon.Pure` | `asciiToUpper`, unsigned-subtraction range checks, `0xdf` bitmask case-clearing, and 256-entry LUT bridge |
| [`SimdLanes.lean`](SimdLanes.lean) | `Carbon.Pure` | 128-bit AdvSIMD lane extraction, packing, permutes, `TBL`/`TBX`, and fixed-point `SQDMULH`/`SQRDMULH` arithmetic |
| [`Protobuf.lean`](Protobuf.lean) | `Carbon.Pure.Protobuf` | `WireType`, canonical `encodeVarint` / permissive `decodeVarint`, field keys, length-delimited payloads, and `skipField` |

> **Namespace reminder:** Little-endian packers `leBytes16`, `leBytes32`, `leBytes64`, `leBytes128` and decoders `word16OfBytesLE`, `word32OfBytesLE`, `word64OfBytesLE`, `word128OfBytesLE` live in **`Arm64`** (`open Arm64`). All combinators and lemmas in this directory live in **`Carbon.Pure`** (or **`Carbon.Pure.Protobuf`** for `Protobuf.lean`).

---

## 1. Byte-Buffer Slicing & Little-Endian Round-Trips ([`Bytes.lean`](Bytes.lean))

- **Length `@[simp]` lemmas**: `bytesLE_length`, `bytesOfWordLE_length`, `leBytes16_length` (`= 2`), `leBytes32_length` (`= 4`), `leBytes64_length` (`= 8`), `leBytes128_length` (`= 16`).
- **Trusted encoding unification**: `leBytes16_eq_bytesLE`, `leBytes32_eq_bytesLE`, `leBytes64_eq_bytesLE`, `bytesOfWordLE_eq_leBytes32`, `wordOfBytesLE_eq_word32OfBytesLE`.
- **Encode/decode round-trips (`@[simp]` forward + reverse)**:
  - `word16OfBytesLE_leBytes16`, `word32OfBytesLE_leBytes32`, `wordOfBytesLE_bytesOfWordLE`, `word64OfBytesLE_leBytes64`, `word128OfBytesLE_leBytes128`
  - `leBytes16_word16OfBytesLE`, `leBytes32_word32OfBytesLE`, `bytesOfWordLE_wordOfBytesLE`, `leBytes64_word64OfBytesLE`, `leBytes128_word128OfBytesLE` (each yielding `(xs.drop off).take N`)
- **Subslice combinators & laws** (used directly by `ptsTo_focus` / `ptsTo_unfocus` and `@[abi_struct_pack]`):
  - `readSlice (bs : List (BitVec 8)) (off len : Nat) := (bs.drop off).take len`
  - `writeSlice (bs : List (BitVec 8)) (off : Nat) (patch : List (BitVec 8)) := bs.take off ++ patch ++ bs.drop (off + patch.length)`
  - Core laws: `readSlice_length`, `writeSlice_length`, `readSlice_writeSlice_same`, `readSlice_writeSlice_disjoint`, `writeSlice_writeSlice_same`, `writeSlice_singleton_eq_set`, `split_slice_three`
  - `++`-spine decomposition: `readSlice_append_left`, `readSlice_append_right`, `readSlice_append_span`, `readSlice_zero_exact`, `readSlice_zero_append_two`, `writeSlice_append_left`, `writeSlice_append_right`, `writeSlice_zero_append_two`
- **128-bit / paired 64-bit bridge (`LDP`/`STP` ↔ `LDR Q`/`STR Q`)**: `leBytes128_eq_append_leBytes64`, `leBytes128_append`, `word128OfBytesLE_leBytes64_pair` (`_exact`, `_assoc`), `word64OfBytesLE_leBytes128_{lo,hi}` (`_append_lo`, `_append_hi`).
- **ELF header prefix invariance**: `listGetByte_take`, `listReadU16LE_take`, `listReadU32LE_take`, `listReadU64LE_take`.

---

## 2. Prefix-Loop Slice Combinators ([`Slice.lean`](Slice.lean))

Functional loop-invariant models for byte-by-byte memory loops (each supports both `List.set` and `writeSlice` single-byte updates):

| Combinator | Definition | Key Lemmas |
|---|---|---|
| `mapPrefix f i bs` | `(bs.take i).map f ++ bs.drop i` | `mapPrefix_zero`, `mapPrefix_length`, `mapPrefix_of_ge`, `mapPrefix_getElem_of_lt`, `mapPrefix_getElem_of_ge`, `mapPrefix_set_step`, `mapPrefix_writeSlice_step` |
| `copyPrefix src dst i` | `src.take i ++ dst.drop i` | `copyPrefix_zero`, `copyPrefix_length`, `copyPrefix_set_step`, `copyPrefix_writeSlice_step`, `copyPrefix_full` |
| `fillPrefix b i dst` | `List.replicate (min i dst.length) b ++ dst.drop i` | `fillPrefix_zero`, `fillPrefix_length`, `fillPrefix_set_step`, `fillPrefix_writeSlice_step`, `fillPrefix_of_ge`, `fillPrefix_full` |

---

## 3. Page, `:lo12:`, & Alignment Algebra ([`Align.lean`](Align.lean))

- **Page / `:lo12:` decomposition (`Arm64.Obj.pageOf`, `Arm64.Obj.lo12Of`)**: `pageOf_and_lo12Of`, `pageOf_or_lo12Of`, `pageOf_add_lo12Of`, `lo12Of_add_pageOf`, `lo12Of_toNat_lt` (`< 4096`), `lo12Of_toNat_lt_pageSize`, `lo12Of_pageOf`, `pageOf_lo12Of`, `pageOf_idem`, `lo12Of_idem`.
- **Scaled `:lo12:` shift & 32→64 zero-extend round-trips** (for `ADRP` + scaled `LDR`/`STR` relocations):
  - `zeroExtend64_and_0xfff32_setWidth32`, `and_0xfff_ushiftRight_and_0xfff`, `ushiftRight_shiftLeft_eq_and_allOnes`
  - `lo12_scale{0,1,2,3,4}_roundtrip` and `lo12_scale{0,1,2,3,4}_zeroExtend32_roundtrip` (requiring `x &&& (2^k - 1) = 0#64` for scale `k ∈ {1..4}`).
- **`Nat` alignment bounds (`Arm64.Process.*`)**: `pageAlignDown_le`, `pageAlignDown_mod`, `le_pageAlignUp`, `pageAlignUp_mod`, `le_alignUp16`, `alignUp16_mod`.

---

## 4. ASCII Range, Case-Mapping, & LUT Bridges ([`Ascii.lean`](Ascii.lean))

- **Case conversion**: `asciiToUpper (b : BitVec 8)` (`'a'..'z' → 'A'..'Z'`), `asciiToUpper_of_lower`, `asciiToUpper_of_not_lower`, `asciiToUpper_idem`.
- **Unsigned-subtraction range idioms** (compiled `SUB` + `CMP` checks): `sub_0x61_ule_0x19_iff_8`, `sub_0x61_ult_0x1a_iff_8`, `sub_0x61_ule_0x19_iff_32`, `sub_0x61_ult_0x1a_iff_32`.
- **32-bit truncate & `0xdf` bit-clear**: `truncate8_zeroExtend32_sub_0x20`, `and_0xdf_eq_sub_0x20_of_lower`, `truncate8_zeroExtend32_and_0xdf_of_lower`.
- **256-entry lookup table equivalence**: `lut256_lookup_eq` (`lut.length = 256` and pointwise match implies `lut[b.toNat] = f b`).

---

## 5. 128-Bit AdvSIMD Lane Algebra ([`SimdLanes.lean`](SimdLanes.lean))

All operations are `@[expose]` over `BitVec 128` with `@[simp]` lane-indexing laws (`lane{8,16,32,64}_*`):

- **Extraction & extensionality**: `lane{8,16,32,64}`, signed `sLane{8,16,32,64}` (`sLane*_bounds`), `getLsbD_lane*`, `lane*_eq_extractLsb'`, `lane*_of_ge`, cross-width `lane16_eq_append_lane8` / `lane32_eq_append_lane16` / `lane64_eq_append_lane32` / `append_lane64`, and extensionality `eq_of_lane{8,16,32,64}_eq`.
- **Packing & 16-byte LE memory bridge**: `ofFn{8,16,32,64}`, `lanes{8,16,32,64}`, `ofLanes{8,16,32,64}`, `ofFn*_lane*`, `lanes*_length`, `lane*_ofLanes*`, `leBytes128_eq_lanes8`, `word128OfBytesLE_eq_ofFn8`, `ofLanes8_eq_word128OfBytesLE`, `lane{8,16,32,64}_word128OfBytesLE`, `word{16,32,64}OfBytesLE_leBytes128`.
- **Broadcast, map, bitwise, modular arithmetic, & shifts**: `simdDup{8,16,32,64}`, `simdMap1_{8,16,32,64}`, `simdMap2_{8,16,32,64}`, `simdAnd`/`simdOrr`/`simdEor`/`simdBic`/`simdNot`, `simdAdd*`/`simdSub*`/`simdMul*`, `simdShl*`/`simdUshr*`/`simdSshr*`.
- **Permutes, byte lookup, & slides**: `simdZip{1,2}_{8,16,32,64}`, `simdUzp{1,2}_{8,16,32,64}`, `simdTrn{1,2}_{8,16,32,64}` (plus `ZIP`/`UZP` 16-bit inverses `simdUzp{1,2}_16_zip1_zip2`, `simdZip{1,2}_16_uzp1_uzp2`), `simdTbl1..4`, `simdTbx1..4`, `simdRev64_{8,16,32}`, `simdExt`.
- **Fixed-point `SQDMULH` / `SQRDMULH`**: `signedSat{16,32}`, `sqdmulh{16,32}`, `sqrdmulh{16,32}`, `sqdmulh{16,32}Sat`, `sqrdmulh{16,32}Sat`, `simdSqdmulh{16,32}`, `simdSqrdmulh{16,32}`, plus non-saturation integer bridges (`sqdmulh{16,32}_toInt_of_not_min`, `sqrdmulh{16,32}_toInt_of_not_min`, `sqdmulh{16,32}_of_abs_lt`, `sLane{16,32}_simdSqdmulh{16,32}_of_abs_lt`, `sLane{16,32}_simdSqrdmulh{16,32}_of_abs_lt`).
- **Multiply/shift-accumulate, narrowing, select, & rotate idioms**: `simdMla{8,16,32}`, `simdMls{8,16,32}`, `simdUsra{8,16,32,64}`, `simdSsra{8,16,32,64}`, `simdXtn{8,16,32}`, `simdXtn2_{8,16,32}`, `simdShrn{8,16,32}`, `simdShrn2_{8,16,32}`, `simdBsl`/`simdBit`/`simdBif` (`*_xor_eq`), `shl_add_ushr_eq_rotateLeft`, `add_self_add_ushr63_eq_rotateLeft1`.

---

## 6. Pure Protobuf Wire Format ([`Protobuf.lean`](Protobuf.lean))

Lives in `namespace Carbon.Pure.Protobuf` (paired with separation-logic cursor contracts in [`../Codec/README.md`](../Codec/README.md)):

- **Wire types**: `inductive WireType` (`.varint`, `.sixtyFourBit`, `.lengthDelimited`, `.startGroup`, `.endGroup`, `.thirtyTwoBit`), `WireType.toCode`, `WireType.toUInt8`, `WireType.ofLow3?` (`ofLow3?_toCode`, `toCode_lt_6`, `toCode_injective`, `ofLow3?_eq_some_iff`).
- **Varints (1–10 byte LEB128)**: `encodeVarint`, `decodeVarint` (`decodeVarintLoop`, `decodeVarintAux`), `IsCanonicalVarint`, with `encodeVarint_length_bounds`, `decodeVarint_encodeVarint{,_append}`, `encodeVarint_prefix_injective`, `decodeVarint_eq_some_consumed`, `decodeVarint_prefix`, `decodeVarint_length_{bounds,lt}`, `isCanonicalVarint_encodeVarint`, `isCanonicalVarint_iff_eq_encodeVarint`, `decodeVarint_overlong_ne_encodeVarint`.
- **Field keys & length-delimited slices**: `minTag` (`1`), `maxTag` (`0x1fffffff`), `ValidTag`, `encodeKey`, `decodeKey`, `encodeLenDelim`, `decodeLenDelim`, with `decodeKey_encodeKey{,_append}`, `encodeKey_prefix_injective`, `decodeKey_length_{bounds,lt}`, `decodeKey_validTag`, `decodeLenDelim_encodeLenDelim{,_append}`, `encodeLenDelim_prefix_injective`, `decodeLenDelim_length_lt`.
- **Bounded-depth field skipping**: `recursionLimit` (`100`), `skipField`, `skipFieldWithTag` (enforces matching `(tag, .endGroup)` on `.startGroup`), `skipField_zero`, `skipField_endGroup`, `skipFieldWithTag_eq_skipField_of_ne_startGroup`, `skipField_length_{lt,le}`, `skipFieldWithTag_length_{lt,le}`, `skipFieldWithTag_startGroup_unfold`, and encoded-field round-trips `skipField_encode{Varint,Fixed64,Fixed32,LenDelim}_append` / `skipFieldWithTag_emptyGroup_append`.
