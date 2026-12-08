# `ProofLib/Codec`, `ProofLib/Pure`, & `ProofLib/Specs`: Wire Cursors, Pure Helpers, & `AllocIface`

All modules documented here are re-exported automatically by `public import ProofLib`:
- [`Prost.lean`](Prost.lean) ([`../Codec.lean`](../Codec.lean), `namespace Carbon.Codec.Prost`): separation-logic read/write slice cursors, raw-wire windows, and Protobuf / `prost` decode/encode specs & loop invariants.
- [`../Pure/`](../Pure.lean) (`namespace Carbon.Pure` & `Carbon.Pure.Protobuf`): ISA-free alignment, ASCII, byte slicing, loop prefixes, 111 AdvSIMD lane operations, and pure Protobuf wire codecs.
- [`../Specs/Allocator.lean`](../Specs/Allocator.lean) (`namespace Carbon.Specs`): standard `malloc`/`free`/`calloc` `AbiSpec`s and the existential `AllocIface` bundle.

---

## 1. Protobuf / `prost` Cursors & Loop Invariants ([`Prost.lean`](Prost.lean))

Open with `open Carbon.Codec.Prost Carbon.Pure.Protobuf`:

### Read Cursors, Raw-Wire Windows, & Write Buffers

| Predicate (`Carbon.Codec.Prost`) | Spatial Footprint & Purpose |
|---|---|
| `SliceCursorOwn curPtr endPtr dq rem` | Owns remaining unread wire slice `ptsTo curPtr dq rem` with `curPtr.toNat + rem.length = endPtr.toNat ≤ USER_VA_LIMIT`. |
| `SliceWindowOwn basePtr curPtr endPtr dq rawWireBytes consumed rem` | Tracks `rawWireBytes = consumed ++ rem` over `ptsTo basePtr dq rawWireBytes` so decoders advance `curPtr` while **preserving the full `rawWireBytes` slice intact** for downstream MAC or signature verification! |
| `RustSliceRefCellOwn` / `PtrEndCellOwn` / `CursorCellOwn` | 16-byte in-memory cursor cells (`&mut &[u8]` `[curPtr, len]` vs `(curPtr, endPtr)` pointer pair, unified by `CursorCellByLayout`). Includes sub-slice carving & rejoining lemmas for length-delimited nested messages (`decodeLenDelim`). |
| `BufMutSliceOwn basePtr written cap` | Write buffer `ptsTo basePtr .full written ∗ ptsToUninit (basePtr + written.length) (cap - written.length)`, with `put_byte`, `put_slice`, `put_varint`, `put_varint_of_spare10`, `put_key`, `put_len_delim`, and `put_raw_len_delim`. |
| `VecBufMutOwn vecAddr dataPtr written cap` | 24-byte `Vec<u8>` header (`VecHeaderOwn`) paired with `BufMutSliceOwn dataPtr written cap`. |

### `prost::encoding` `AbiSpec` Templates & Loop Invariants

- **LEB128 varint loop invariants**: `VarintLoopPure rem₀ taken rem i shift acc` (`.init`, `.eof`, `.step_done_lt9`, `.step_cont_lt9`, `.step_done_9`, `.step_err_9`, `.step_cont_9`) and spatial `VarintLoopInv` (`.init`), connecting unrolled/looping 10-byte varint parsers directly to `Carbon.Pure.Protobuf.decodeVarint`.
- **Reusable `AbiSpec` contracts** (each paired with `*_frameX16` and `*_frameX30`):
  - `decodeVarintSliceSpec`, `decodeVarintWindowSpec` (`decodeVarintWindow_of_slice`)
  - `decodeKeySpec` (`KeyReturnAbi`, `KeyOkRegs`)
  - `skipFieldSpec`, `skipFieldWithTagSpec` (bounded by `recursionLimit = 100`)
  - `encodeVarintBufSpec`, `encodeVarintVecSpec`
- **Whole-message field-dispatch loop invariant (`ProtoDecodeLoopInv`)**:
  - `protoDecodeLoop` & `protoDecodeMessage` (`protoDecodeLoop_fuel_irrel`), paired with `ProtoDecodeLoopInv` (`.init`, `.step_field`, `.step_scalar_last_wins`, `.step_repeated_append`, `.step_skip_unknown`, `.finish_ok`, `.finish_err_key`) for out-of-order field tags, last-wins scalar fields, repeated-field appends, and unknown-field skipping.

---

## 2. ISA-Free Pure Theory (`ProofLib/Pure/*`)

`ProofLib/Pure/` depends only on `Arm64.Trusted.ISA` byte/bit primitives (zero `Iris` or machine-state imports), making it safe to use in pure model proofs as well as machine proofs:

| Module | Namespace | Key Definitions & Lemmas |
|---|---|---|
| [`../Pure/Align.lean`](../Pure/Align.lean) | `Carbon.Pure` | Power-of-two alignment round-up/down, mask-to-modulo bridges (`(x &&& 15) = 0 ↔ x.toNat % 16 = 0`). |
| [`../Pure/Ascii.lean`](../Pure/Ascii.lean) | `Carbon.Pure` | `asciiToUpper` and ASCII character-class range lemmas. |
| [`../Pure/Bytes.lean`](../Pure/Bytes.lean) | `Carbon.Pure` | **`readSlice bs off len`**, **`writeSlice bs off patch`**, and `@[simp]` round-trip & `++`-spine slicing lemmas for `Arm64.leBytes16/32/64/128` ↔ `word16/32/64/128OfBytesLE` (used directly by `ptsTo_focus` / `ptsTo_unfocus`). |
| [`../Pure/Slice.lean`](../Pure/Slice.lean) | `Carbon.Pure` | Prefix-loop functional models `mapPrefix`, `copyPrefix`, and `fillPrefix` with 1-step advancement (`_zero`, `_step`, `_full`) lemmas for byte/memory loops. |
| [`../Pure/SimdLanes.lean`](../Pure/SimdLanes.lean) | `Carbon.Pure` | **111 `@[expose]` AdvSIMD lane operations** + 241 algebraic lemmas: `lane8/16/32/64`, `sLane8/16/32/64`, `lanes*` / `ofLanes*`, `simdDup*`, `simdMap1_*`, `simdMap2_*`, `simdAdd*`, `simdSub*`, `simdMul*`, `simdShl*`, `simdUshr*`, `simdSshr*`, `simdZip1/2_*`, `simdUzp1/2_*`, `simdTrn1/2_*`, `simdTbl1..4`, `simdTbx1..4`, `simdRev64_*`, `simdExt`, `simdSqdmulh16/32`, `simdSqrdmulh16/32`. |
| [`../Pure/Protobuf.lean`](../Pure/Protobuf.lean) | `Carbon.Pure.Protobuf` | `WireType` (`.varint`, `.sixtyFourBit`, `.lengthDelimited`, `.startGroup`, `.endGroup`, `.thirtyTwoBit`), `encodeVarint`, `decodeVarint`, `IsCanonicalVarint`, `ValidTag`, `encodeKey`, `decodeKey`, `encodeLenDelim`, `decodeLenDelim`, `skipField`, `skipFieldWithTag` + round-trip & length-decrease theorems. |

> **Namespace reminder for `leBytes64`:** Little-endian integer packers `leBytes16`, `leBytes32`, `leBytes64`, `leBytes128` and decoders `word*OfBytesLE` live in **`Arm64`** (`open Arm64`), while `readSlice` and `writeSlice` live in **`Carbon.Pure`**.

---

## 3. Existential Heap-Allocator Interface ([`../Specs/Allocator.lean`](../Specs/Allocator.lean))

Client libraries (including `Carbon.ABI.Rust` `Vec<u8>` / `String` drop & grow contracts) parameterize over an abstract C/Rust allocator via `Carbon.Specs.AllocIface` rather than depending on a concrete allocator implementation:

```lean
structure AllocIface where
  Ctx             : SepProp
  isPers          : SepPersistent Ctx := by infer_instance
  HeapInv         : SepProp
  AllocBlock      : BitVec 64 → Nat → SepProp
  mallocAddr      : BitVec 64
  freeAddr        : BitVec 64
  mallocStackNeed : Nat := 0
  freeStackNeed   : Nat := 0
  malloc_ok       : ∀ onExit, AbiCallOk onExit mallocAddr Ctx (mallocAbiSpec HeapInv AllocBlock mallocStackNeed)
  free_ok         : ∀ onExit, AbiCallOk onExit freeAddr   Ctx (freeAbiSpec   HeapInv AllocBlock freeStackNeed)
```

- **Standard allocator `AbiSpec`s** (`namespace Carbon.Specs`, all `@[expose]` with `*_frameX16` and `*_frameX30`):
  - **`mallocAbiSpec heapInv allocBlock stackNeed`**: takes `heapInv`, returns disjunctive `(⌜ptr = 0#64⌝ ∗ heapInv) ∨ₛ (⌜ptr ≠ 0#64 ∧ ptr.toNat % 16 = 0 ∧ ptr.toNat + req ≤ 2^64⌝ ∗ ptsToUninit ptr req ∗ allocBlock ptr req ∗ heapInv)` (case-split in callers with `sym_split_or`!).
  - **`freeAbiSpec`** (plus specialized **`freeNullAbiSpec`** for `ptr = 0#64` and **`freeBlockAbiSpec`** consuming `ptsToUninit ptr sz ∗ allocBlock ptr sz`).
  - **`callocAbiSpec`**: returns `0#64` on overflow/OOM or zero-initialized `ptsTo ptr .full (List.replicate (n * sz) 0#8) ∗ allocBlock ptr (n * sz) ∗ heapInv`.
- **`AllocIface` caller helpers**: `a.mallocSpec`, `a.freeSpec`, `a.malloc_ok_in_ctx`, `a.free_ok_in_ctx`, `a.free_null_ok_in_ctx`, `a.free_ptsTo_ok_in_ctx` (automatically reclaims initialized `ptsTo ptr .full bs` into `ptsToUninit` before freeing!).
