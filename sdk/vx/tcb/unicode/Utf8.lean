/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Canonical kernel-reducible RFC-3629 UTF-8 validation and encode/decode specification
(`role = "trusted"`, definitions only -- zero theorems, zero tactics).
Lives below FIDL and Zircon so both share one UTF-8 TCB without an inverted dependency.
-/
module

namespace Sdk.Vx.Tcb.Unicode

@[expose] public section

abbrev Byte := BitVec 8

/-- Check whether `b` is a UTF-8 continuation byte (`0x80..0xBF`). -/
def isUtf8Cont (b : Byte) : Bool :=
  0x80#8 ≤ b && b ≤ 0xBF#8

/-- Strict RFC-3629 UTF-8 validation (rejects overlongs, surrogates, and > U+10FFFF). -/
def isValidUtf8 : List Byte → Bool
  | [] => true
  | b0 :: rest =>
    if b0 ≤ 0x7F#8 then
      isValidUtf8 rest
    else if 0xC2#8 ≤ b0 && b0 ≤ 0xDF#8 then
      match rest with
      | b1 :: rest' => isUtf8Cont b1 && isValidUtf8 rest'
      | _ => false
    else if b0 == 0xE0#8 then
      match rest with
      | b1 :: b2 :: rest' => (0xA0#8 ≤ b1 && b1 ≤ 0xBF#8) && isUtf8Cont b2 && isValidUtf8 rest'
      | _ => false
    else if (0xE1#8 ≤ b0 && b0 ≤ 0xEC#8) || (0xEE#8 ≤ b0 && b0 ≤ 0xEF#8) then
      match rest with
      | b1 :: b2 :: rest' => isUtf8Cont b1 && isUtf8Cont b2 && isValidUtf8 rest'
      | _ => false
    else if b0 == 0xED#8 then
      match rest with
      | b1 :: b2 :: rest' => (0x80#8 ≤ b1 && b1 ≤ 0x9F#8) && isUtf8Cont b2 && isValidUtf8 rest'
      | _ => false
    else if b0 == 0xF0#8 then
      match rest with
      | b1 :: b2 :: b3 :: rest' =>
        (0x90#8 ≤ b1 && b1 ≤ 0xBF#8) && isUtf8Cont b2 && isUtf8Cont b3 && isValidUtf8 rest'
      | _ => false
    else if 0xF1#8 ≤ b0 && b0 ≤ 0xF3#8 then
      match rest with
      | b1 :: b2 :: b3 :: rest' => isUtf8Cont b1 && isUtf8Cont b2 && isUtf8Cont b3 && isValidUtf8 rest'
      | _ => false
    else if b0 == 0xF4#8 then
      match rest with
      | b1 :: b2 :: b3 :: rest' =>
        (0x80#8 ≤ b1 && b1 ≤ 0x8F#8) && isUtf8Cont b2 && isUtf8Cont b3 && isValidUtf8 rest'
      | _ => false
    else false

/-- Pure RFC-3629 UTF-8 encoding of a Unicode scalar value (kernel-reducible, no `@[extern]`). -/
def utf8EncodeCharBytes (c : Char) : List Byte :=
  let n := c.toNat
  if n ≤ 0x7f then [BitVec.ofNat 8 n]
  else if n ≤ 0x7ff then
    [BitVec.ofNat 8 (0xc0 + (n / 64)), BitVec.ofNat 8 (0x80 + (n % 64))]
  else if n ≤ 0xffff then
    [BitVec.ofNat 8 (0xe0 + (n / 4096)),
     BitVec.ofNat 8 (0x80 + ((n / 64) % 64)),
     BitVec.ofNat 8 (0x80 + (n % 64))]
  else
    [BitVec.ofNat 8 (0xf0 + (n / 262144)),
     BitVec.ofNat 8 (0x80 + ((n / 4096) % 64)),
     BitVec.ofNat 8 (0x80 + ((n / 64) % 64)),
     BitVec.ofNat 8 (0x80 + (n % 64))]

/-- Pure total kernel-reducible UTF-8 encoding of a Lean `String` as bytes. -/
def stringToWireBytes (s : String) : List Byte :=
  s.toList.flatMap utf8EncodeCharBytes

/-- Strict RFC-3629 UTF-8 decoding of bytes into Unicode scalar characters. -/
def decodeUtf8Chars : List Byte → Option (List Char)
  | [] => some []
  | b0 :: rest =>
    if b0 ≤ 0x7F#8 then
      (decodeUtf8Chars rest).map (Char.ofNat b0.toNat :: ·)
    else if 0xC2#8 ≤ b0 && b0 ≤ 0xDF#8 then
      match rest with
      | b1 :: rest' =>
        if isUtf8Cont b1 then
          let cp := ((b0.toNat % 32) * 64) + (b1.toNat % 64)
          (decodeUtf8Chars rest').map (Char.ofNat cp :: ·)
        else none
      | _ => none
    else if b0 == 0xE0#8 then
      match rest with
      | b1 :: b2 :: rest' =>
        if (0xA0#8 ≤ b1 && b1 ≤ 0xBF#8) && isUtf8Cont b2 then
          let cp := ((b0.toNat % 16) * 4096) + ((b1.toNat % 64) * 64) + (b2.toNat % 64)
          (decodeUtf8Chars rest').map (Char.ofNat cp :: ·)
        else none
      | _ => none
    else if (0xE1#8 ≤ b0 && b0 ≤ 0xEC#8) || (0xEE#8 ≤ b0 && b0 ≤ 0xEF#8) then
      match rest with
      | b1 :: b2 :: rest' =>
        if isUtf8Cont b1 && isUtf8Cont b2 then
          let cp := ((b0.toNat % 16) * 4096) + ((b1.toNat % 64) * 64) + (b2.toNat % 64)
          (decodeUtf8Chars rest').map (Char.ofNat cp :: ·)
        else none
      | _ => none
    else if b0 == 0xED#8 then
      match rest with
      | b1 :: b2 :: rest' =>
        if (0x80#8 ≤ b1 && b1 ≤ 0x9F#8) && isUtf8Cont b2 then
          let cp := ((b0.toNat % 16) * 4096) + ((b1.toNat % 64) * 64) + (b2.toNat % 64)
          (decodeUtf8Chars rest').map (Char.ofNat cp :: ·)
        else none
      | _ => none
    else if b0 == 0xF0#8 then
      match rest with
      | b1 :: b2 :: b3 :: rest' =>
        if (0x90#8 ≤ b1 && b1 ≤ 0xBF#8) && isUtf8Cont b2 && isUtf8Cont b3 then
          let cp := ((b0.toNat % 8) * 262144) + ((b1.toNat % 64) * 4096) +
                    ((b2.toNat % 64) * 64) + (b3.toNat % 64)
          (decodeUtf8Chars rest').map (Char.ofNat cp :: ·)
        else none
      | _ => none
    else if 0xF1#8 ≤ b0 && b0 ≤ 0xF3#8 then
      match rest with
      | b1 :: b2 :: b3 :: rest' =>
        if isUtf8Cont b1 && isUtf8Cont b2 && isUtf8Cont b3 then
          let cp := ((b0.toNat % 8) * 262144) + ((b1.toNat % 64) * 4096) +
                    ((b2.toNat % 64) * 64) + (b3.toNat % 64)
          (decodeUtf8Chars rest').map (Char.ofNat cp :: ·)
        else none
      | _ => none
    else if b0 == 0xF4#8 then
      match rest with
      | b1 :: b2 :: b3 :: rest' =>
        if (0x80#8 ≤ b1 && b1 ≤ 0x8F#8) && isUtf8Cont b2 && isUtf8Cont b3 then
          let cp := ((b0.toNat % 8) * 262144) + ((b1.toNat % 64) * 4096) +
                    ((b2.toNat % 64) * 64) + (b3.toNat % 64)
          (decodeUtf8Chars rest').map (Char.ofNat cp :: ·)
        else none
      | _ => none
    else none

/-- Decode strict RFC-3629 UTF-8 bytes into a `String`. -/
def decodeUtf8Bytes (bs : List Byte) : Option String :=
  (decodeUtf8Chars bs).map String.ofList

/-- Decode an optional UTF-8 byte sequence into `Option (Option String)`. -/
def decodeOptUtf8Bytes : Option (List Byte) → Option (Option String)
  | none => some none
  | some bs => (decodeUtf8Bytes bs).map some

end

end Sdk.Vx.Tcb.Unicode
