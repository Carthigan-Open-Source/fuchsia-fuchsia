/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

/-!
# RFC 1951 DEFLATE Pure Decoder Model (`Specs.Codec.Inflate`)

- **Layer / Role**: Trusted pure specification model (`Role::Spec`, 0 theorems). Imports nothing but
  Lean core, so it can be audited in isolation.
- **Purpose & Key Exports**:
  - `LZ77Token` (`lit b` / `copy len dist`) and the total LZ77 interpreter `lz77Exec`, the
    semantic meaning of an RFC 1951 symbol stream: `.lit b` appends `b`; `.copy len dist` requires
    `3 ≤ len ≤ 258`, `1 ≤ dist ≤ 32768` and `dist ≤ out.length`, and appends `len` bytes copied one
    at a time from `dist` bytes back (so overlapping copies such as `dist = 1` run-lengths work).
  - `BitStream` (`List Bool`, LSB-first: bit `i` of byte `k` is index `8k + i`, `bytesToBits`),
    `readBits` (LSB-first fixed-width fields), the RFC 1951 §3.2.2 canonical Huffman code
    construction `huffCodes` (from code lengths; codes are read MSB-of-code first) and
    `huffDecode`, the zlib `inftrees.c` acceptance check `huffLensValid`, and `SingleSymPolicy`
    for 1-symbol dynamic Huffman tables (`len1` default, `strictLit`, `anyLen`).
  - `decodeBlock : BitStream → (allowEmptyDist : Bool := false) →
    (singleSym : SingleSymPolicy := .len1) → Option (Bool × List LZ77Token × BitStream)`
    (stored / fixed / dynamic blocks; BFINAL, the block's tokens, the remaining bits) and
    `inflateRaw`, which decodes blocks up to and including the final one and concatenates their
    tokens (back-references may cross block boundaries; `lz77Exec` runs over the concatenation).
  - The RFC 1950 wrapper `zlibDecode` lives in [`Zlib.lean`](Zlib.lean) (using `adler32Pure` from
    [`Adler32.lean`](Adler32.lean)).
- **Strictness contract**: with the defaults `allowEmptyDist = false` and `singleSym = .len1`,
  every bitstream this model accepts is accepted by zlib `v1.3.2` `inflate` (`inflate.c` /
  `inftrees.c` / `inffast.c`) with the same output; where zlib is more permissive (an all-zero
  distance code-length table, enabled via `allowEmptyDist = true`) the default model is stricter.
  `singleSym = .strictLit` additionally rejects 1-symbol literal/length tables (as `fdeflate`
  does), while `singleSym = .anyLen` grants permissive **decoder latitude** for 1-symbol
  literal/length and distance tables of code length `1..15` (`code = 0..0` of length `L`, all
  non-zero `L`-bit prefixes unassigned, giving at most one valid codeword and an unambiguous
  decoded output). Every rejection rule cites the corresponding `inflate.c` / `inftrees.c` error.
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Codec.Deflate

/-- One RFC 1951 LZ77 symbol: a literal byte, or a back-reference copying `len` bytes from
    `dist` bytes before the current end of the output. -/
inductive LZ77Token where
  /-- Literal byte `b` (RFC 1951 literal/length symbols `0..255`). -/
  | lit (b : BitVec 8)
  /-- Back-reference `<len, dist>` (RFC 1951 length symbols `257..285` + distance symbols `0..29`). -/
  | copy (len dist : Nat)
  deriving DecidableEq, Repr

/-- Append `n` bytes to `out`, each copied from `dist` bytes before the current end
    (RFC 1951 §3.2: "the referenced string may overlap the current position"). -/
def lz77CopyBytes (out : List (BitVec 8)) (dist : Nat) : Nat → List (BitVec 8)
  | 0 => out
  | n + 1 => lz77CopyBytes (out ++ [out.getD (out.length - dist) 0#8]) dist n

/-- Execute one LZ77 token on the output produced so far. A back-reference is valid only for
    RFC 1951 lengths `3..258`, distances `1..32768`, and distances that do not reach before the
    start of the output (zlib `inflate`: "invalid distance too far back"). -/
def lz77Step (out : List (BitVec 8)) : LZ77Token → Option (List (BitVec 8))
  | .lit b => some (out ++ [b])
  | .copy len dist =>
    if 3 ≤ len ∧ len ≤ 258 ∧ 1 ≤ dist ∧ dist ≤ 32768 ∧ dist ≤ out.length then
      some (lz77CopyBytes out dist len)
    else none

/-- Execute a token list starting from previously produced output `out`. -/
def lz77ExecFrom (out : List (BitVec 8)) : List LZ77Token → Option (List (BitVec 8))
  | [] => some out
  | t :: ts =>
    match lz77Step out t with
    | some out' => lz77ExecFrom out' ts
    | none => none

/-- The LZ77 interpreter: the bytes denoted by a token stream (`none` if any back-reference is
    invalid). -/
def lz77Exec (ts : List LZ77Token) : Option (List (BitVec 8)) :=
  lz77ExecFrom [] ts

/-! ## RFC 1951 §3.1.1 bit stream -/

/-- A DEFLATE bit stream, least-significant bit of each byte first: bit `i` of byte `k` of the
    compressed data is element `8 * k + i`. -/
abbrev BitStream := List Bool

/-- The bits of a byte string in RFC 1951 order (`BitStream` convention). -/
def bytesToBits (bs : List (BitVec 8)) : BitStream :=
  bs.flatMap fun b => (List.range 8).map fun i => b.getLsbD i

/-- Read an `n`-bit unsigned field stored least-significant bit first (RFC 1951 §3.1.1: header
    fields, extra bits, stored-block `LEN`/`NLEN`). `none` if fewer than `n` bits remain. -/
def readBits : Nat → BitStream → Option (Nat × BitStream)
  | 0, bs => some (0, bs)
  | n + 1, b :: bs =>
    match readBits n bs with
    | some (v, rest) => some ((if b then 1 else 0) + 2 * v, rest)
    | none => none
  | _ + 1, [] => none

/-- `none` unless `c` holds (guard in the `Option` monad). -/
def check (c : Bool) : Option Unit := if c then some () else none

/-! ## RFC 1951 §3.2.2 canonical Huffman codes -/

/-- `bl_count[len]`: number of symbols whose code length is `len`. -/
def huffLenCount (lens : List Nat) (len : Nat) : Nat :=
  (lens.filter (· == len)).length

/-- `next_code[len]` of RFC 1951 §3.2.2 step 2:
    `next_code[1] = 0`, `next_code[len + 1] = (next_code[len] + bl_count[len]) << 1`. -/
def huffNextCode (lens : List Nat) : Nat → Nat
  | 0 => 0
  | 1 => 0
  | len + 2 => (huffNextCode lens (len + 1) + huffLenCount lens (len + 1)) * 2

/-- The canonical Huffman code (RFC 1951 §3.2.2 step 3) defined by the code lengths `lens`
    (`lens[sym]`, `0` = unused): the list of `(sym, len, code)` for every used symbol, where `code`
    is `next_code[len]` plus the number of smaller symbols with the same length. -/
def huffCodes (lens : List Nat) : List (Nat × Nat × Nat) :=
  ((List.range lens.length).zip lens).filterMap fun (sym, len) =>
    if len = 0 then none
    else some (sym, len,
      huffNextCode lens len + ((lens.take sym).filter (· == len)).length)

/-- Decode one symbol: read bits one at a time, most-significant bit of the code first
    (RFC 1951 §3.1.1), until the `len` bits read so far equal some `(sym, len, code)` of `codes`.
    At most 15 bits are read; `none` if no code matches (zlib: "invalid code"). -/
def huffDecodeAux (codes : List (Nat × Nat × Nat)) :
    Nat → Nat → Nat → BitStream → Option (Nat × BitStream)
  | 0, _, _, _ => none
  | fuel + 1, len, acc, b :: bs =>
    let acc' := 2 * acc + (if b then 1 else 0)
    match codes.find? (fun (_, l, c) => l == len + 1 && c == acc') with
    | some (sym, _, _) => some (sym, bs)
    | none => huffDecodeAux codes fuel (len + 1) acc' bs
  | _ + 1, _, _, [] => none

/-- Decode one Huffman-coded symbol with the code table `codes` (from `huffCodes`). -/
def huffDecode (codes : List (Nat × Nat × Nat)) (bs : BitStream) : Option (Nat × BitStream) :=
  huffDecodeAux codes 15 0 0 bs

/-- `left` after processing lengths `1..len` in `inftrees.c` (`left = 1; for len: left <<= 1;
    left -= count[len]`), as an integer: negative iff the lengths are over-subscribed
    (once negative it stays negative), `0` at `len = 15` iff the code is complete. -/
def huffLeft (lens : List Nat) : Nat → Int
  | 0 => 1
  | len + 1 => 2 * huffLeft lens len - (huffLenCount lens (len + 1) : Int)

/-- Code-length acceptance of zlib `inflate_table` (`inftrees.c`), made stricter where noted:
    - every length is `≤ 15` (`MAXBITS`);
    - not over-subscribed (`inftrees.c`: `if (left < 0) return -1`, "invalid ... code lengths set");
    - complete (`left = 0`), except that when `allowSingle` (literal/length and distance tables,
      not the code-length code: `if (left > 0 && (type == CODES || max != 1)) return -1`) a code
      consisting of exactly one length-1 symbol is accepted.
    Stricter than zlib: an all-zero table (`max == 0`, accepted by `inflate_table` for every
    table type) is rejected. (`deflate`'s `build_tree` always assigns at least two codes.) -/
def huffLensValid (allowSingle : Bool) (lens : List Nat) : Bool :=
  lens.all (· ≤ 15) &&
  (huffLeft lens 15 == 0 ||
    (allowSingle && huffLenCount lens 1 == 1 && lens.all (fun l => l == 0 || l == 1)))

/-- Policy for incomplete 1-symbol dynamic Huffman tables in `decodeDynamicHeader`:
    - `len1` (default): `zlib` `inftrees.c` / RFC 1951 §3.2.7 ("is encoded using one bit") —
      literal/length and distance tables may have a single symbol of bit length `1`; lengths
      `2..15` are rejected.
    - `strictLit`: `fdeflate` — literal/length tables must be complete (no 1-symbol table),
      while distance tables may have a single symbol of bit length `1`.
    - `anyLen`: **decoder latitude** — a 1-symbol canonical Huffman table with unique non-zero
      length `1..15` (`code = 0..0` of length `L`, all non-zero `L`-bit prefixes unassigned) has
      at most one valid codeword and an unambiguous decoded output (`huffCodes` assigns
      `[(sym, L, 0)]`), as accepted by `miniz_oxide` `≤ 0.8.9`. -/
inductive SingleSymPolicy where
  | len1
  | strictLit
  | anyLen
  deriving DecidableEq, Repr

/-! ## RFC 1951 §3.2.5 length / distance symbol tables -/

/-- Base length of length symbols `257..285` (RFC 1951 §3.2.5; zlib `lbase`). -/
def lenBase : List Nat :=
  [3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31,
   35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258]

/-- Extra bits of length symbols `257..285` (RFC 1951 §3.2.5; zlib `lext`). -/
def lenExtra : List Nat :=
  [0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2,
   3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0]

/-- Base distance of distance symbols `0..29` (RFC 1951 §3.2.5; zlib `dbase`). -/
def distBase : List Nat :=
  [1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193,
   257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577]

/-- Extra bits of distance symbols `0..29` (RFC 1951 §3.2.5; zlib `dext`). -/
def distExtra : List Nat :=
  [0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6,
   7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13]

/-! ## RFC 1951 §3.2.3–§3.2.7 block decoding -/

/-- Decode the Huffman-coded symbols of one compressed block up to and including end-of-block
    (symbol `256`), accumulating tokens in reverse. -/
def decodeSymsAux (litCodes distCodes : List (Nat × Nat × Nat)) :
    Nat → List LZ77Token → BitStream → Option (List LZ77Token × BitStream)
  | 0, _, _ => none
  | fuel + 1, acc, bs => do
    let (sym, bs) ← huffDecode litCodes bs
    if sym < 256 then
      decodeSymsAux litCodes distCodes fuel (.lit (BitVec.ofNat 8 sym) :: acc) bs
    else if sym = 256 then
      some (acc.reverse, bs)
    else if sym ≤ 285 then
      let li := sym - 257
      let (le, bs) ← readBits (lenExtra.getD li 0) bs
      let len := lenBase.getD li 0 + le
      let (dsym, bs) ← huffDecode distCodes bs
      check (dsym ≤ 29)
      let (de, bs) ← readBits (distExtra.getD dsym 0) bs
      let dist := distBase.getD dsym 0 + de
      decodeSymsAux litCodes distCodes fuel (.copy len dist :: acc) bs
    else none

/-- Decode the symbols of one compressed block (every symbol consumes at least one bit, so
    `bs.length + 1` steps suffice). -/
def decodeSyms (litCodes distCodes : List (Nat × Nat × Nat)) (bs : BitStream) :
    Option (List LZ77Token × BitStream) :=
  decodeSymsAux litCodes distCodes (bs.length + 1) [] bs

/-- Read `n` bytes (8 bits each, LSB first) as literal tokens (stored-block payload). -/
def readStoredBytes : Nat → BitStream → Option (List LZ77Token × BitStream)
  | 0, bs => some ([], bs)
  | n + 1, bs => do
    let (b, bs) ← readBits 8 bs
    let (rest, bs) ← readStoredBytes n bs
    some (.lit (BitVec.ofNat 8 b) :: rest, bs)

/-- Stored block (`BTYPE = 00`, RFC 1951 §3.2.4) after the 3 header bits: skip to the next byte
    boundary, read `LEN` and `NLEN` (16 bits each), require `NLEN = ~LEN`, then `LEN` raw bytes. -/
def decodeStored (bs : BitStream) : Option (List LZ77Token × BitStream) := do
  let bs := bs.drop (bs.length % 8)
  let (len, bs) ← readBits 16 bs
  let (nlen, bs) ← readBits 16 bs
  check (len + nlen == 0xffff)
  readStoredBytes len bs

/-- Order in which code-length code lengths are transmitted (RFC 1951 §3.2.7; zlib `order`). -/
def clOrder : List Nat := [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15]

/-- Decode the `total` literal/length + distance code lengths with the code-length code `clCodes`
    (RFC 1951 §3.2.7), accumulating in reverse (`acc.head?` is the previous length). -/
def decodeCodeLensAux (clCodes : List (Nat × Nat × Nat)) (total : Nat) :
    Nat → List Nat → BitStream → Option (List Nat × BitStream)
  | 0, _, _ => none
  | fuel + 1, acc, bs =>
    if acc.length ≥ total then some (acc.reverse, bs) else do
    let (sym, bs) ← huffDecode clCodes bs
    if sym < 16 then
      decodeCodeLensAux clCodes total fuel (sym :: acc) bs
    else
      let (val, n, bs) ← (if sym = 16 then do
          let prev ← acc.head?
          let (r, bs) ← readBits 2 bs
          some (prev, 3 + r, bs)
        else if sym = 17 then do
          let (r, bs) ← readBits 3 bs
          some (0, 3 + r, bs)
        else do
          let (r, bs) ← readBits 7 bs
          some (0, 11 + r, bs))
      check (acc.length + n ≤ total)
      decodeCodeLensAux clCodes total fuel (List.replicate n val ++ acc) bs

/-- Dynamic-Huffman block (`BTYPE = 10`, RFC 1951 §3.2.7) after the 3 header bits: returns the
    literal/length and distance code tables and the remaining bits. -/
def decodeDynamicHeader (bs : BitStream) (allowEmptyDist : Bool := false)
    (singleSym : SingleSymPolicy := .len1) :
    Option (List (Nat × Nat × Nat) × List (Nat × Nat × Nat) × BitStream) := do
  let (hlit, bs) ← readBits 5 bs
  let (hdist, bs) ← readBits 5 bs
  let (hclen, bs) ← readBits 4 bs
  let nlen := hlit + 257
  let ndist := hdist + 1
  check (nlen ≤ 286 && ndist ≤ 30)
  let ncode := hclen + 4
  let (clRaw, bs) ← (List.range ncode).foldlM (init := ([], bs))
    fun (acc, bs) _ => do
      let (v, bs) ← readBits 3 bs
      some (acc ++ [v], bs)
  let clLens := (List.range 19).map fun sym =>
    match (clOrder.zip clRaw).find? (fun (s, _) => s == sym) with
    | some (_, l) => l
    | none => 0
  check (huffLensValid false clLens)
  let (lens, bs) ← decodeCodeLensAux (huffCodes clLens) (nlen + ndist)
    (nlen + ndist + 1) [] bs
  let litLens := lens.take nlen
  let distLens := lens.drop nlen
  check (litLens.getD 256 0 != 0)
  let singleAny (ls : List Nat) : Bool :=
    ls.all (· ≤ 15) && (ls.filter (· != 0)).length == 1
  let litOk := match singleSym with
    | .strictLit => huffLensValid false litLens
    | .len1 => huffLensValid true litLens
    | .anyLen => huffLensValid true litLens || singleAny litLens
  let distOk := (allowEmptyDist && distLens.all (· == 0)) || match singleSym with
    | .strictLit | .len1 => huffLensValid true distLens
    | .anyLen => huffLensValid true distLens || singleAny distLens
  check litOk
  check distOk
  some (huffCodes litLens, huffCodes distLens, bs)

/-- Fixed literal/length code lengths (RFC 1951 §3.2.6), symbols `0..287`. -/
def fixedLitLens : List Nat :=
  List.replicate 144 8 ++ List.replicate 112 9 ++ List.replicate 24 7 ++ List.replicate 8 8

/-- Fixed distance code lengths (RFC 1951 §3.2.6): 32 codes of 5 bits (symbols `30`, `31` are
    rejected when decoded). -/
def fixedDistLens : List Nat := List.replicate 32 5

/-- Decode one DEFLATE block (RFC 1951 §3.2.3): `BFINAL` (1 bit), `BTYPE` (2 bits), then a stored
    (`00`), fixed-Huffman (`01`), or dynamic-Huffman (`10`) block. `BTYPE = 11` is rejected.
    Returns `(BFINAL, the block's tokens, the remaining bits)`. -/
def decodeBlock (bs : BitStream) (allowEmptyDist : Bool := false)
    (singleSym : SingleSymPolicy := .len1) :
    Option (Bool × List LZ77Token × BitStream) := do
  let (bfinal, bs) ← readBits 1 bs
  let (btype, bs) ← readBits 2 bs
  let (toks, bs) ←
    if btype = 0 then decodeStored bs
    else if btype = 1 then decodeSyms (huffCodes fixedLitLens) (huffCodes fixedDistLens) bs
    else if btype = 2 then do
      let (litCodes, distCodes, bs) ← decodeDynamicHeader bs allowEmptyDist singleSym
      decodeSyms litCodes distCodes bs
    else none
  some (bfinal == 1, toks, bs)

/-- Decode blocks until (and including) the one with `BFINAL = 1`, concatenating their tokens. -/
def inflateRawAux : Nat → BitStream → (allowEmptyDist : Bool := false) →
    (singleSym : SingleSymPolicy := .len1) → Option (List LZ77Token × BitStream)
  | 0, _, _, _ => none
  | fuel + 1, bs, allowEmptyDist, singleSym => do
    let (final, toks, bs) ← decodeBlock bs allowEmptyDist singleSym
    if final then some (toks, bs) else do
      let (rest, bs) ← inflateRawAux fuel bs allowEmptyDist singleSym
      some (toks ++ rest, bs)

/-- Raw DEFLATE (RFC 1951) decoding of a byte-aligned bit stream: the concatenated tokens of all
    blocks through the final one, and the bits after the final block (every block consumes at least
    3 bits, so `bs.length + 1` steps suffice). -/
def inflateRaw (bs : BitStream) (allowEmptyDist : Bool := false)
    (singleSym : SingleSymPolicy := .len1) :
    Option (List LZ77Token × BitStream) :=
  inflateRawAux (bs.length + 1) bs allowEmptyDist singleSym

end Specs.Codec.Deflate
