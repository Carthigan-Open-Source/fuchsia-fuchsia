/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Pure, total FIPS 180-4 SHA-256 implementation and RFC-0029 FIDL method ordinal
computation (`role = "proof"`, untrusted verification tooling).

* Every function is structurally recursive (zero `partial`, zero `unsafe`).
* All 32-bit word operations (`add32`, `rotr32`, `shr32`, `xor32`, `and32`,
  `ch`, `maj`) are implemented directly over Lean's native kernel `Nat`
  arithmetic (`+`, `-`, `*`, `/`, `%`) and constant-depth 2-bit crumb tables
  (zero `Nat.bitwise` well-founded recursion), so FIPS 180-4 test vectors and
  real Fuchsia method ordinals reduce rapidly in Lean 4's pure kernel
  (`by decide`, zero `native_decide`, zero `bv_decide`).
* Proves:
  - Output digest length is always 32 bytes (`sha256Bytes_length`, `sha256_size`).
  - Padding length is always a positive multiple of 64 bytes (`padMessage_length_mod`).
  - FIPS 180-4 official test vectors (`""`, `"abc"`, 2-block
    `"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"`).
  - RFC-0029 bit-63 invariant (`fidlSelectorOrdinal_msb_clear`,
    `fidlMethodOrdinal_lt_2_63`).
  - Exact ordinal agreement on all methods of `fidl.examples.routing.echo/Echo`,
    `fuchsia.examples/Echo`, and `fuchsia.io/Directory` (`Open` via
    `@selector("fuchsia.io/Directory.Open3")`, composed `Close`, and composed
    `GetAttributes`) by pure kernel `decide`.
-/

namespace FidlgenCurry.Verify.Sha256

/-! ### Kernel-Fast 32-bit Word Primitives (FIPS 180-4 §3.2, §4.1.2) -/

/-- Force call-by-value reduction of a `Nat` to a concrete literal in Lean's call-by-name
    kernel reducer before substituting it into `k` (prevents exponential re-evaluation of
    shared SHA-256 round variables). -/
@[inline] def forceNat {α : Type} (x : Nat) (k : Nat → α) : α :=
  match x with
  | 0 => k 0
  | n + 1 => k (n + 1)

/-- `2^32`. -/
def pow2_32 : Nat := 4294967296

/-- 32-bit addition modulo `2^32`. -/
@[inline] def add32 (a b : Nat) : Nat :=
  (a + b) % pow2_32

/-- 2-bit bitwise XOR (`0..3 × 0..3 → 0..3`). -/
@[inline] def xor2 (a b : Nat) : Nat :=
  match a, b with
  | 0, x => x
  | x, 0 => x
  | 1, 1 => 0 | 1, 2 => 3 | 1, 3 => 2
  | 2, 1 => 3 | 2, 2 => 0 | 2, 3 => 1
  | 3, 1 => 2 | 3, 2 => 1 | _, _ => 0

/-- 2-bit `Ch(x, y, z) = (x ∧ y) ⊕ (¬x ∧ z)`. -/
@[inline] def ch2 (x y z : Nat) : Nat :=
  match x with
  | 0 => z
  | 3 => y
  | 1 => (y % 2) + (z / 2) * 2
  | _ => (z % 2) + (y / 2) * 2

/-- 2-bit `Maj(x, y, z) = (x ∧ y) ⊕ (x ∧ z) ⊕ (y ∧ z)`. -/
@[inline] def maj2 (x y z : Nat) : Nat :=
  forceNat x fun x => forceNat y fun y => forceNat z fun z =>
    let lo := if (x % 2) + (y % 2) + (z % 2) ≥ 2 then 1 else 0
    let hi := if (x / 2) + (y / 2) + (z / 2) ≥ 2 then 2 else 0
    lo + hi

/-- 8-bit bitwise XOR via 4 crumbs (constant depth, zero well-founded recursion). -/
@[inline] def xor8 (a b : Nat) : Nat :=
  forceNat a fun a => forceNat b fun b =>
    xor2 (a % 4) (b % 4) +
    xor2 ((a / 4) % 4) ((b / 4) % 4) * 4 +
    xor2 ((a / 16) % 4) ((b / 16) % 4) * 16 +
    xor2 (a / 64) (b / 64) * 64

/-- 32-bit bitwise XOR via 4 bytes (constant depth). -/
@[inline] def xor32 (a b : Nat) : Nat :=
  forceNat a fun a => forceNat b fun b =>
    xor8 (a % 256) (b % 256) +
    xor8 ((a / 256) % 256) ((b / 256) % 256) * 256 +
    xor8 ((a / 65536) % 256) ((b / 65536) % 256) * 65536 +
    xor8 ((a / 16777216) % 256) ((b / 16777216) % 256) * 16777216

/-- 8-bit `Ch(x, y, z)` via 4 crumbs. -/
@[inline] def ch8 (x y z : Nat) : Nat :=
  forceNat x fun x => forceNat y fun y => forceNat z fun z =>
    ch2 (x % 4) (y % 4) (z % 4) +
    ch2 ((x / 4) % 4) ((y / 4) % 4) ((z / 4) % 4) * 4 +
    ch2 ((x / 16) % 4) ((y / 16) % 4) ((z / 16) % 4) * 16 +
    ch2 (x / 64) (y / 64) (z / 64) * 64

/-- FIPS 180-4 `Ch(x, y, z) = (x ∧ y) ⊕ (¬x ∧ z)` on 32-bit words. -/
@[inline] def ch (x y z : Nat) : Nat :=
  forceNat x fun x => forceNat y fun y => forceNat z fun z =>
    ch8 (x % 256) (y % 256) (z % 256) +
    ch8 ((x / 256) % 256) ((y / 256) % 256) ((z / 256) % 256) * 256 +
    ch8 ((x / 65536) % 256) ((y / 65536) % 256) ((z / 65536) % 256) * 65536 +
    ch8 ((x / 16777216) % 256) ((y / 16777216) % 256) ((z / 16777216) % 256) * 16777216

/-- 8-bit `Maj(x, y, z)` via 4 crumbs. -/
@[inline] def maj8 (x y z : Nat) : Nat :=
  forceNat x fun x => forceNat y fun y => forceNat z fun z =>
    maj2 (x % 4) (y % 4) (z % 4) +
    maj2 ((x / 4) % 4) ((y / 4) % 4) ((z / 4) % 4) * 4 +
    maj2 ((x / 16) % 4) ((y / 16) % 4) ((z / 16) % 4) * 16 +
    maj2 (x / 64) (y / 64) (z / 64) * 64

/-- FIPS 180-4 `Maj(x, y, z) = (x ∧ y) ⊕ (x ∧ z) ⊕ (y ∧ z)` on 32-bit words. -/
@[inline] def maj (x y z : Nat) : Nat :=
  forceNat x fun x => forceNat y fun y => forceNat z fun z =>
    maj8 (x % 256) (y % 256) (z % 256) +
    maj8 ((x / 256) % 256) ((y / 256) % 256) ((z / 256) % 256) * 256 +
    maj8 ((x / 65536) % 256) ((y / 65536) % 256) ((z / 65536) % 256) * 65536 +
    maj8 ((x / 16777216) % 256) ((y / 16777216) % 256) ((z / 16777216) % 256) * 16777216

/-- 32-bit right rotation `ROTR^n(x)` using native GMP `div`/`mod`/`mul`/`pow`. -/
@[inline] def rotr32 (x n : Nat) : Nat :=
  forceNat x fun x =>
    let p := 2 ^ n
    let q := 2 ^ (32 - n)
    (x / p) + (x % p) * q

/-- FIPS 180-4 `Σ₀(x) = ROTR²(x) ⊕ ROTR¹³(x) ⊕ ROTR²²(x)`. -/
@[inline] def bigSigma0 (x : Nat) : Nat :=
  forceNat x fun x => xor32 (xor32 (rotr32 x 2) (rotr32 x 13)) (rotr32 x 22)

/-- FIPS 180-4 `Σ₁(x) = ROTR⁶(x) ⊕ ROTR¹¹(x) ⊕ ROTR²⁵(x)`. -/
@[inline] def bigSigma1 (x : Nat) : Nat :=
  forceNat x fun x => xor32 (xor32 (rotr32 x 6) (rotr32 x 11)) (rotr32 x 25)

/-- FIPS 180-4 `σ₀(x) = ROTR⁷(x) ⊕ ROTR¹⁸(x) ⊕ SHR³(x)`. -/
@[inline] def smallSigma0 (x : Nat) : Nat :=
  forceNat x fun x => xor32 (xor32 (rotr32 x 7) (rotr32 x 18)) (x / 8)

/-- FIPS 180-4 `σ₁(x) = ROTR¹⁷(x) ⊕ ROTR¹⁹(x) ⊕ SHR¹⁰(x)`. -/
@[inline] def smallSigma1 (x : Nat) : Nat :=
  forceNat x fun x => xor32 (xor32 (rotr32 x 17) (rotr32 x 19)) (x / 1024)

/-! ### FIPS 180-4 Constants (§4.2.2, §5.3.3) -/

/-- The 64 SHA-256 round constants `K[0..63]` (first 32 bits of the fractional parts
    of the cube roots of the first 64 primes). -/
def roundConstants : List Nat := [
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5,
  0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3,
  0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc,
  0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
  0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13,
  0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3,
  0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5,
  0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208,
  0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2
]

/-- 8-word SHA-256 hash state `H[0..7]` / working variables `(a..h)`. -/
structure State where
  h0 : Nat
  h1 : Nat
  h2 : Nat
  h3 : Nat
  h4 : Nat
  h5 : Nat
  h6 : Nat
  h7 : Nat
  deriving Repr, DecidableEq

/-- FIPS 180-4 §5.3.3 initial hash value `H^(0)`. -/
def initState : State := {
  h0 := 0x6a09e667
  h1 := 0xbb67ae85
  h2 := 0x3c6ef372
  h3 := 0xa54ff53a
  h4 := 0x510e527f
  h5 := 0x9b05688c
  h6 := 0x1f83d9ab
  h7 := 0x5be0cd19
}

/-- 16-word sliding schedule window `(W[t], W[t+1], ..., W[t+15])`. -/
structure W16 where
  w0 : Nat
  w1 : Nat
  w2 : Nat
  w3 : Nat
  w4 : Nat
  w5 : Nat
  w6 : Nat
  w7 : Nat
  w8 : Nat
  w9 : Nat
  w10 : Nat
  w11 : Nat
  w12 : Nat
  w13 : Nat
  w14 : Nat
  w15 : Nat
  deriving Repr, DecidableEq

/-! ### Compression Function (FIPS 180-4 §6.2.2) -/

/-- Run all remaining SHA-256 compression rounds structurally over the list of round
    constants, forcing each round's new words (`h0'`, `h4'`, `wNext`) strictly so the
    kernel evaluates every 64-round block in strictly linear time `O(64)`. -/
def compressRounds (h0 h1 h2 h3 h4 h5 h6 h7 : Nat)
    (w0 w1 w2 w3 w4 w5 w6 w7 w8 w9 w10 w11 w12 w13 w14 w15 : Nat) : List Nat → State
  | [] => { h0, h1, h2, h3, h4, h5, h6, h7 }
  | k :: ks =>
    forceNat ((h7 + bigSigma1 h4 + ch h4 h5 h6 + k + w0) % pow2_32) fun t1 =>
    forceNat ((bigSigma0 h0 + maj h0 h1 h2) % pow2_32) fun t2 =>
    forceNat ((t1 + t2) % pow2_32) fun h0' =>
    forceNat ((h3 + t1) % pow2_32) fun h4' =>
    forceNat ((smallSigma1 w14 + w9 + smallSigma0 w1 + w0) % pow2_32) fun wNext =>
      compressRounds h0' h0 h1 h2 h4' h4 h5 h6
                     w1 w2 w3 w4 w5 w6 w7 w8 w9 w10 w11 w12 w13 w14 w15 wNext ks

/-- Compress a single 512-bit block (`W16`) into the running hash state. -/
def compressBlock (st : State) (w : W16) : State :=
  match st, w with
  | { h0, h1, h2, h3, h4, h5, h6, h7 },
    { w0, w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11, w12, w13, w14, w15 } =>
    match compressRounds h0 h1 h2 h3 h4 h5 h6 h7
                         w0 w1 w2 w3 w4 w5 w6 w7 w8 w9 w10 w11 w12 w13 w14 w15
                         roundConstants with
    | { h0 := f0, h1 := f1, h2 := f2, h3 := f3, h4 := f4, h5 := f5, h6 := f6, h7 := f7 } =>
      forceNat (add32 h0 f0) fun r0 =>
      forceNat (add32 h1 f1) fun r1 =>
      forceNat (add32 h2 f2) fun r2 =>
      forceNat (add32 h3 f3) fun r3 =>
      forceNat (add32 h4 f4) fun r4 =>
      forceNat (add32 h5 f5) fun r5 =>
      forceNat (add32 h6 f6) fun r6 =>
      forceNat (add32 h7 f7) fun r7 =>
        { h0 := r0, h1 := r1, h2 := r2, h3 := r3, h4 := r4, h5 := r5, h6 := r6, h7 := r7 }

/-! ### Padding & Block Parsing (FIPS 180-4 §5.1.1) -/

/-- Consume 4 big-endian bytes into a 32-bit word (`Nat`) and return the remainder. -/
@[inline] def takeBe32 : List UInt8 → Nat × List UInt8
  | b0 :: b1 :: b2 :: b3 :: rest =>
    (b0.toNat * 16777216 + b1.toNat * 65536 + b2.toNat * 256 + b3.toNat, rest)
  | rest => (0, rest)

/-- Consume a 64-byte block into a `W16` schedule window and return the remaining bytes. -/
def takeBlock (bs : List UInt8) : W16 × List UInt8 :=
  let (w0, r0) := takeBe32 bs
  let (w1, r1) := takeBe32 r0
  let (w2, r2) := takeBe32 r1
  let (w3, r3) := takeBe32 r2
  let (w4, r4) := takeBe32 r3
  let (w5, r5) := takeBe32 r4
  let (w6, r6) := takeBe32 r5
  let (w7, r7) := takeBe32 r6
  let (w8, r8) := takeBe32 r7
  let (w9, r9) := takeBe32 r8
  let (w10, r10) := takeBe32 r9
  let (w11, r11) := takeBe32 r10
  let (w12, r12) := takeBe32 r11
  let (w13, r13) := takeBe32 r12
  let (w14, r14) := takeBe32 r13
  let (w15, r15) := takeBe32 r14
  ({ w0, w1, w2, w3, w4, w5, w6, w7, w8, w9, w10, w11, w12, w13, w14, w15 }, r15)

/-- Encode a 32-bit word (`Nat`) as 4 big-endian bytes. -/
def wordToBeBytes (w : Nat) : List UInt8 :=
  [ UInt8.ofNat (w / 16777216),
    UInt8.ofNat (w / 65536),
    UInt8.ofNat (w / 256),
    UInt8.ofNat w ]

/-- Encode a 64-bit natural number as 8 big-endian bytes (for FIPS 180-4 message bit length). -/
def u64ToBeBytes (n : Nat) : List UInt8 :=
  [ UInt8.ofNat (n / 72057594037927936),
    UInt8.ofNat (n / 281474976710656),
    UInt8.ofNat (n / 1099511627776),
    UInt8.ofNat (n / 4294967296),
    UInt8.ofNat (n / 16777216),
    UInt8.ofNat (n / 65536),
    UInt8.ofNat (n / 256),
    UInt8.ofNat n ]

/-- Number of `0x00` padding bytes after the `0x80` delimiter so that
    `(len + 1 + zeroPadLen len + 8) % 64 = 0`. -/
def zeroPadLen (len : Nat) : Nat :=
  let rem := (len + 1) % 64
  if rem ≤ 56 then 56 - rem else 120 - rem

/-- Pad `msg` per FIPS 180-4 §5.1.1 to a positive multiple of 64 bytes. -/
def padMessage (msg : List UInt8) : List UInt8 :=
  let len := msg.length
  let bitLen := len * 8
  msg ++ [0x80] ++ List.replicate (zeroPadLen len) 0x00 ++ u64ToBeBytes bitLen

/-- Compress `numBlocks` sequential 64-byte blocks (structurally recursive on `numBlocks`). -/
def processNBlocks (st : State) : Nat → List UInt8 → State
  | 0, _ => st
  | n + 1, bs =>
    let (w, rest) := takeBlock bs
    processNBlocks (compressBlock st w) n rest

/-- Serialize the 8-word SHA-256 state to its 32-byte big-endian digest. -/
def stateToBytes (st : State) : List UInt8 :=
  wordToBeBytes st.h0 ++ wordToBeBytes st.h1 ++
  wordToBeBytes st.h2 ++ wordToBeBytes st.h3 ++
  wordToBeBytes st.h4 ++ wordToBeBytes st.h5 ++
  wordToBeBytes st.h6 ++ wordToBeBytes st.h7

/-- Compute the FIPS 180-4 SHA-256 digest of a byte list (always 32 bytes). -/
def sha256Bytes (msg : List UInt8) : List UInt8 :=
  let padded := padMessage msg
  stateToBytes (processNBlocks initState (padded.length / 64) padded)

/-- Compute the FIPS 180-4 SHA-256 digest of a `ByteArray` (always 32 bytes). -/
def sha256 (data : ByteArray) : ByteArray :=
  ByteArray.mk (Array.mk (sha256Bytes data.data.toList))

/-! ### Pure UTF-8 & Hex Helpers -/

/-- Pure RFC-3629 UTF-8 encoding of a single Unicode scalar value. -/
def utf8EncodeChar (c : Char) : List UInt8 :=
  let n := c.toNat
  if n ≤ 0x7f then
    [UInt8.ofNat n]
  else if n ≤ 0x7ff then
    [UInt8.ofNat (0xc0 + (n / 64)),
     UInt8.ofNat (0x80 + (n % 64))]
  else if n ≤ 0xffff then
    [UInt8.ofNat (0xe0 + (n / 4096)),
     UInt8.ofNat (0x80 + ((n / 64) % 64)),
     UInt8.ofNat (0x80 + (n % 64))]
  else
    [UInt8.ofNat (0xf0 + (n / 262144)),
     UInt8.ofNat (0x80 + ((n / 4096) % 64)),
     UInt8.ofNat (0x80 + ((n / 64) % 64)),
     UInt8.ofNat (0x80 + (n % 64))]

/-- Pure total UTF-8 encoding of a `String` as `List UInt8` (kernel-reducible). -/
def stringToUtf8Bytes (s : String) : List UInt8 :=
  s.toList.flatMap utf8EncodeChar

/-- Lowercase hexadecimal character for a 4-bit nibble. -/
def hexNibble (n : Nat) : Char :=
  match n % 16 with
  | 0 => '0' | 1 => '1' | 2 => '2' | 3 => '3'
  | 4 => '4' | 5 => '5' | 6 => '6' | 7 => '7'
  | 8 => '8' | 9 => '9' | 10 => 'a' | 11 => 'b'
  | 12 => 'c' | 13 => 'd' | 14 => 'e' | _ => 'f'

/-- Render a byte list as a lowercase hexadecimal string. -/
def bytesToHex (bs : List UInt8) : String :=
  String.ofList (bs.flatMap fun b => [hexNibble (b.toNat / 16), hexNibble b.toNat])

/-- Compute the SHA-256 digest of a `String` (UTF-8 encoded) as 32 bytes. -/
def sha256String (s : String) : List UInt8 :=
  sha256Bytes (stringToUtf8Bytes s)

/-- Compute the SHA-256 digest of a `String` as a 64-character lowercase hex string. -/
def sha256Hex (s : String) : String :=
  bytesToHex (sha256String s)

/-! ### RFC-0029 FIDL Method Ordinals -/

/-- Read the first 8 bytes of a SHA-256 digest as a little-endian `UInt64` and clear
    bit 63 (`b7 % 128`) per Fuchsia FIDL RFC-0029. -/
def digestToFidlOrdinal (bs : List UInt8) : UInt64 :=
  let b (i : Nat) : Nat := (bs.getD i 0).toNat
  let raw : Nat :=
    b 0 +
    b 1 * 0x100 +
    b 2 * 0x10000 +
    b 3 * 0x1000000 +
    b 4 * 0x100000000 +
    b 5 * 0x10000000000 +
    b 6 * 0x1000000000000 +
    (b 7 % 128) * 0x100000000000000
  UInt64.ofNat raw

/-- Compute the RFC-0029 64-bit FIDL method ordinal from an explicit selector string
    (e.g. `"fuchsia.io/Directory.Open3"`). -/
def fidlSelectorOrdinal (selector : String) : UInt64 :=
  digestToFidlOrdinal (sha256String selector)

/-- Compute the RFC-0029 64-bit FIDL method ordinal for `<library>/<protocol>.<method>`. -/
def fidlMethodOrdinal (library protocol method : String) : UInt64 :=
  fidlSelectorOrdinal s!"{library}/{protocol}.{method}"

/-! ### Structural & RFC-0029 Theorems -/

/-- `padMessage` always produces a positive multiple of 64 bytes. -/
theorem padMessage_length_mod (msg : List UInt8) :
    (padMessage msg).length % 64 = 0 ∧ 64 ≤ (padMessage msg).length := by
  unfold padMessage zeroPadLen u64ToBeBytes
  simp only [List.length_append, List.length_cons, List.length_nil, List.length_replicate]
  split <;> omega

/-- `stateToBytes` always emits 32 bytes. -/
theorem stateToBytes_length (st : State) : (stateToBytes st).length = 32 := by
  simp [stateToBytes, wordToBeBytes]

/-- `sha256Bytes` always produces a 32-byte digest. -/
theorem sha256Bytes_length (msg : List UInt8) : (sha256Bytes msg).length = 32 :=
  stateToBytes_length _

/-- `sha256` on `ByteArray` always produces a 32-byte digest. -/
theorem sha256_size (data : ByteArray) : (sha256 data).size = 32 := by
  unfold sha256 ByteArray.size
  simp [sha256Bytes_length]

/-- Every `digestToFidlOrdinal` fits strictly below `2^63` (bit 63 clear). -/
theorem digestToFidlOrdinal_lt_2_63 (bs : List UInt8) :
    (digestToFidlOrdinal bs).toNat < 2 ^ 63 := by
  unfold digestToFidlOrdinal
  dsimp only
  have h0 : (bs.getD 0 0).toNat < 256 := UInt8.toNat_lt _
  have h1 : (bs.getD 1 0).toNat < 256 := UInt8.toNat_lt _
  have h2 : (bs.getD 2 0).toNat < 256 := UInt8.toNat_lt _
  have h3 : (bs.getD 3 0).toNat < 256 := UInt8.toNat_lt _
  have h4 : (bs.getD 4 0).toNat < 256 := UInt8.toNat_lt _
  have h5 : (bs.getD 5 0).toNat < 256 := UInt8.toNat_lt _
  have h6 : (bs.getD 6 0).toNat < 256 := UInt8.toNat_lt _
  have h7 : (bs.getD 7 0).toNat % 128 < 128 := Nat.mod_lt _ (by omega)
  have hraw :
      (bs.getD 0 0).toNat + (bs.getD 1 0).toNat * 0x100 +
      (bs.getD 2 0).toNat * 0x10000 + (bs.getD 3 0).toNat * 0x1000000 +
      (bs.getD 4 0).toNat * 0x100000000 + (bs.getD 5 0).toNat * 0x10000000000 +
      (bs.getD 6 0).toNat * 0x1000000000000 +
      ((bs.getD 7 0).toNat % 128) * 0x100000000000000 < 2 ^ 63 := by
    omega
  simp only [UInt64.toNat, UInt64.ofNat, BitVec.toNat_ofNat]
  rw [Nat.mod_eq_of_lt (by omega : _ < 2 ^ 64)]
  exact hraw

/-- Every `fidlSelectorOrdinal` fits strictly below `2^63` (bit 63 clear). -/
theorem fidlSelectorOrdinal_lt_2_63 (selector : String) :
    (fidlSelectorOrdinal selector).toNat < 2 ^ 63 :=
  digestToFidlOrdinal_lt_2_63 _

/-- Every `fidlMethodOrdinal` fits strictly below `2^63` (bit 63 clear). -/
theorem fidlMethodOrdinal_lt_2_63 (library protocol method : String) :
    (fidlMethodOrdinal library protocol method).toNat < 2 ^ 63 :=
  fidlSelectorOrdinal_lt_2_63 _

/-- RFC-0029 bit-63 invariant: the MSB of every FIDL selector ordinal is strictly 0. -/
theorem fidlSelectorOrdinal_msb_clear (selector : String) :
    (fidlSelectorOrdinal selector &&& 0x8000000000000000) = 0 := by
  have hlt := fidlSelectorOrdinal_lt_2_63 selector
  apply UInt64.eq_of_toBitVec_eq
  apply BitVec.eq_of_getLsbD_eq
  intro i hi
  simp only [UInt64.toBitVec_and, BitVec.getLsbD_and, UInt64.toBitVec_ofNat]
  have hcase : i < 63 ∨ i = 63 := by omega
  rcases hcase with h63 | rfl
  · have hmsb : (0x8000000000000000#64).getLsbD i = false := by
      rw [BitVec.getLsbD_ofNat]
      have hpow : (0x8000000000000000 : Nat) = 2 ^ 63 := by decide
      rw [hpow, Nat.testBit_two_pow]
      simp [show 63 ≠ i by omega]
    simp [hmsb]
  · have hbit : (fidlSelectorOrdinal selector).toBitVec[63] = false := by
      rw [BitVec.getElem_eq_testBit_toNat, UInt64.toNat_toBitVec]
      exact Nat.testBit_lt_two_pow hlt
    simp [hbit]

/-! ### FIPS 180-4 Test Vector Proofs (Pure Kernel `decide +kernel`) -/

/-- FIPS 180-4 empty-string vector: `SHA-256("")`. -/
theorem sha256_vector_empty :
    sha256Hex "" =
      "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855" := by
  decide +kernel

/-- FIPS 180-4 1-block vector: `SHA-256("abc")`. -/
theorem sha256_vector_abc :
    sha256Hex "abc" =
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" := by
  decide +kernel

/-- FIPS 180-4 2-block (56-byte) vector:
    `SHA-256("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")`. -/
theorem sha256_vector_two_block :
    sha256Hex "abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq" =
      "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1" := by
  decide +kernel

/-- `ByteArray` entry point agrees on the FIPS 180-4 `"abc"` vector. -/
theorem sha256_byteArray_abc :
    bytesToHex (sha256 (ByteArray.mk #[0x61, 0x62, 0x63])).data.toList =
      "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad" := by
  decide +kernel

/-! ### Real Fuchsia Protocol Ordinal Proofs (Pure Kernel `decide +kernel`) -/

/-- `fidl.examples.routing.echo/Echo.EchoString` (`echo.fidl.json`). -/
theorem ordinal_routing_echo_echoString :
    fidlMethodOrdinal "fidl.examples.routing.echo" "Echo" "EchoString" =
      0x638ea3c09c0084f2 := by
  decide +kernel

/-- `fuchsia.examples/Echo.EchoString` (`fuchsia_examples.fidl.json`). -/
theorem ordinal_fuchsia_examples_echoString :
    fidlMethodOrdinal "fuchsia.examples" "Echo" "EchoString" =
      0x75b8274e52d9a616 := by
  decide +kernel

/-- `fuchsia.examples/Echo.SendString` (`fuchsia_examples.fidl.json`). -/
theorem ordinal_fuchsia_examples_sendString :
    fidlMethodOrdinal "fuchsia.examples" "Echo" "SendString" =
      0x5ce4c23c86c5d471 := by
  decide +kernel

/-- `fuchsia.examples/Echo.OnString` (`fuchsia_examples.fidl.json`). -/
theorem ordinal_fuchsia_examples_onString :
    fidlMethodOrdinal "fuchsia.examples" "Echo" "OnString" =
      0x132e5bed81197eeb := by
  decide +kernel

/-- `fuchsia.examples/Echo.SendConfig` (`fuchsia_examples.fidl.json`). -/
theorem ordinal_fuchsia_examples_sendConfig :
    fidlMethodOrdinal "fuchsia.examples" "Echo" "SendConfig" =
      0x3fa9af3f2088ea45 := by
  decide +kernel

/-- `fuchsia.io/Directory.Open` via `@selector("fuchsia.io/Directory.Open3")`
    (`fuchsia_io.fidl.json`). -/
theorem ordinal_fuchsia_io_directory_open :
    fidlMethodOrdinal "fuchsia.io" "Directory" "Open3" =
      0x568ddcb9a9cbb6d9 := by
  decide +kernel

/-- `fuchsia.unknown/Closeable.Close` (composed into `fuchsia.io/Directory`). -/
theorem ordinal_fuchsia_unknown_closeable_close :
    fidlMethodOrdinal "fuchsia.unknown" "Closeable" "Close" =
      0x74f5d243849cb458 := by
  decide +kernel

/-- `fuchsia.io/Node.GetAttributes` (composed into `fuchsia.io/Directory`). -/
theorem ordinal_fuchsia_io_node_getAttributes :
    fidlMethodOrdinal "fuchsia.io" "Node" "GetAttributes" =
      0x3d4396a638ea053b := by
  decide +kernel

end FidlgenCurry.Verify.Sha256
