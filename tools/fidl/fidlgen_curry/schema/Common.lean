/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/

/-
Shared Lean-source pretty-printers for trusted schema descriptors
(`FidlType`, `FidlMethod`, `FidlProtocol`) and runtime values (`FidlValue`,
byte lists, handles) (untrusted tooling, `role = "proof"`).

Identifier escaping and case conversion route through the canonical helpers in
`FidlgenCurry.Codegen.Rust.Names`; descriptor and value printers fail closed via
`Except String` rather than emitting broken sentinel tokens.
-/
import tools.fidl.fidlgen_curry.codegen.rust.Names
import tools.fidl.fidlgen_curry.schema.Lower
import sdk.vx.tcb.fidl.Schema

namespace FidlgenCurry.EmitCommon

open FidlgenCurry.Lower (mapE)
open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

/-- Fuel for emitting/synthesizing nested descriptors (≥ the lowering fuel). -/
def emitFuel : Nat := 2 * FidlgenCurry.Lower.lowerFuel

/-! ### Scalars & Canonical Identifier Routing -/

/-- Lowercase hexadecimal literal (`0x2a`). -/
def hex (n : Nat) : String := "0x" ++ String.ofList (Nat.toDigits 16 n)

/-- Lean `Bool` literal. -/
def leanBool (b : Bool) : String := if b then "true" else "false"

/-- Lean `Option Nat` literal. -/
def leanOptNat : Option Nat → String
  | none => "none"
  | some n => s!"(some {n})"

/-- Lean `String` literal. -/
def leanStr (s : String) : String := s.quote

/-- Lean `BitVec w` literal. -/
def leanBv (w : Nat) (n : Nat) : String := s!"{hex n}#{w}"

/-- Canonical Lean 4 reserved words requiring guillemet escaping (`«...»`). -/
abbrev leanKeywords : List String := FidlgenCurry.Codegen.Rust.Names.leanKeywords

/-- Sanitize an arbitrary FIDL name into a Lean identifier component. -/
def leanIdent (s : String) : String :=
  FidlgenCurry.Codegen.Rust.Names.escapeLeanIdent s

/-- `UpperCamelCase`, acronyms (`HTTPServer`, `IOBuffer`), or `dotted.name` to `snake_case`. -/
def snake (s : String) : String :=
  FidlgenCurry.Codegen.Rust.Names.toSnakeCase s

/-- `fidl.examples.routing.echo/Echo` ↦ `Echo`. -/
def short (qualified : String) : String :=
  FidlgenCurry.Codegen.Rust.Names.shortName qualified

/-- `UpperCamelCase` (`PascalCase`) type name component from a FIDL identifier. -/
def camel (s : String) : String :=
  let res := FidlgenCurry.Codegen.Rust.Names.toPascalCase s
  if res.isEmpty then "X" else res

/-! ### Schema Descriptors (Fail-Closed) -/

/-- Lean literal for a protocol openness qualifier. -/
def opennessLit : FidlOpenness → String
  | .closed => ".closed"
  | .ajar => ".ajar"
  | .open => ".open"

/-- Lean literal for a primitive type. -/
def primLit : FidlPrimType → String
  | .bool => ".bool"
  | .int8 => ".int8"
  | .uint8 => ".uint8"
  | .int16 => ".int16"
  | .uint16 => ".uint16"
  | .int32 => ".int32"
  | .uint32 => ".uint32"
  | .int64 => ".int64"
  | .uint64 => ".uint64"
  | .float32 => ".float32"
  | .float64 => ".float64"

/-- Lean literal for a handle descriptor. -/
def handleSpecLit (s : FidlHandleSpec) : String :=
  s!"\{ objType := {s.objType.toNat}#32, rights := {leanBv 32 s.rights.toNat}, nullable := {leanBool s.nullable} }"

/-- Newline plus `n` levels of two-space indentation (or a single space when compact). -/
def nl (ind : Option Nat) : String :=
  match ind with
  | none => " "
  | some n => "\n" ++ String.ofList (List.replicate (2 * n) ' ')

/-- Increase indentation. -/
def deeper (ind : Option Nat) : Option Nat := ind.map (· + 1)

/-- Join a list of rendered items as a Lean list literal. -/
def listLit (ind : Option Nat) (items : List String) : String :=
  match items with
  | [] => "[]"
  | _ => "[" ++ nl (deeper ind) ++ String.intercalate ("," ++ nl (deeper ind)) items ++ nl ind ++ "]"

/-- Fail-closed rendering of a `FidlType` as Lean source
    (pretty when `ind = some _`, compact otherwise). -/
def typeLitChecked : Nat → Option Nat → FidlType → Except String String
  | 0, _, _ => .error "FidlType nesting exceeded emitFuel"
  | fuel + 1, ind, t =>
    match t with
    | .prim p => .ok s!"(.prim {primLit p})"
    | .string m n => .ok s!"(.string {leanOptNat m} {leanBool n})"
    | .vector e m n => do
      let el ← typeLitChecked fuel (deeper ind) e
      return s!"(.vector {el} {leanOptNat m} {leanBool n})"
    | .array e c => do
      let el ← typeLitChecked fuel (deeper ind) e
      return s!"(.array {el} {c})"
    | .struct sz fs res => do
      let items ← mapE (fun f => do
        let ft ← typeLitChecked fuel (deeper (deeper ind)) f.ty
        return s!"\{ name := {leanStr f.name}, ty := {ft}, offset := {f.offset} }") fs
      return s!"(.struct {sz} {listLit ind items} {leanBool res})"
    | .table fs res => do
      let items ← mapE (fun f => do
        let ft ← typeLitChecked fuel (deeper (deeper ind)) f.ty
        return s!"\{ ordinal := {f.ordinal}, name := {leanStr f.name}, ty := {ft} }") fs
      return s!"(.table {listLit ind items} {leanBool res})"
    | .union vs flex nullable res => do
      let items ← mapE (fun v => do
        let vt ← typeLitChecked fuel (deeper (deeper ind)) v.ty
        return s!"\{ ordinal := {v.ordinal.toNat}#64, name := {leanStr v.name}, ty := {vt} }") vs
      return s!"(.union {listLit ind items} {leanBool flex} {leanBool nullable} {leanBool res})"
    | .handle s => .ok s!"(.handle {handleSpecLit s})"
    | .strictEnum p ms =>
      .ok s!"(.strictEnum {primLit p} [{String.intercalate ", " (ms.map toString)}])"
    | .strictBits p mask => .ok s!"(.strictBits {primLit p} {hex mask})"
    | .box inner => do
      let il ← typeLitChecked fuel (deeper ind) inner
      return s!"(.box {il})"
    | .ref name sz align => .ok s!"(.ref {leanStr name} {sz} {align})"

/-! ### Runtime Values (Fail-Closed) -/

/-- Lean literal for a byte list (16 bytes per line when pretty). -/
def bytesLit (ind : Option Nat) (bs : List Byte) : String :=
  let rec chunks : Nat → List Byte → List (List Byte)
    | 0, _ => []
    | fuel + 1, xs => if xs.isEmpty then [] else xs.take 16 :: chunks fuel (xs.drop 16)
  let lines := (chunks (bs.length + 1) bs).map (fun c =>
    String.intercalate ", " (c.map (fun b => leanBv 8 b.toNat)))
  match ind, lines with
  | _, [] => "[]"
  | none, _ => "[" ++ String.intercalate ", " lines ++ "]"
  | some _, [l] => "[" ++ l ++ "]"
  | some _, _ => "[" ++ nl (deeper ind) ++ String.intercalate ("," ++ nl (deeper ind)) lines ++ nl ind ++ "]"

/-- Lean literal for a runtime handle. -/
def handleLit (h : FidlHandle) : String :=
  s!"\{ handle := {h.handle.toNat}#32, objType := {h.objType.toNat}#32, rights := {leanBv 32 h.rights.toNat} }"

/-- Fail-closed rendering of a `FidlValue` as Lean source.
    Rejects exhausted fuel and unknown envelopes with `Except.error` rather than
    emitting invalid Lean source tokens. -/
def valueLitChecked : Nat → FidlValue → Except String String
  | 0, _ => .error "FidlValue nesting exceeded emitFuel"
  | fuel + 1, v =>
    match v with
    | .null => .ok ".null"
    | .bool b => .ok s!"(.bool {leanBool b})"
    | .int8 x => .ok s!"(.int8 {leanBv 8 x.toNat})"
    | .uint8 x => .ok s!"(.uint8 {leanBv 8 x.toNat})"
    | .int16 x => .ok s!"(.int16 {leanBv 16 x.toNat})"
    | .uint16 x => .ok s!"(.uint16 {leanBv 16 x.toNat})"
    | .int32 x => .ok s!"(.int32 {leanBv 32 x.toNat})"
    | .uint32 x => .ok s!"(.uint32 {leanBv 32 x.toNat})"
    | .int64 x => .ok s!"(.int64 {leanBv 64 x.toNat})"
    | .uint64 x => .ok s!"(.uint64 {leanBv 64 x.toNat})"
    | .float32 x => .ok s!"(.float32 {leanBv 32 x.toNat})"
    | .float64 x => .ok s!"(.float64 {leanBv 64 x.toNat})"
    | .string bs => .ok s!"(.string {bytesLit none bs})"
    | .vector xs => do
      let items ← mapE (valueLitChecked fuel) xs
      return "(.vector [" ++ String.intercalate ", " items ++ "])"
    | .array xs => do
      let items ← mapE (valueLitChecked fuel) xs
      return "(.array [" ++ String.intercalate ", " items ++ "])"
    | .struct xs => do
      let items ← mapE (valueLitChecked fuel) xs
      return "(.struct [" ++ String.intercalate ", " items ++ "])"
    | .table es => do
      let items ← mapE (fun (ord, e) =>
        match e with
        | .known x => do
          let xl ← valueLitChecked fuel x
          return s!"({ord}, .known {xl})"
        | .unknown _ =>
          .error s!"cannot emit unknown table envelope literal at ordinal {ord}") es
      return "(.table [" ++ String.intercalate ", " items ++ "])"
    | .union ord x => do
      let xl ← valueLitChecked fuel x
      return s!"(.union {ord.toNat}#64 {xl})"
    | .unionUnknown ord _ =>
      .error s!"cannot emit unknown union envelope literal at ordinal {ord.toNat}"
    | .handle h => .ok s!"(.handle {handleLit h})"
    | .box x => do
      let xl ← valueLitChecked fuel x
      return s!"(.box {xl})"

end FidlgenCurry.EmitCommon
