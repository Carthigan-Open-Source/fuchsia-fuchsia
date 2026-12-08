/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Codec.Adler32
public import Specs.Codec.Inflate

/-!
# RFC 1950 `zlib` Stream Format (`Specs.Codec.Zlib`)

- **Layer / Role**: Trusted pure specification model (`Role::Spec`, 0 theorems).
- **Purpose & Key Exports**: `zlibDecode : List (BitVec 8) → Option (List (BitVec 8))`, the meaning
  of "a valid zlib stream for `payload`": the RFC 1950 header, an RFC 1951 DEFLATE body
  (`inflateRaw` + `lz77Exec` from [`Inflate.lean`](Inflate.lean)), and the big-endian Adler-32
  trailer (`adler32Pure` from [`Adler32.lean`](Adler32.lean)).
- **Strictness contract**: `zlibDecode comp = some payload` (with defaults `allowEmptyDist = false`,
  `strictWindow = true`) implies zlib `v1.3.2` `inflate` (`windowBits = 15`) accepts `comp` and
  produces `payload`. Rules (`inflate.c` `HEAD` / `CHECK`): `(CMF * 256 + FLG) % 31 = 0`
  ("incorrect header check"), `CM = 8` ("unknown compression method"), `CINFO ≤ 7` ("invalid window
  size"), `FDICT = 0` (otherwise `inflate` returns `Z_NEED_DICT`), every back-reference distance
  `≤ 2^(CINFO + 8)` when `strictWindow = true` (whereas stock `zlib` without `-DINFLATE_STRICT` only
  bounds distances by the 32 KiB window, `strictWindow = false`), `inflateRaw` with
  `allowEmptyDist`, the Adler-32 trailer of the output ("incorrect data check"), and **no** bytes
  after the trailer (stricter than `uncompress`, which ignores them).
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Codec.Deflate

/-- RFC 1950 decoding of a complete zlib stream (see the module header for the rule list).
    The body after the 2-byte header is decoded with
    `inflateRaw (bytesToBits body) allowEmptyDist singleSym`; when `strictWindow = true` (default),
    distances are bounded by `2 ^ (CINFO + 8)` in addition to `lz77Exec`'s `32768` bound; the bits
    after the final block are rounded down to whole bytes (zlib discards the partial byte before
    reading the trailer) and must be exactly the 4-byte big-endian `adler32Pure 1 out` of the
    decoded output. -/
def zlibDecode (stream : List (BitVec 8))
    (allowEmptyDist : Bool := false) (strictWindow : Bool := true)
    (singleSym : SingleSymPolicy := .len1) : Option (List (BitVec 8)) :=
  match stream with
  | cmf :: flg :: body => do
    check ((cmf.toNat * 256 + flg.toNat) % 31 == 0)
    check (cmf.toNat % 16 == 8)
    let cinfo := cmf.toNat / 16
    check (cinfo ≤ 7)
    check (flg.toNat / 32 % 2 == 0)
    let (toks, rest) ← inflateRaw (bytesToBits body) allowEmptyDist singleSym
    check (!strictWindow || toks.all fun
      | .copy _ dist => dist ≤ 2 ^ (cinfo + 8)
      | .lit _ => true)
    let out ← lz77Exec toks
    let trailer := rest.drop (rest.length % 8)
    check (trailer.length == 32)
    let (a3, t) ← readBits 8 trailer
    let (a2, t) ← readBits 8 t
    let (a1, t) ← readBits 8 t
    let (a0, _) ← readBits 8 t
    check (BitVec.ofNat 64 (((a3 * 256 + a2) * 256 + a1) * 256 + a0) == adler32Pure 1#64 out)
    some out
  | _ => none

end Specs.Codec.Deflate
